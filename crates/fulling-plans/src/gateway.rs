use super::*;
use std::env;

/// A reservation is durable, but ownership of the active call lasts only
/// through the plan transaction. No clock or process-local lease can make a
/// reservation spendable again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    InProgress,
    Unknown,
    Failed,
    NotCommitted,
    Succeeded,
}

impl CallState {
    fn classify(status: &str, active: bool, used: bool) -> Self {
        if used {
            return Self::Succeeded;
        }
        if active {
            return Self::InProgress;
        }
        match status {
            "validated" => Self::NotCommitted,
            "limited" | "upstream" | "invalid" | "malformed" | "truncated" | "oversize"
            | "usage" | "config" => Self::Failed,
            // Includes legacy reserved rows, transport loss and unknown future statuses.
            _ => Self::Unknown,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::InProgress=>"Call in progress. Check getPlan. Do not resubmit.",
            Self::Unknown=>"Outcome unknown. Do not retry. Reconcile the call reference before any new application. A new draft may incur another charge.",
            Self::NotCommitted=>"Response validated but plan not committed. Do not retry. Reconcile the call reference. A new draft may incur another charge.",
            Self::Failed=>"Call failed. Do not retry. Reconcile the call reference. A new draft may incur another charge.",
            Self::Succeeded=>"Plan committed. Use the original request to retrieve it while authorized.",
        }
    }
    pub fn details(self, reference: Uuid) -> Value {
        json!({"state":self,"reference":reference,"retryable":false,"message":self.message()})
    }
    pub(super) fn annotate(self, view: &mut Value, reference: Uuid) -> Result<()> {
        let fields = view.as_object_mut().ok_or(Error::Storage)?;
        fields.remove("approval_id");
        fields.remove("approval_expires_at");
        fields.insert("approval_status".into(), json!("consumed"));
        fields.insert("inference_call".into(), self.details(reference));
        Ok(())
    }
}

// Read the committed draft and ledger in one snapshot without waiting on the
// caller's FOR UPDATE lock. Mutations still serialize on that row. A shared
// lock, when acquired, prevents dispatch between this check and the snapshot.
pub(super) async fn read_plan(
    tx: &mut Tx<'_>,
    tenant: &str,
    id: &str,
) -> Result<(Plan, Option<(CallState, Uuid)>)> {
    let idle: bool =
        sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1,235))")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    let (Json(p), status, reference): (Json<Plan>, Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT p.body,c.status,c.request_id FROM fp_plans p
        LEFT JOIN fp_calls c ON (c.tenant,c.draft)=(p.tenant,p.id)
        WHERE p.tenant=$1 AND p.id=$2",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::Denied)?;
    let call = status
        .zip(reference)
        .map(|(s, r)| (CallState::classify(&s, !idle, p.used.is_some()), r));
    Ok((p, call))
}

fn setting(k: &str) -> Result<String> {
    env::var(k)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .ok_or(Error::Inference)
}
pub(super) fn quote(who: &Identity, intent: &str) -> Result<Value> {
    let base = setting("OPENAI_BASE_URL")?;
    let mock = cfg!(feature = "offline") && base == "http://127.0.0.1:19229/v1";
    if !(mock || !cfg!(feature = "offline") && base == "https://aiproxy.bja.sealos.run/v1") {
        return Err(Error::Inference);
    }
    if setting("FULLING_EGRESS_TENANT")? != who.tenant() {
        return Err(Error::Denied);
    }
    let model = setting("OPENAI_MODEL")?;
    if model.len() > 64
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
    {
        return Err(Error::Inference);
    }
    let secret = setting("OPENAI_API_KEY")?;
    if mock && secret != "synthetic-only" {
        return Err(Error::Inference);
    }
    let number = |k| {
        setting(k)?
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or(Error::Inference)
    };
    let rate = number("FULLING_MAX_UNITS_PER_TOKEN")?;
    let budget = number("FULLING_TENANT_UNITS")?;
    let units = rate
        .checked_mul(2048)
        .filter(|v| *v <= budget)
        .ok_or(Error::Budget)?;
    // Closed vocabulary. Never forward unmatched spans, names, identifiers or literals.
    let mut rest = intent;
    let mut text = String::new();
    while !rest.is_empty() {
        let term = [
            "按",
            "请",
            "帮我",
            "列出",
            "查看",
            "哪些",
            "合同",
            "到期",
            "日期",
            "时间",
            "证据",
            "从",
            "最早",
            "最晚",
            "到",
            "排序",
            "先",
            "后",
            "下季度",
            "地区",
            "区域",
            "和",
            "币种",
            "汇总",
            "金额",
            "统计",
            "的",
            "逐笔",
            "显示",
            "早",
            "晚",
            "降序",
            "升序",
            "？",
            "，",
            " ",
        ]
        .into_iter()
        .find(|t| rest.starts_with(t))
        .ok_or(Error::Invalid)?;
        text.push_str(term);
        rest = &rest[term.len()..];
    }
    if text.len() > 240 || text.trim().is_empty() {
        return Err(Error::Invalid);
    }
    Ok(
        json!({"op":"classify_read","intent":text,"base":base,"model":model,"rate":rate,"budget":budget,"units":units,"unit":if mock{"test"}else{"micro_usd"},"usd":if mock{"unpriced".to_string()}else{format!("{}.{:06}",units/1000000,units%1000000)}}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    op: String,
}
async fn invoke(q: &Value, single: bool) -> std::result::Result<(String, i64), &'static str> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|_| "config")?;
    let network = |e: reqwest::Error| if e.is_timeout() { "timeout" } else { "network" };
    let request = client
        .post(format!(
            "{}/chat/completions",
            q["base"].as_str().ok_or("config")?
        ))
        .bearer_auth(setting("OPENAI_API_KEY").map_err(|_| "config")?);
    let body = json!({"model":q["model"],"max_tokens":64,"messages":[{"role":"system","content":"Return only JSON with one key op. For contract expiry list choose earliest_first or latest_first by date. For next quarter expiry sums by region and currency choose regional_total. Otherwise choose unsupported."},{"role":"user","content":q["intent"]}]});
    let mut r = request.json(&body).send().await.map_err(network)?;
    match r.status().as_u16() {
        200 => (),
        429 => return Err("limited"),
        _ => return Err("upstream"),
    }
    let mut bytes = vec![];
    while let Some(chunk) = r.chunk().await.map_err(network)? {
        if bytes.len() + chunk.len() > 16384 {
            return Err("oversize");
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_response(&bytes, single)
}
fn parse_response(bytes: &[u8], single: bool) -> std::result::Result<(String, i64), &'static str> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| "malformed")?;
    let choice = &v["choices"][0];
    if choice["finish_reason"] != "stop" || v["choices"].as_array().map(Vec::len) != Some(1) {
        return Err("truncated");
    }
    let Candidate { op } =
        serde_json::from_str(choice["message"]["content"].as_str().ok_or("invalid")?)
            .map_err(|_| "invalid")?;
    if !matches!(
        (single, op.as_str()),
        (true, "earliest_first" | "latest_first") | (false, "regional_total")
    ) {
        return Err("invalid");
    }
    let tokens = v["usage"]["total_tokens"]
        .as_i64()
        .filter(|v| (1..=2048).contains(v))
        .ok_or("usage")?;
    Ok((op, tokens))
}

impl Service<'_> {
    pub async fn plan_http(
        &self,
        pool: &PgPool,
        tx: &mut Tx<'_>,
        who: &Identity,
        k: &str,
        r: &PlanRequest,
        approval: Option<Run>,
    ) -> Result<Value> {
        let Some(ticket) = approval else {
            return self.build(tx, who, k, r, Planning::Discover).await;
        };
        let tenant = who.tenant();
        let mut p = load(tx, tenant, &ticket.plan_id).await?;
        if p.draft.is_none()
            || p.resources != r.resource_ids
            || p.intent_hash != hash(&r.intent)?
            || ticket.replay_mode.is_some()
        {
            return Err(Error::Denied);
        }
        let (a, s) = self.analyze(tx, who, &mut p).await?;
        self.verify(tx, tenant, &p, &s).await?;
        // A recorded outcome remains non-retryable after ticket expiry. Only
        // the original fully bound request may receive its audit reference.
        if p.used.is_none()
            && p.digest == ticket.digest
            && p.ready(&a)
            && ticket.approval_id.as_ref() == Some(&p.ticket)
        {
            // Check a spent ticket before checking the remaining budget. In
            // particular an unknown last call must not turn into a budget denial.
            let recorded: Option<(String, Uuid)> = sqlx::query_as(
                "SELECT status,request_id FROM fp_calls WHERE tenant=$1 AND draft=$2",
            )
            .bind(tenant)
            .bind(&p.id)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some((status, reference)) = recorded {
                return Err(Error::CallRecorded(
                    CallState::classify(&status, false, false),
                    reference,
                ));
            }
        }
        p.check(&ticket.digest, &a)?;
        if !p.ready(&a) || ticket.approval_id.as_ref() != Some(&p.ticket) {
            return Err(Error::Denied);
        }
        if k.is_empty() || k.len() > 512 {
            return Err(Error::Invalid);
        }
        let old: Option<String> = sqlx::query_scalar(
            "SELECT digest FROM fp_keys WHERE tenant=$1 AND actor=$2 AND path='/plans' AND key=$3",
        )
        .bind(tenant)
        .bind(who.principal())
        .bind(k)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(d) = old {
            if d != hash(&(r, &p.id))? {
                return Err(Error::IdempotencyConflict);
            }
        }
        if let Some(id) = p.used {
            return self.get_plan(tx, who, &id).await;
        }
        let q = quote(who, &r.intent)?;
        if Some(&q) != p.draft.as_ref() {
            return Err(Error::Conflict);
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,235))")
            .bind(&p.id)
            .execute(&mut **tx)
            .await?;
        // Commit the full charge before network I/O, independently of plan rollback.
        let mut ledger = jobs::begin(pool, tenant).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,229))")
            .bind(tenant)
            .execute(&mut *ledger)
            .await?;
        let ok: bool =
            sqlx::query_scalar("SELECT coalesce(sum(units),0) <= $2 FROM fp_calls WHERE tenant=$1")
                .bind(tenant)
                .bind(
                    q["budget"].as_i64().ok_or(Error::Budget)?
                        - q["units"].as_i64().ok_or(Error::Budget)?,
                )
                .fetch_one(&mut *ledger)
                .await?;
        if !ok {
            return Err(Error::Budget);
        }
        let inserted=sqlx::query("INSERT INTO fp_calls(tenant,draft,request_id,units) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING").bind(tenant).bind(&p.id).bind(self.request).bind(q["units"].as_i64()).execute(&mut *ledger).await?;
        if inserted.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        ledger.commit().await?;
        self.analyze(tx, who, &mut p).await?;
        self.verify(tx, tenant, &p, &s).await?;
        if p.expired() {
            return Err(Error::Expired);
        }
        let result = invoke(&q, p.resources[0] == p.resources[1]).await;
        let mut ledger = jobs::begin(pool, tenant).await?;
        sqlx::query("UPDATE fp_calls SET status=$3,tokens=$4 WHERE tenant=$1 AND draft=$2")
            .bind(tenant)
            .bind(&p.id)
            .bind(result.as_ref().err().copied().unwrap_or("validated"))
            .bind(result.as_ref().ok().map(|v| v.1))
            .execute(&mut *ledger)
            .await?;
        ledger.commit().await?;
        let (op, _) = result.map_err(|status| {
            Error::CallFailed(CallState::classify(status, false, false), self.request)
        })?;
        self.auth.resume_job(tx, tenant, p.credential).await?;
        self.analyze(tx, who, &mut p).await?;
        self.verify(tx, tenant, &p, &s).await?;
        if p.expired() {
            return Err(Error::Expired);
        }
        let plan = self
            .build(tx, who, k, r, Planning::Compiled { draft: &p.id, op })
            .await?;
        p.used = Some(plan["id"].as_str().ok_or(Error::Invalid)?.to_owned());
        p.save(tx, tenant).await?;
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_never_reissues_a_ticket() {
        for (status, active, used, expected) in [
            ("reserved", true, false, CallState::InProgress),
            ("reserved", false, false, CallState::Unknown),
            ("timeout", false, false, CallState::Unknown),
            ("network", false, false, CallState::Unknown),
            ("limited", false, false, CallState::Failed),
            ("validated", true, false, CallState::InProgress),
            ("validated", false, false, CallState::NotCommitted),
            ("validated", false, true, CallState::Succeeded),
        ] {
            let state = CallState::classify(status, active, used);
            assert_eq!(state, expected);
            let mut view = json!({"approval_status":"approved","approval_id":"opaque","approval_expires_at":"later","digest":"original"});
            state.annotate(&mut view, Uuid::nil()).unwrap();
            assert_eq!(view["approval_status"], "consumed");
            assert!(view.get("approval_id").is_none() && view.get("approval_expires_at").is_none());
            assert_eq!(view["digest"], "original");
            assert_eq!(view["inference_call"]["retryable"], false);
            assert_eq!(view["inference_call"]["reference"], Uuid::nil().to_string());
        }
    }
    #[test]
    fn candidate_is_data_only() {
        let response = |op: Value, finish: &str| {
            serde_json::to_vec(&json!({"choices":[{"finish_reason":finish,"message":{"content":op.to_string()}}],"usage":{"total_tokens":100}})).unwrap()
        };
        let valid = json!({"op":"earliest_first"});
        assert_eq!(
            parse_response(&response(valid.clone(), "stop"), true),
            Ok(("earliest_first".to_owned(), 100))
        );
        assert_eq!(
            parse_response(&response(valid.clone(), "length"), true),
            Err("truncated")
        );
        assert_eq!(
            parse_response(&response(valid.clone(), "stop"), false),
            Err("invalid")
        );
        for name in [
            "sql",
            "url",
            "purpose",
            "resource_ids",
            "approval_id",
            "tools",
        ] {
            let mut attack = valid.clone();
            attack[name] = json!("injected");
            assert_eq!(
                parse_response(&response(attack, "stop"), true),
                Err("invalid")
            );
        }
        for op in ["write", "schedule", "SELECT", "https://invalid"] {
            assert_eq!(
                parse_response(&response(json!({"op":op}), "stop"), true),
                Err("invalid")
            );
        }
        assert_eq!(parse_response(b"{", true), Err("malformed"));
    }
}

#[cfg(test)]
mod recovery_contract {
    use super::*;

    #[test]
    fn state_changes_do_not_change_preview_or_restore_consumed_authority() {
        let reference = Uuid::from_u128(42);
        let original = json!({"id":"draft","digest":"digest","steps":[{"op":"classify_read"}],
            "estimated_cost":{"requires_approval":true},"approval_status":"approved",
            "approval_id":"ticket-marker","approval_expires_at":"expiry-marker"});
        for (record, active, used, state) in [
            ("reserved", true, false, "in_progress"),
            ("reserved", false, false, "unknown"),
            ("unrecognized", false, false, "unknown"),
            ("timeout", false, false, "unknown"),
            ("network", false, false, "unknown"),
            ("limited", false, false, "failed"),
            ("invalid", false, false, "failed"),
            ("upstream", false, false, "failed"),
            ("validated", true, false, "in_progress"),
            ("validated", false, false, "not_committed"),
            ("validated", false, true, "succeeded"),
        ] {
            let mut view = original.clone();
            let outcome = CallState::classify(record, active, used);
            outcome.annotate(&mut view, reference).unwrap();
            let once = view.clone();
            outcome.annotate(&mut view, reference).unwrap();
            assert_eq!(view, once);
            for field in ["id", "digest", "steps", "estimated_cost"] {
                assert_eq!(view[field], original[field]);
            }
            assert_eq!(view["approval_status"], "consumed");
            assert!(view.get("approval_id").is_none() && view.get("approval_expires_at").is_none());
            assert!(!view.to_string().contains("-marker"));
            let call = &view["inference_call"];
            assert_eq!(call["state"], state);
            assert_eq!(call["reference"], reference.to_string());
            assert_eq!(call["retryable"], false);
            let message = call["message"].as_str().unwrap();
            match state {
                "succeeded" => {
                    assert!(message.contains("original request") && message.contains("authorized"))
                }
                "in_progress" => {
                    assert!(message.contains("getPlan") && message.contains("Do not resubmit"))
                }
                _ => assert!(
                    message.contains("Reconcile")
                        && message.contains("another charge")
                        && message.contains("Do not retry")
                ),
            }
        }
    }
}
