use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use fulling_auth::{Access, Action, Auth, Identity, Operation, Tx, Version};
use fulling_jobs as jobs;
use fulling_renewals as renew;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgPool};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod gateway;
pub use gateway::CallState;
enum Planning<'a> {
    Local,
    Discover,
    Compiled { draft: &'a str, op: String },
}
mod views;
#[derive(Debug, PartialEq)]
pub enum Error {
    Revision,
    Invalid,
    Denied,
    Conflict,
    IdempotencyConflict,
    TargetChanged,
    Expired,
    Unresolved,
    Budget,
    Inference,
    CallFailed(CallState, Uuid),
    CallRecorded(CallState, Uuid),
    Storage,
    Lease,
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}
impl From<fulling_auth::Error> for Error {
    fn from(e: fulling_auth::Error) -> Self {
        match e {
            fulling_auth::Error::Storage => Self::Storage,
            _ => Self::Denied,
        }
    }
}
impl From<jobs::Error> for Error {
    fn from(e: jobs::Error) -> Self {
        match e {
            jobs::Error::Storage(_) => Self::Storage,
            jobs::Error::LostLease => Self::Lease,
            jobs::Error::Conflict => Self::IdempotencyConflict,
            _ => Self::Invalid,
        }
    }
}
pub async fn migrate(pool: &PgPool) -> Result<()> {
    let mut m = sqlx::migrate!();
    m.set_ignore_missing(true);
    m.run(pool).await.map_err(|_| Error::Storage)
}
fn hash(v: &impl Serialize) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(v).map_err(|_| Error::Invalid)?)
    ))
}
fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 128 && !s.contains(char::is_control)
}
fn money(n: u128) -> String {
    format!("{}.{:02}", n / 100, n % 100)
}

#[derive(Serialize, Deserialize)]
pub enum Currency {
    CNY,
    USD,
}
#[derive(Serialize, Deserialize)]
pub struct Contract {
    pub id: String,
    pub customer_id: String,
    pub domain: String,
    pub expires_on: NaiveDate,
    pub currency: Currency,
    pub cents: u64,
    pub evidence_id: String,
    pub version: u64,
    pub target: Option<Target>,
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Target {
    pub version: i64,
    pub region: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Customer {
    pub id: String,
    pub customer_id: String,
    pub domain: String,
    pub region: String,
    pub version: u64,
    pub evidence_id: String,
}
#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub contracts: Vec<Contract>,
    pub customers: Vec<Customer>,
    pub from: NaiveDate,
    pub before: NaiveDate,
    pub versions: [String; 2],
    pub complete: bool,
    pub cost_cents: u64,
    pub threshold_cents: u64,
    pub budget_cents: u64,
}
/// Trusted ingestion only. resources = [contracts,customers]. Targets live on contracts.
pub async fn publish(
    tx: &mut Tx<'_>,
    tenant: &str,
    resources: &[String; 2],
    s: &Snapshot,
) -> Result<()> {
    if (resources[0] == resources[1] && !s.customers.is_empty())
        || resources.iter().any(|r| !valid(r))
        || s.from >= s.before
        || s.versions.iter().any(|r| !valid(r))
        || s.contracts.len() + s.customers.len() > 1000
    {
        return Err(Error::Invalid);
    }
    let mut ids = BTreeSet::new();
    for c in &s.contracts {
        if !ids.insert(&c.id)
            || [&c.id, &c.customer_id, &c.domain, &c.evidence_id]
                .iter()
                .any(|x| !valid(x))
            || c.version == 0
        {
            return Err(Error::Invalid);
        }
        if let Some(t) = &c.target {
            if t.version <= 0 || t.region.as_ref().is_some_and(|x| !valid(x)) {
                return Err(Error::Invalid);
            }
            sqlx::query("INSERT INTO fp_targets VALUES($1,$2,$3,$4,$5) ON CONFLICT(tenant,resource,id) DO UPDATE SET version=excluded.version,region=excluded.region WHERE fp_targets.version<excluded.version").bind(tenant).bind(&resources[0]).bind(&c.id).bind(t.version).bind(&t.region).execute(&mut **tx).await?;
        }
    }
    ids.clear();
    for c in &s.customers {
        if !ids.insert(&c.id)
            || [&c.id, &c.customer_id, &c.domain, &c.region, &c.evidence_id]
                .iter()
                .any(|x| !valid(x))
            || c.version == 0
        {
            return Err(Error::Invalid);
        }
    }
    sqlx::query("INSERT INTO fp_sources(tenant,resources,snapshot) VALUES($1,$2,$3) ON CONFLICT(tenant,resources) DO UPDATE SET snapshot=excluded.snapshot,revision=gen_random_uuid()").bind(tenant).bind(resources.as_slice()).bind(Json(s)).execute(&mut **tx).await?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanRequest {
    pub intent: String,
    pub resource_ids: [String; 2],
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub plan_id: String,
    pub digest: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub plan_id: String,
    pub digest: String,
    pub approval_id: Option<String>,
    pub replay_mode: Option<String>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
pub enum Purpose {
    Cost,
    Write,
}
#[derive(Serialize, Deserialize)]
struct Approval {
    credential: Uuid,
    expires: DateTime<Utc>,
    scope: String,
}
#[derive(Serialize, Deserialize)]
struct Plan {
    id: String,
    credential: Uuid,
    resources: [String; 2],
    intent_hash: String,
    #[serde(default)]
    draft: Option<Value>,
    #[serde(default)]
    candidate: Option<String>,
    #[serde(default)]
    schedule: Option<views::Rule>,
    write: bool,
    known: bool,
    expires: DateTime<Utc>,
    digest: String,
    approvals: BTreeMap<Purpose, Approval>,
    ticket: String,
    used: Option<String>,
}
struct Analysis {
    view: Value,
    rows: Vec<Value>,
    matched: u64,
    total: u64,
    patches: Vec<(String, Target, String)>,
    high: bool,
}
fn calculate(s: &Snapshot, p: &Plan) -> Result<Analysis> {
    // The fixed pair key uses the same source twice for a one-input projection.
    // It has no join, quarter predicate, write target or implicit customer.
    if p.resources[0] == p.resources[1] {
        let rows:Vec<_>=s.contracts.iter().map(|c|json!({"contract_id":c.id,"expires_on":c.expires_on,"evidence_id":c.evidence_id,"version":c.version})).collect();
        let total = rows.len() as u64;
        let mut issues = vec![];
        if !p.known {
            issues.push("specify_contract_expiry")
        }
        if !s.complete {
            issues.push("incomplete_extraction")
        }
        let high = s.cost_cents > s.threshold_cents;
        let view = json!({"id":p.id,"expires_at":p.expires,"effects":["read"],"output_grain":["contract_id"],
            "assumptions":[{"key":"sources","resources":[p.resources[0]],"versions":[s.versions[0]]}],
            "estimated_cost":{"estimated_tokens":0,"estimated_usd":money(s.cost_cents.into()),"requires_approval":high},
            "steps":[{"op":"project","fields":["contract_id","expires_on","evidence_id"]}],"unresolved":issues});
        return Ok(Analysis {
            view,
            rows,
            matched: total,
            total,
            patches: vec![],
            high,
        });
    }
    let keys: Vec<_> = s
        .contracts
        .iter()
        .map(|c| json!([c.domain, c.customer_id]).to_string())
        .collect();
    let right: Vec<_> = s
        .customers
        .iter()
        .map(|c| json!([c.domain, c.customer_id]).to_string())
        .collect();
    let left: Vec<_> = s
        .contracts
        .iter()
        .zip(&keys)
        .map(|(c, k)| renew::Contract {
            id: &c.id,
            customer_key: k,
            expires_day: c.expires_on.num_days_from_ce(),
            currency: match c.currency {
                Currency::CNY => renew::Currency::Cny,
                Currency::USD => renew::Currency::Usd,
            },
            cents: c.cents,
        })
        .collect();
    let accounts: Vec<_> = s
        .customers
        .iter()
        .zip(&right)
        .map(|(c, k)| renew::Account {
            customer_key: k,
            region: &c.region,
        })
        .collect();
    let report = renew::summarize(
        &left,
        &accounts,
        &accounts.iter().map(|a| a.region).collect(),
        s.from.num_days_from_ce(),
        s.before.num_days_from_ce(),
    )
    .map_err(|_| Error::Invalid)?;
    let mut rows = vec![];
    let mut matched = 0;
    let mut patches = vec![];
    let mut issues = vec![];
    let total = s
        .contracts
        .iter()
        .filter(|c| (s.from..s.before).contains(&c.expires_on))
        .count() as u64;
    for ((region, currency), b) in report.groups {
        let mut evidence = vec![];
        for id in b.contracts {
            let c = s
                .contracts
                .iter()
                .find(|c| c.id == id)
                .ok_or(Error::Invalid)?;
            let a = s
                .customers
                .iter()
                .find(|a| a.domain == c.domain && a.customer_id == c.customer_id)
                .ok_or(Error::Invalid)?;
            evidence.push(json!({"contract_id":id,"expires_on":c.expires_on,"amount":money(c.cents.into()),"version":c.version,"evidence_id":c.evidence_id,"customer_version":a.version,"customer_evidence_id":a.evidence_id}));
            matched += 1;
            if p.write {
                if let Some(t) = &c.target {
                    patches.push((id.to_owned(), t.clone(), region.to_owned()))
                } else {
                    issues.push("missing_target")
                }
            }
        }
        rows.push(json!({"region":region,"currency":match currency{renew::Currency::Cny=>"CNY",renew::Currency::Usd=>"USD"},"amount":money(b.cents),"evidence_id":evidence[0]["evidence_id"],"evidence":evidence}));
    }
    if !p.known {
        issues.push("specify_renewal_metric_and_effect")
    }
    if !s.complete {
        issues.push("incomplete_extraction")
    }
    if !report.review.is_empty() {
        issues.push("ambiguous_customer")
    }
    if total > matched + report.review.len() as u64 {
        issues.push("unmatched_customer")
    }
    if p.write && total == 0 {
        issues.push("empty_write")
    }
    issues.sort();
    issues.dedup();
    let high = s.cost_cents > s.threshold_cents;
    let mut effects = vec!["read"];
    if high {
        effects.push("high_cost_model")
    }
    if p.write {
        effects.push("write")
    }
    let mut view = json!({"id":p.id,"expires_at":p.expires,"effects":effects,"output_grain":["region","currency"],
"assumptions":[{"key":"window","from":s.from,"before":s.before,"source":"tenant_fiscal_calendar"},{"key":"currency_mode","value":"split_by_currency"},{"key":"sources","resources":p.resources,"versions":s.versions},{"key":"coverage","matched":matched,"total":total,"review":report.review},{"key":"preview","groups":rows,"region_changes":patches}],
"estimated_cost":{"estimated_tokens":0,"estimated_usd":money(s.cost_cents.into()),"requires_approval":high||p.write},
"steps":[{"op":"filter","field":"expires_on","from":s.from,"before":s.before},{"op":"join","key":["domain","customer_id"],"cardinality":"many_to_one"},{"op":"aggregate","by":["region","currency"],"sum":"amount"}],"unresolved":issues});
    if p.write {
        view["steps"].as_array_mut().ok_or(Error::Invalid)?.push(json!({"op":"write","target":p.resources[0],"field":"region","condition":"version_and_old_value"}));
    }
    Ok(Analysis {
        view,
        rows,
        matched,
        total,
        patches,
        high,
    })
}
pub const EXPIRY: &str = "逐合同列出到期日及证据";
pub const READ: &str = "按地区和币种汇总下季度到期合同金额";
pub const WRITE: &str = "按地区和币种汇总下季度到期合同金额并写回客户地区";

pub struct Service<'a> {
    pub auth: &'a Auth,
    pub request: Uuid,
}
impl Plan {
    fn ready(&self, a: &Analysis) -> bool {
        (!(self.write || self.schedule.is_some()) || self.approvals.contains_key(&Purpose::Write))
            && (!a.high || self.approvals.contains_key(&Purpose::Cost))
    }
    fn expired(&self) -> bool {
        self.expires <= Utc::now() || self.approvals.values().any(|x| x.expires <= Utc::now())
    }
    fn check(&self, digest: &str, a: &Analysis) -> Result<()> {
        if self.digest != digest {
            return Err(Error::Conflict);
        }
        if self.expired() {
            return Err(Error::Expired);
        }
        if a.view["unresolved"] != json!([]) {
            return Err(Error::Unresolved);
        }
        Ok(())
    }
    fn render(&self, mut a: Analysis, owner: bool) -> Value {
        a.view["digest"] = json!(self.digest);
        if self.write || self.schedule.is_some() || a.high {
            let status = if self.expired() || self.used.is_some() {
                "expired"
            } else if self.ready(&a) {
                if owner {
                    a.view["approval_id"] = json!(self.ticket);
                    a.view["approval_expires_at"] =
                        json!(self.approvals.values().map(|x| x.expires).min())
                }
                "approved"
            } else {
                "pending"
            };
            a.view["approval_status"] = json!(status);
        }
        a.view
    }
    async fn save(&self, tx: &mut Tx<'_>, tenant: &str) -> Result<()> {
        sqlx::query("INSERT INTO fp_plans VALUES($1,$2,$3) ON CONFLICT(tenant,id) DO UPDATE SET body=excluded.body").bind(tenant).bind(&self.id).bind(Json(self)).execute(&mut **tx).await?;
        Ok(())
    }
}
async fn key(
    tx: &mut Tx<'_>,
    who: &Identity,
    path: &str,
    k: &str,
    body: &impl Serialize,
) -> Result<(String, bool)> {
    if k.is_empty() || k.len() > 512 {
        return Err(Error::Invalid);
    }
    let d = hash(body)?;
    let id = Uuid::new_v4().to_string();
    let inserted =
        sqlx::query("INSERT INTO fp_keys VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
            .bind(who.tenant())
            .bind(who.principal())
            .bind(path)
            .bind(k)
            .bind(&d)
            .bind(&id)
            .execute(&mut **tx)
            .await?;
    if inserted.rows_affected() == 1 {
        return Ok((id, true));
    }
    let old = sqlx::query_scalar(
        "SELECT id FROM fp_keys WHERE tenant=$1 AND actor=$2 AND path=$3 AND key=$4 AND digest=$5",
    )
    .bind(who.tenant())
    .bind(who.principal())
    .bind(path)
    .bind(k)
    .bind(d)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(Error::IdempotencyConflict)?;
    Ok((old, false))
}
async fn load(tx: &mut Tx<'_>, tenant: &str, id: &str) -> Result<Plan> {
    let Json(p) =
        sqlx::query_scalar("SELECT body FROM fp_plans WHERE tenant=$1 AND id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::Denied)?;
    Ok(p)
}
impl Service<'_> {
    async fn visible(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        resource: &str,
        row: &Value,
        columns: &[&str],
    ) -> Result<Option<Version>> {
        let a = Access {
            publication: None,
            resource,
            action: Action::Read,
            columns,
            before: Some(row),
            after: None,
        };
        match self
            .auth
            .check(tx, who, self.request, Operation::Query, &a, None)
            .await
        {
            Ok(v) => Ok(Some(v)),
            Err(fulling_auth::Error::Forbidden) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    async fn analyze(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        p: &mut Plan,
    ) -> Result<(Analysis, Snapshot)> {
        if who.credential() != p.credential {
            return Err(Error::Denied);
        }
        let (Json(mut s), revision): (Json<Snapshot>, Uuid) = sqlx::query_as(
            "SELECT snapshot,revision FROM fp_sources WHERE tenant=$1 AND resources=$2 FOR SHARE",
        )
        .bind(who.tenant())
        .bind(p.resources.as_slice())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::Denied)?;
        let mut scopes = vec![];
        let guards: Vec<String> = sqlx::query_scalar(
            "SELECT guards FROM fp_sources WHERE tenant=$1 AND resources=$2 FOR SHARE",
        )
        .bind(who.tenant())
        .bind(p.resources.as_slice())
        .fetch_one(&mut **tx)
        .await?;
        for resource in guards {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Query,
                        &Access::full(&resource, Action::Read),
                        None,
                    )
                    .await?,
            );
        }
        let initial_scopes = scopes.len();
        let mut contracts = vec![];
        for mut c in s.contracts {
            if !p.write {
                c.target = None
            }
            let mut cols = vec![
                "id",
                "domain",
                "customer_id",
                "currency",
                "expires_on",
                "cents",
                "evidence_id",
                "version",
            ];
            if p.write {
                cols.extend(["target", "region"])
            }
            if let Some(v) = self
                .visible(tx, who, &p.resources[0], &json!(c), &cols)
                .await?
            {
                scopes.push(v);
                if p.resources[0] == p.resources[1] || (s.from..s.before).contains(&c.expires_on) {
                    contracts.push(c)
                }
            }
        }
        if scopes.len() == initial_scopes {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Query,
                        &Access::full(&p.resources[0], Action::Read),
                        None,
                    )
                    .await?,
            )
        }
        s.contracts = contracts;
        let mut customers = vec![];
        for c in s.customers {
            if let Some(v) = self
                .visible(
                    tx,
                    who,
                    &p.resources[1],
                    &json!(c),
                    &[
                        "id",
                        "customer_id",
                        "domain",
                        "region",
                        "evidence_id",
                        "version",
                    ],
                )
                .await?
            {
                scopes.push(v);
                customers.push(c)
            }
        }
        if customers.is_empty() {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Query,
                        &Access::full(&p.resources[1], Action::Read),
                        None,
                    )
                    .await?,
            )
        }
        s.customers = customers;
        if s.cost_cents > s.budget_cents {
            return Err(Error::Budget);
        }
        let mut a = calculate(&s, p)?;
        if let Some(quote) = &p.draft {
            a.high = true;
            a.view["effects"] = json!(["high_cost_model"]);
            a.view["steps"] = json!([quote]);
            a.view["estimated_cost"] = json!({"requires_approval":true,"estimated_tokens":2048,"estimated_usd":quote["usd"]});
        }
        if let Some(op) = &p.candidate {
            if op == "latest_first" || op == "earliest_first" {
                a.rows.sort_by_key(|r| r["expires_on"].to_string());
                if op == "latest_first" {
                    a.rows.reverse();
                }
                a.view["steps"]
                    .as_array_mut()
                    .ok_or(Error::Invalid)?
                    .push(json!({"op":"sort","field":"expires_on","order":op}));
            }
            a.view["assumptions"]
                .as_array_mut()
                .ok_or(Error::Invalid)?
                .push(json!({"key":"validated_candidate","value":op}));
        }
        if let Some(rule) = &p.schedule {
            if a.high || p.write {
                return Err(Error::Denied);
            }
            let scope = self.flow_scope(tx, who, p).await?;
            a.view["effects"] = json!(["read", "schedule"]);
            a.view["estimated_cost"]["requires_approval"] = json!(true);
            a.view["steps"].as_array_mut().ok_or(Error::Invalid)?.push(json!({"op":"schedule","rule":rule,"executor":who.principal(),"dataset_id":format!("saved_{}",p.id),"scope":scope}));
        }
        for (id, old, region) in &a.patches {
            let c = s
                .contracts
                .iter()
                .find(|c| c.id == *id)
                .ok_or(Error::Invalid)?;
            let before =
                json!({"id":id,"domain":c.domain,"region":old.region,"version":old.version});
            let after = json!({"id":id,"domain":c.domain,"region":region,"version":old.version.checked_add(1).ok_or(Error::Invalid)?});
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Execute,
                        &Access {
                            publication: None,
                            resource: &p.resources[0],
                            action: Action::Write,
                            columns: &["region"],
                            before: Some(&before),
                            after: Some(&after),
                        },
                        None,
                    )
                    .await?,
            );
        }
        let digest = hash(&(
            who.tenant(),
            p.credential,
            &p.intent_hash,
            revision,
            &s,
            scopes,
            &a.view,
        ))?;
        if !p.digest.is_empty() && p.digest != digest {
            return Err(Error::Conflict);
        }
        p.digest = digest;
        Ok((a, s))
    }
    async fn human(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        p: &Plan,
        s: &Snapshot,
        purpose: Purpose,
    ) -> Result<String> {
        if who.delegated() || who.credential() == p.credential {
            return Err(Error::Denied);
        }
        let owner = self.auth.resume_job(tx, who.tenant(), p.credential).await?;
        let in_chain:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM auth_chain WHERE tenant_id=$1 AND credential=$2 AND principal_id=$3)").bind(who.tenant()).bind(owner.credential()).bind(who.principal()).fetch_one(&mut **tx).await?;
        if in_chain {
            return Err(Error::Denied);
        }
        sqlx::query("SELECT credential FROM fp_people WHERE tenant=$1 AND credential=$2 FOR SHARE")
            .bind(who.tenant())
            .bind(who.credential())
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::Denied)?;
        let mut scopes = vec![];
        let guards: Vec<String> = if p.schedule.is_some() && p.used.is_some() {
            sqlx::query_scalar("SELECT guards FROM fp_flows WHERE tenant=$1 AND plan=$2")
                .bind(who.tenant())
                .bind(&p.id)
                .fetch_one(&mut **tx)
                .await?
        } else {
            views::guards(tx, who.tenant(), p).await?
        };
        for resource in guards {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Query,
                        &Access::full(&resource, Action::Read),
                        None,
                    )
                    .await?,
            );
        }
        for r in &p.resources {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Query,
                        &Access::full(r, Action::Read),
                        None,
                    )
                    .await?,
            );
        }
        let resource = match purpose {
            Purpose::Cost => "plans.cost",
            Purpose::Write if p.schedule.is_some() => "plans.schedule",
            Purpose::Write => "plans.write",
        };
        scopes.push(
            self.auth
                .check(
                    tx,
                    who,
                    self.request,
                    Operation::Execute,
                    &Access::full(resource, Action::Manage),
                    None,
                )
                .await?,
        );
        if purpose == Purpose::Write && p.schedule.is_none() {
            scopes.push(
                self.auth
                    .check(
                        tx,
                        who,
                        self.request,
                        Operation::Execute,
                        &Access::full(&p.resources[0], Action::Write),
                        None,
                    )
                    .await?,
            );
        }
        if p.schedule.is_some() {
            return hash(&scopes);
        }
        hash(&(scopes, &s.versions))
    }
    async fn verify(&self, tx: &mut Tx<'_>, tenant: &str, p: &Plan, s: &Snapshot) -> Result<()> {
        for (&purpose, a) in &p.approvals {
            let who = self.auth.resume_job(tx, tenant, a.credential).await?;
            if self.human(tx, &who, p, s, purpose).await? != a.scope {
                if p.schedule.is_some() {
                    return Err(Error::Denied);
                }
                return Err(Error::Conflict);
            }
        }
        Ok(())
    }
    pub async fn create_plan(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        k: &str,
        r: &PlanRequest,
    ) -> Result<Value> {
        self.build(tx, who, k, r, Planning::Local).await
    }
    async fn build(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        k: &str,
        r: &PlanRequest,
        mode: Planning<'_>,
    ) -> Result<Value> {
        if r.resource_ids.iter().any(|id| !valid(id))
            || r.intent.trim().is_empty()
            || r.intent.len() > 2048
        {
            return Err(Error::Invalid);
        }
        let (id, fresh) = match &mode {
            Planning::Compiled { draft: d, .. } => key(tx, who, "/plans", k, &(r, d)).await?,
            _ => key(tx, who, "/plans", k, r).await?,
        };
        if !fresh {
            return self.get_plan(tx, who, &id).await;
        }
        let mut p = Plan {
            id,
            credential: who.credential(),
            resources: r.resource_ids.clone(),
            intent_hash: match &mode {
                Planning::Compiled { draft: d, .. } => hash(&(&r.intent, d))?,
                _ => hash(&r.intent)?,
            },
            draft: None,
            candidate: match &mode {
                Planning::Compiled { op, .. } => Some(op.clone()),
                _ => None,
            },
            schedule: views::Rule::parse(tx, &r.intent).await?,
            write: r.resource_ids[0] != r.resource_ids[1] && r.intent == WRITE,
            known: if r.resource_ids[0] == r.resource_ids[1] {
                r.intent == EXPIRY
            } else {
                matches!(r.intent.as_str(), READ | WRITE)
            },
            expires: Utc::now() + Duration::minutes(30),
            digest: String::new(),
            approvals: BTreeMap::new(),
            ticket: Uuid::new_v4().to_string(),
            used: None,
        };
        if p.schedule.is_some() || p.candidate.is_some() {
            p.known = true;
        } else if !p.known && matches!(mode, Planning::Discover) {
            p.draft = Some(gateway::quote(who, &r.intent)?);
            p.known = true;
        }
        let (a, _) = self.analyze(tx, who, &mut p).await?;
        check_targets(tx, who.tenant(), &p, &a).await?;
        p.save(tx, who.tenant()).await?;
        Ok(p.render(a, true))
    }
    pub async fn get_plan(&self, tx: &mut Tx<'_>, who: &Identity, id: &str) -> Result<Value> {
        let (mut p, call) = gateway::read_plan(tx, who.tenant(), id).await?;
        let owner = self.auth.resume_job(tx, who.tenant(), p.credential).await?;
        let (a, s) = self.analyze(tx, &owner, &mut p).await?;
        if who.credential() != p.credential {
            if !a.high && !p.write && p.schedule.is_none() {
                return Err(Error::Denied);
            }
            let cost = if a.high {
                self.human(tx, who, &p, &s, Purpose::Cost).await
            } else {
                Err(Error::Denied)
            };
            match cost {
                Ok(_) => (),
                Err(Error::Denied) if p.write || p.schedule.is_some() => {
                    self.human(tx, who, &p, &s, Purpose::Write).await?;
                }
                Err(e) => return Err(e),
            }
        }
        if !p.expired() {
            self.verify(tx, who.tenant(), &p, &s).await?
        }
        let mut view = p.render(a, who.credential() == p.credential);
        if let Some((state, reference)) = call {
            state.annotate(&mut view, reference)?;
        }
        Ok(view)
    }
    pub async fn approve_plan(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        k: &str,
        r: &ApprovalRequest,
        purpose: Purpose,
    ) -> Result<Value> {
        let mut p = load(tx, who.tenant(), &r.plan_id).await?;
        let owner = self.auth.resume_job(tx, who.tenant(), p.credential).await?;
        let (a, s) = self.analyze(tx, &owner, &mut p).await?;
        p.check(&r.digest, &a)?;
        if !(match purpose {
            Purpose::Cost => a.high,
            Purpose::Write => p.write || p.schedule.is_some(),
        }) {
            return Err(Error::Invalid);
        }
        let scope = self.human(tx, who, &p, &s, purpose).await?;
        if p.used.is_none() {
            check_targets(tx, who.tenant(), &p, &a).await?;
        }
        self.verify(tx, who.tenant(), &p, &s).await?;
        let (id, fresh) = key(tx, who, "/approvals", k, &(r, purpose)).await?;
        if fresh {
            if p.approvals.contains_key(&purpose)
                || p.approvals
                    .values()
                    .any(|v| v.credential == who.credential())
            {
                return Err(Error::Conflict);
            }
            for v in p.approvals.values() {
                if self
                    .auth
                    .resume_job(tx, who.tenant(), v.credential)
                    .await?
                    .principal()
                    == who.principal()
                {
                    return Err(Error::Denied);
                }
            }
            p.approvals.insert(
                purpose,
                Approval {
                    credential: who.credential(),
                    scope,
                    expires: p.expires.min(Utc::now() + Duration::minutes(10)),
                },
            );
            p.save(tx, who.tenant()).await?;
        }
        let a = p.approvals.get(&purpose).ok_or(Error::Conflict)?;
        if a.credential != who.credential() {
            return Err(Error::Denied);
        }
        Ok(json!({"id":id,"expires_at":a.expires}))
    }
    pub async fn run_plan(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        k: &str,
        r: &Run,
    ) -> Result<jobs::Registration> {
        if !matches!(r.replay_mode.as_deref(), None | Some("deterministic")) {
            return Err(Error::Invalid);
        }
        let mut p = load(tx, who.tenant(), &r.plan_id).await?;
        if p.schedule.is_some() || p.draft.is_some() {
            return Err(Error::Denied);
        }
        let (a, s) = self.analyze(tx, who, &mut p).await?;
        self.verify(tx, who.tenant(), &p, &s).await?;
        // The plan row is locked. Check the actor's existing request before
        // testing the target, which the original execution may have changed.
        // enqueue still arbitrates concurrent submissions across plans.
        let body = serde_json::to_vec(r).map_err(|_| Error::Invalid)?;
        let registered: Option<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT operation,digest FROM fj_requests WHERE tenant=$1 AND actor=$2
             AND method='POST' AND path='/runs' AND key=$3",
        )
        .bind(who.tenant())
        .bind(who.principal())
        .bind(k)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some((_, digest)) = &registered {
            if *digest != Sha256::digest(&body).to_vec() {
                return Err(Error::IdempotencyConflict);
            }
        }
        p.check(&r.digest, &a)?;
        if !p.ready(&a) || r.approval_id.as_ref() != (a.high || p.write).then_some(&p.ticket) {
            return Err(Error::Denied);
        }
        if let Some(used) = &p.used {
            if registered.as_ref().map(|(id, _)| id) != Some(used) {
                return Err(Error::Conflict);
            }
        } else {
            check_targets(tx, who.tenant(), &p, &a).await?;
        }
        let grant = jobs::Grant {
            tenant: who.tenant(),
            actor: who.principal(),
            generation: &p.digest,
            action: jobs::Action::Submit("POST", "/runs"),
        };
        let op = jobs::enqueue(
            tx,
            &grant,
            k,
            &body,
            if a.high {
                jobs::Tier::Batch
            } else {
                jobs::Tier::Interactive
            },
            json!({"worker":"plans","plan_id":p.id}),
        )
        .await?;
        if a.high || p.write {
            if let Some(id) = &p.used {
                if id != &op.id {
                    return Err(Error::Conflict);
                }
            } else {
                p.used = Some(op.id.clone());
                p.save(tx, who.tenant()).await?
            }
        }
        Ok(op)
    }
}
async fn check_targets(tx: &mut Tx<'_>, tenant: &str, p: &Plan, a: &Analysis) -> Result<()> {
    for (id, t, _) in &a.patches {
        sqlx::query("SELECT version FROM fp_targets WHERE tenant=$1 AND resource=$2 AND id=$3 AND version=$4 AND region IS NOT DISTINCT FROM $5 FOR SHARE").bind(tenant).bind(&p.resources[0]).bind(id).bind(t.version).bind(&t.region).fetch_optional(&mut **tx).await?.ok_or(Error::TargetChanged)?;
    }
    Ok(())
}
/// Compare every old image and retain it in the same transaction as job publication.
async fn apply(
    tx: &mut Tx<'_>,
    tenant: &str,
    job: &str,
    resource: &str,
    changes: &[(String, Target, String)],
) -> Result<()> {
    for (id, t, region) in changes {
        compare_and_set(tx, tenant, resource, id, t, Some(region)).await?;
        sqlx::query("INSERT INTO fp_history VALUES($1,$2,$3,$4,$5,$6)")
            .bind(tenant)
            .bind(job)
            .bind(resource)
            .bind(id)
            .bind(t.version)
            .bind(&t.region)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}
impl Service<'_> {
    async fn execute(
        &self,
        tx: &mut Tx<'_>,
        lease: &jobs::Lease,
        g: &jobs::Grant<'_>,
        id: &str,
    ) -> Result<()> {
        let mut p = load(tx, g.tenant, id).await?;
        let who = self.auth.resume_job(tx, g.tenant, p.credential).await?;
        if who.principal() != lease.actor {
            return Err(Error::Denied);
        }
        let (a, s) = self.analyze(tx, &who, &mut p).await?;
        p.check(&lease.generation, &a)?;
        if !p.ready(&a) || ((a.high || p.write) && p.used.as_ref() != Some(&lease.id)) {
            return Err(Error::Denied);
        }
        self.verify(tx, g.tenant, &p, &s).await?;
        apply(tx, g.tenant, &lease.id, &p.resources[0], &a.patches).await?;
        self.analyze(tx, &who, &mut p).await?;
        self.verify(tx, g.tenant, &p, &s).await?;
        if p.expired() {
            return Err(Error::Expired);
        }
        lease
            .finish(
                tx,
                g,
                Ok(jobs::Success {
                    resource_id: None,
                    dataset: Some((format!("ds_{}", lease.id), a.rows)),
                    matched: a.matched,
                    review: a.total - a.matched,
                    gaps: if a.total > a.matched {
                        vec!["unmatched".into()]
                    } else {
                        vec![]
                    },
                }),
            )
            .await?;
        Ok(())
    }
    /// Dispatch only plan jobs. Domain failures are persisted after rolling back all effects.
    pub async fn process(&self, pool: &PgPool, tenant: &str, lease: &jobs::Lease) -> Result<()> {
        let mut tx = jobs::begin(pool, tenant).await?;
        let g = jobs::Grant {
            tenant,
            actor: &lease.actor,
            generation: &lease.generation,
            action: jobs::Action::Execute(&lease.id),
        };
        let (input, _) = lease.lock(&mut tx, &g).await?;
        let id = input["plan_id"].as_str().ok_or(Error::Invalid)?;
        use sqlx::Acquire;
        let mut work = tx.begin().await?;
        match self.execute(&mut work, lease, &g, id).await {
            Ok(()) => work.commit().await?,
            Err(e @ (Error::Storage | Error::Lease)) => return Err(e),
            Err(e) => {
                work.rollback().await?;
                lease
                    .finish(
                        &mut tx,
                        &g,
                        Err(jobs::Failure {
                            code: match e {
                                Error::Conflict => "PLAN_CONFLICT",
                                Error::Expired => "PLAN_EXPIRED",
                                _ => "PLAN_DENIED",
                            }
                            .into(),
                            request_id: self.request.to_string(),
                            retryable: false,
                        }),
                    )
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

impl Service<'_> {
    /// Only release job results when the current source and scope still match.
    pub async fn release_job(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        plan: &str,
        job: &str,
    ) -> Result<Value> {
        let mut p = load(tx, who.tenant(), plan).await?;
        let (_, s) = self.analyze(tx, who, &mut p).await?;
        self.verify(tx, who.tenant(), &p, &s).await?;
        let g = jobs::Grant {
            tenant: who.tenant(),
            actor: who.principal(),
            generation: &p.digest,
            action: jobs::Action::Release(job),
        };
        Ok(jobs::get_job(tx, &g, job).await?)
    }
    /// Invoke for each page, even when an earlier page was authorized.
    pub async fn rows(
        &self,
        tx: &mut Tx<'_>,
        who: &Identity,
        plan: &str,
        job: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Value> {
        let mut p = load(tx, who.tenant(), plan).await?;
        let (_, s) = self.analyze(tx, who, &mut p).await?;
        self.verify(tx, who.tenant(), &p, &s).await?;
        let dataset = format!("ds_{job}");
        let g = jobs::Grant {
            tenant: who.tenant(),
            actor: who.principal(),
            generation: &p.digest,
            action: jobs::Action::Rows(&dataset),
        };
        Ok(jobs::list_rows_at(tx, &g, &dataset, cursor, limit, Some(job)).await?)
    }
}

/// Trusted ingestion adapter. Atomically replace an existing target after a source edit.
/// Republish all affected snapshots in this transaction.
pub async fn compare_and_set(
    tx: &mut Tx<'_>,
    tenant: &str,
    resource: &str,
    id: &str,
    t: &Target,
    region: Option<&str>,
) -> Result<()> {
    if region.is_some_and(|r| !valid(r)) || t.version == i64::MAX {
        return Err(Error::Invalid);
    }
    let updated=sqlx::query("UPDATE fp_targets SET version=version+1,region=$6 WHERE tenant=$1 AND resource=$2 AND id=$3 AND version=$4 AND region IS NOT DISTINCT FROM $5").bind(tenant).bind(resource).bind(id).bind(t.version).bind(&t.region).bind(region).execute(&mut **tx).await?;
    if updated.rows_affected() != 1 {
        return Err(Error::Conflict);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguity_and_incomplete_extraction_block_execution() {
        let p = Plan {
            id: "p".into(),
            credential: Uuid::new_v4(),
            resources: ["left".into(), "right".into()],
            intent_hash: String::new(),
            draft: None,
            candidate: None,
            schedule: None,
            write: false,
            known: false,
            expires: Utc::now() + Duration::hours(1),
            digest: "d".into(),
            approvals: BTreeMap::new(),
            ticket: String::new(),
            used: None,
        };
        let s = Snapshot {
            contracts: vec![],
            customers: vec![],
            from: "2027-01-01".parse().unwrap(),
            before: "2027-04-01".parse().unwrap(),
            versions: ["v1".into(), "v2".into()],
            complete: false,
            cost_cents: 0,
            threshold_cents: 100,
            budget_cents: 500,
        };
        let a = calculate(&s, &p).unwrap();
        assert_eq!(
            a.view["unresolved"],
            json!(["incomplete_extraction", "specify_renewal_metric_and_effect"])
        );
        assert_eq!(p.check("d", &a), Err(Error::Unresolved));
        assert_eq!(p.check("changed", &a), Err(Error::Conflict));
    }
    #[test]
    fn exact_decimal() {
        assert_eq!(money(1), "0.01");
        assert_eq!(money(u64::MAX.into()), "184467440737095516.15");
    }
}
