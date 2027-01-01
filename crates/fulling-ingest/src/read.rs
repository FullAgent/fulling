use super::*;
pub(super) async fn lock(tx: &mut Tx<'_>, id: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,211))")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn save(
    tx: &mut Tx<'_>,
    tenant: &str,
    s: &Source,
    job: &str,
    version: i64,
    units: &Value,
) -> Result<()> {
    let mut units = units.clone();
    super::project::project(tx, tenant, s, version, &mut units).await?;
    sqlx::query("INSERT INTO fi_versions VALUES($1,$2,$3,$4,$5,$6)")
        .bind(tenant)
        .bind(&s.resource)
        .bind(version)
        .bind(job)
        .bind(json!(s))
        .bind(units)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub(super) async fn publish(
    tx: &mut Tx<'_>,
    tenant: &str,
    s: &Source,
    job: &str,
    mut units: Vec<Value>,
) -> Result<jobs::Success> {
    lock(tx, &s.resource).await?;
    let previous:Option<(i64,Value)>=sqlx::query_as("SELECT version,metadata FROM fi_versions WHERE tenant=$1 AND resource=$2 ORDER BY version DESC LIMIT 1").bind(tenant).bind(&s.resource).fetch_optional(&mut **tx).await?;
    let version = previous.as_ref().map_or(1, |(n, _)| n + 1);
    if let Some((_, m)) = previous
        && m["watermark"].as_i64() > s.watermark
    {
        return Err(Error::Conflict);
    }
    if s.kind == "document" && version == 1 {
        sqlx::query("INSERT INTO auth_original_version SELECT tenant_id,resource_id,job,$4
            FROM auth_origin WHERE tenant_id=$1 AND resource_id=$2 AND job=$3 AND generation IS NOT NULL
            ON CONFLICT DO NOTHING").bind(tenant).bind(&s.resource).bind(job).bind(version).execute(&mut **tx).await?;
    }
    let mut tasks = vec![];
    for (i, u) in units.iter_mut().enumerate() {
        let quote = hash(
            json!([
                i,
                u,
                if s.connection.is_none() {
                    &s.digest
                } else {
                    ""
                }
            ])
            .to_string(),
        );
        u["evidence_id"] = hash(json!([job, i, quote]).to_string()).into();
        u["quote_hash"] = quote.clone().into();
        if u["review"] == true {
            let old:Option<(String,Value)>=sqlx::query_as("SELECT r.id,o.change FROM fi_reviews r JOIN fi_overrides o USING(tenant,id) WHERE tenant=$1 AND resource=$2 AND quote=$3 ORDER BY version DESC LIMIT 1").bind(tenant).bind(&s.resource).bind(&quote).fetch_optional(&mut **tx).await?;
            if let Some((id, change)) = old
                && change["carryover_policy"] == "quote_hash_match"
            {
                apply(u, &id, &change)?;
            } else {
                tasks.push((i as i32, quote));
            }
        }
    }
    if tasks.len() > 256 {
        return Err(Error::Invalid);
    }
    let review = tasks.len() as u64;
    let matched = units.len() as u64 - review;
    save(tx, tenant, s, job, version, &Value::Array(units)).await?;
    for (i, q) in tasks {
        let kind = format!(
            "{}_{}",
            if s.connection.is_some() {
                "incomplete_row"
            } else {
                "uncertain_page"
            },
            i + 1
        );
        sqlx::query("INSERT INTO fi_reviews VALUES($1,$2,$3,$4,$5,$6,$7)")
            .bind(tenant)
            .bind(Uuid::new_v4().to_string())
            .bind(&s.resource)
            .bind(version)
            .bind(i)
            .bind(q)
            .bind(kind)
            .execute(&mut **tx)
            .await?;
    }
    Ok(jobs::Success {
        resource_id: Some(s.resource.clone()),
        dataset: None,
        matched,
        review,
        gaps: if review > 0 {
            vec!["review_required".into()]
        } else {
            vec![]
        },
    })
}
fn apply(u: &mut Value, id: &str, change: &Value) -> Result<()> {
    let v = &change["override_value"];
    if u.get("page").is_some() {
        if super::project::structured(v) {
            u["fields"] = v.clone();
            if u["text"].as_str().is_none_or(|s| s.trim().is_empty()) {
                u["text"] = v.to_string().into();
            }
        } else if v.as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err(Error::Invalid);
        } else {
            u["text"] = v.clone();
            u["fields"] = Value::Null;
        }
    } else {
        let fields = u["fields"].as_object_mut().ok_or(Error::Invalid)?;
        let patch = v.as_object().ok_or(Error::Invalid)?;
        for (k, v) in patch {
            if !fields.contains_key(k) || v.is_array() || v.is_object() {
                return Err(Error::Invalid);
            }
            fields.insert(k.clone(), v.clone());
        }
        if fields
            .values()
            .any(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            return Err(Error::Invalid);
        }
    }
    u["override_id"] = id.into();
    u["review"] = false.into();
    Ok(())
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub status: Option<String>,
    pub resource_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolution {
    reason: String,
    override_value: Value,
    carryover_policy: Option<String>,
}
pub struct Snapshot {
    pub resource: Value,
    pub job: String,
    pub units: Value,
}
fn metadata(s: &Source, n: i64) -> Value {
    json!({"id":s.resource,"domain_id":s.domain,"name":s.name,"kind":s.kind,"version":n,"status":"published"})
}
impl Context<'_> {
    /// Use in jobs::begin, roll back on error and recheck before releasing derived data.
    pub async fn snapshot(
        &self,
        tx: &mut Tx<'_>,
        id: &str,
        version: Option<i64>,
    ) -> Result<Snapshot> {
        let t = self.who.tenant();
        let (n,sqlx::types::Json(s),job):(i64,sqlx::types::Json<Source>,String)=sqlx::query_as("SELECT version,metadata,job FROM fi_versions WHERE tenant=$1 AND resource=$2 AND ($3::bigint IS NULL OR version=$3) ORDER BY version DESC LIMIT 1").bind(t).bind(id).bind(version).fetch_optional(&mut **tx).await?.ok_or(Error::Missing)?;
        let g = s.check(self, tx, Operation::Query, Action::Read).await?;
        let units = sqlx::query_scalar(
            "SELECT units FROM fi_versions WHERE tenant=$1 AND resource=$2 AND version=$3",
        )
        .bind(t)
        .bind(id)
        .bind(n)
        .fetch_one(&mut **tx)
        .await?;
        if s.check(self, tx, Operation::Publish, Action::Read).await? != g {
            return Err(auth::Error::Forbidden.into());
        }
        Ok(Snapshot {
            resource: metadata(&s, n),
            job,
            units,
        })
    }
    async fn stamp(&self, tx: &mut Tx<'_>, p: &Page, reviews: bool) -> Result<String> {
        let state:Value=sqlx::query_scalar("SELECT jsonb_build_array(revocation_epoch,(SELECT count(*) FROM fi_versions WHERE tenant=$1),(SELECT jsonb_agg(id ORDER BY id) FROM auth_policies WHERE tenant_id=$1 AND (expires_at IS NULL OR expires_at>clock_timestamp()))) FROM auth_tenants WHERE tenant_id=$1")
            .bind(self.who.tenant()).fetch_one(&mut **tx).await?;
        Ok(hash(
            json!([
                state,
                self.who.credential(),
                reviews,
                p.resource_id,
                p.status
            ])
            .to_string(),
        ))
    }
    pub async fn list(&self, tx: &mut Tx<'_>, p: Page, reviews: bool) -> Result<Value> {
        let limit = p.limit.unwrap_or(20);
        if !(1..=100).contains(&limit)
            || (!reviews && (p.status.is_some() || p.resource_id.is_some()))
            || !matches!(p.status.as_deref(), None | Some("pending" | "resolved"))
        {
            return Err(Error::Invalid);
        }
        let t = self.who.tenant();
        let query = if reviews {
            "WITH latest AS (SELECT DISTINCT ON(resource) resource,job FROM fi_versions WHERE tenant=$1 ORDER BY resource,version DESC)
 SELECT r.id,v.metadata,r.version,jsonb_build_object('id',r.id,'resource_id',r.resource,'resource_version',r.version,'kind',r.kind,'quote_hash',r.quote,'status',CASE WHEN o.id IS NULL THEN 'pending' ELSE 'resolved' END)||coalesce(o.change,'{}') FROM fi_reviews r JOIN fi_versions v USING(tenant,resource,version) JOIN latest l ON l.resource=r.resource LEFT JOIN fi_overrides o ON o.tenant=r.tenant AND o.id=r.id WHERE r.tenant=$1 AND (o.id IS NOT NULL OR v.job=l.job) AND ($2::text IS NULL OR r.resource=$2) AND ($3::text IS NULL OR ($3='pending')=(o.id IS NULL)) AND r.id>$4 ORDER BY r.id LIMIT 128"
        } else {
            "SELECT DISTINCT ON(resource) resource,metadata,version,'{}'::jsonb FROM fi_versions WHERE tenant=$1 AND $2::text IS NULL AND $3::text IS NULL AND resource>$4 ORDER BY resource,version DESC LIMIT 128"
        };
        let stamp = self.stamp(tx, &p, reviews).await?;
        let mut cursor = String::new();
        if let Some(token) = &p.cursor {
            let (id, tag) = token.split_once('.').ok_or(auth::Error::Stale)?;
            if tag != hash(format!("{stamp}{id}")) {
                return Err(auth::Error::Stale.into());
            }
            cursor = id.to_owned();
        }
        let mut items = vec![];
        let mut checks = vec![];
        let mut out = json!({});
        'scan: loop {
            let batch: Vec<(String, sqlx::types::Json<Source>, i64, Value)> = sqlx::query_as(query)
                .bind(t)
                .bind(&p.resource_id)
                .bind(&p.status)
                .bind(&cursor)
                .fetch_all(&mut **tx)
                .await?;
            let done = batch.len() < 128;
            for (id, sqlx::types::Json(s), n, v) in batch {
                cursor = id.clone();
                match s.check(self, tx, Operation::Query, Action::Read).await {
                    Err(Error::Auth(auth::Error::Forbidden)) => continue,
                    Err(e) => return Err(e),
                    Ok(g) => {
                        if items.len() == limit as usize {
                            out["next_cursor"] = checks
                                .last()
                                .map(|(id, _, _): &(String, Source, String)| {
                                    format!("{}.{}", id, hash(format!("{stamp}{id}")))
                                })
                                .into();
                            break 'scan;
                        }
                        items.push(if reviews { v } else { metadata(&s, n) });
                        checks.push((id, s, g));
                    }
                }
            }
            if done {
                break;
            }
        }
        for (_, s, g) in checks {
            if s.check(self, tx, Operation::Publish, Action::Read).await? != g {
                return Err(auth::Error::Forbidden.into());
            }
        }
        if stamp != self.stamp(tx, &p, reviews).await? {
            return Err(auth::Error::Stale.into());
        }
        out["items"] = items.into();
        Ok(out)
    }
    pub async fn resolve(
        &self,
        tx: &mut Tx<'_>,
        id: &str,
        key: &str,
        body: &[u8],
    ) -> Result<Value> {
        let r: Resolution = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
        let policy = r
            .carryover_policy
            .unwrap_or_else(|| "quote_hash_match".into());
        if !valid(&r.reason) || !matches!(policy.as_str(), "quote_hash_match" | "strict_version") {
            return Err(Error::Invalid);
        }
        let change =
            json!({"override_value":r.override_value,"reason":r.reason,"carryover_policy":policy});
        let t = self.who.tenant();
        let (sqlx::types::Json(s),job,n,slot,q,kind):(sqlx::types::Json<Source>,String,i64,i32,String,String)=sqlx::query_as("SELECT metadata,job,version,slot,quote,kind FROM fi_reviews JOIN fi_versions USING(tenant,resource,version) WHERE tenant=$1 AND id=$2").bind(t).bind(id).fetch_optional(&mut **tx).await?.ok_or(Error::Missing)?;
        for action in [Action::Read, Action::Write] {
            s.check(self, tx, Operation::Execute, action).await?;
        }
        lock(tx, &s.resource).await?;
        let actor = self.who.principal();
        let old: Option<(String, Vec<u8>, Value)> = sqlx::query_as(
            "SELECT actor,key_hash,change FROM fi_overrides WHERE tenant=$1 AND id=$2",
        )
        .bind(t)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        let digest = Sha256::digest(key).to_vec();
        if let Some(old) = old {
            if old != (actor.into(), digest, change.clone()) {
                return Err(Error::Conflict);
            }
        } else {
            let (current,source,mut units):(i64,String,Value)=sqlx::query_as("SELECT version,job,units FROM fi_versions WHERE tenant=$1 AND resource=$2 ORDER BY version DESC LIMIT 1").bind(t).bind(&s.resource).fetch_one(&mut **tx).await?;
            if source != job {
                return Err(Error::Conflict);
            }
            apply(&mut units[slot as usize], id, &change)?;
            sqlx::query(
                "INSERT INTO fi_overrides(tenant,id,actor,key_hash,change) VALUES($1,$2,$3,$4,$5)",
            )
            .bind(t)
            .bind(id)
            .bind(actor)
            .bind(digest)
            .bind(&change)
            .execute(&mut **tx)
            .await?;
            save(tx, t, &s, &job, current + 1, &units).await?;
        }
        for action in [Action::Read, Action::Write] {
            s.check(self, tx, Operation::Publish, action).await?;
        }
        let mut v = json!({"id":id,"resource_id":s.resource,"resource_version":n,"quote_hash":q,"kind":kind,"status":"resolved"});
        v.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        Ok(v)
    }
}

#[test]
fn reject_partial_or_unknown_row_corrections() {
    for fields in [
        json!({"other":"west"}),
        json!({"id":"b"}),
        json!({"region":""}),
    ] {
        let mut unit = json!({"row":1,"fields":{"id":"a","region":null},"review":true});
        assert!(apply(&mut unit, "review", &json!({"override_value":fields})).is_err());
    }
}
