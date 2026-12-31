//! All operations require a tenant-bound READ COMMITTED transaction.
//! Roll back on any error. See README for authorization and lock ordering.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};

pub type Tx<'a> = Transaction<'a, Postgres>;
type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, PartialEq)]
pub enum Error {
    Invalid,
    Conflict,
    Forbidden,
    Missing,
    Expired,
    LostLease,
    Storage(Option<String>),
}
impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Self::Storage(
            e.as_database_error()
                .and_then(|x| x.code().map(|c| c.into_owned())),
        )
    }
}

pub async fn begin(pool: &PgPool, tenant: &str) -> Result<Tx<'static>> {
    if tenant.is_empty() {
        return Err(Error::Forbidden);
    }
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.tenant_id',$1,true)")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

/// Server-side decisions from the auth adapter only.
pub struct Grant<'a> {
    pub tenant: &'a str,
    pub actor: &'a str,
    pub generation: &'a str,
    pub action: Action<'a>,
}
#[derive(PartialEq)]
pub enum Action<'a> {
    Submit(&'a str, &'a str),
    Cancel(&'a str),
    Poll(&'a str),
    Release(&'a str),
    Execute(&'a str),
    Rows(&'a str),
}
impl Grant<'_> {
    fn require(&self, a: Action<'_>) -> Result<()> {
        if self.action != a || [self.actor, self.tenant, self.generation].contains(&"") {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
}

pub struct Registration {
    pub id: String,
    pub fresh: bool,
}
async fn register(
    tx: &mut Tx<'_>,
    g: &Grant<'_>,
    method: &str,
    path: &str,
    key: &str,
    body: &[u8],
) -> Result<Registration> {
    if key.is_empty() || key.len() > 512 {
        return Err(Error::Invalid);
    }
    let digest = Sha256::digest(body).to_vec();
    let id:Option<String>=sqlx::query_scalar("INSERT INTO fj_requests(tenant,actor,method,path,key,digest) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING RETURNING operation")
 .bind(g.tenant).bind(g.actor).bind(method).bind(path).bind(key).bind(&digest).fetch_optional(&mut **tx).await?;
    if let Some(id) = id {
        return Ok(Registration { id, fresh: true });
    }
    let (id,old):(String,Vec<u8>)=sqlx::query_as("SELECT operation,digest FROM fj_requests WHERE tenant=$1 AND actor=$2 AND method=$3 AND path=$4 AND key=$5")
 .bind(g.tenant).bind(g.actor).bind(method).bind(path).bind(key).fetch_one(&mut **tx).await?;
    if digest != old {
        return Err(Error::Conflict);
    }
    Ok(Registration { id, fresh: false })
}

pub enum Tier {
    Interactive,
    Batch,
}
pub async fn enqueue(
    tx: &mut Tx<'_>,
    g: &Grant<'_>,
    key: &str,
    body: &[u8],
    tier: Tier,
    input: Value,
) -> Result<Registration> {
    let Action::Submit(method, path) = g.action else {
        return Err(Error::Forbidden);
    };
    g.require(Action::Submit(method, path))?;
    let op = register(tx, g, method, path, key, body).await?;
    if op.fresh {
        sqlx::query(
            "INSERT INTO fj_jobs(tenant,id,actor,generation,tier,input) VALUES($1,$2,$3,$4,$5,$6)",
        )
        .bind(g.tenant)
        .bind(&op.id)
        .bind(g.actor)
        .bind(g.generation)
        .bind(match tier {
            Tier::Interactive => "interactive",
            Tier::Batch => "batch",
        })
        .bind(input)
        .execute(&mut **tx)
        .await?;
    }
    Ok(op)
}

pub struct Lease {
    pub id: String,
    pub actor: String,
    pub generation: String,
    tenant: String,
    attempt: i64,
}
pub async fn claim(
    pool: &PgPool,
    tenant: &str,
    capacity: i64,
    seconds: i32,
) -> Result<Option<Lease>> {
    claim_for(pool, tenant, capacity, seconds, None).await
}
pub async fn claim_for(
    pool: &PgPool,
    tenant: &str,
    capacity: i64,
    seconds: i32,
    worker: Option<&str>,
) -> Result<Option<Lease>> {
    claim_filtered(pool, tenant, capacity, seconds, worker, None).await
}

pub async fn claim_document(pool: &PgPool, tenant: &str) -> Result<Option<Lease>> {
    claim_filtered(pool, tenant, 2, 90, Some("ingest"), Some("document")).await
}

async fn claim_filtered(
    pool: &PgPool,
    tenant: &str,
    capacity: i64,
    seconds: i32,
    worker: Option<&str>,
    kind: Option<&str>,
) -> Result<Option<Lease>> {
    if capacity < 1 || seconds < 1 {
        return Err(Error::Invalid);
    }
    let mut tx = begin(pool, tenant).await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,206))")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let row=sqlx::query("WITH candidate AS (
 SELECT id FROM fj_jobs WHERE tenant=$1 AND ($4::text IS NULL OR input->>'worker'=$4) AND ($5::text IS NULL OR input->>'kind'=$5) AND (state='queued' OR (state='running' AND lease_until<=statement_timestamp()))
 AND (SELECT count(*) FROM fj_jobs WHERE tenant=$1 AND state='running' AND lease_until>statement_timestamp())<$2
 ORDER BY tier DESC,created,id LIMIT 1 FOR UPDATE SKIP LOCKED)
 UPDATE fj_jobs j SET state='running',attempt=attempt+1,lease_until=clock_timestamp()+make_interval(secs=>$3::int)
 FROM candidate c WHERE j.tenant=$1 AND j.id=c.id RETURNING j.id,actor,generation,attempt")
 .bind(tenant).bind(capacity).bind(seconds).bind(worker).bind(kind).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(row.map(|r| Lease {
        id: r.get("id"),
        actor: r.get("actor"),
        generation: r.get("generation"),
        tenant: tenant.into(),
        attempt: r.get("attempt"),
    }))
}

impl Lease {
    /// Worker-only terminal path after a definitive auth denial. Never releases data.
    pub async fn revoked(&self, tx: &mut Tx<'_>) -> Result<()> {
        let n = sqlx::query(
            "UPDATE fj_jobs SET state='cancelled',lease_until=NULL
            WHERE tenant=$1 AND id=$2 AND attempt=$3 AND state='running'
              AND lease_until>clock_timestamp() AND actor=$4 AND generation=$5",
        )
        .bind(&self.tenant)
        .bind(&self.id)
        .bind(self.attempt)
        .bind(&self.actor)
        .bind(&self.generation)
        .execute(&mut **tx)
        .await?;
        fenced(n.rows_affected())
    }
    pub async fn lock(&self, tx: &mut Tx<'_>, g: &Grant<'_>) -> Result<(Value, Option<Value>)> {
        g.require(Action::Execute(&self.id))?;
        if self.tenant != g.tenant || self.actor != g.actor || self.generation != g.generation {
            return Err(Error::Forbidden);
        }
        sqlx::query_as("SELECT input,checkpoint FROM fj_jobs WHERE tenant=$1 AND id=$2 AND attempt=$3 AND state='running' AND lease_until>clock_timestamp() AND actor=$4 AND generation=$5 FOR UPDATE")
 .bind(g.tenant).bind(&self.id).bind(self.attempt).bind(g.actor).bind(g.generation).fetch_optional(&mut **tx).await?.ok_or(Error::LostLease)
    }
    pub async fn heartbeat(
        &self,
        tx: &mut Tx<'_>,
        g: &Grant<'_>,
        seconds: i32,
        progress: Value,
        checkpoint: Value,
    ) -> Result<()> {
        if seconds < 1 || !progress.is_object() {
            return Err(Error::Invalid);
        }
        self.lock(tx, g).await?;
        let n=sqlx::query("UPDATE fj_jobs SET lease_until=clock_timestamp()+make_interval(secs=>$3::int),progress=$4,checkpoint=$5 WHERE tenant=$1 AND id=$2 AND lease_until>clock_timestamp()")
 .bind(g.tenant).bind(&self.id).bind(seconds).bind(progress).bind(checkpoint).execute(&mut **tx).await?;
        fenced(n.rows_affected())
    }
}
fn fenced(n: u64) -> Result<()> {
    if n == 1 {
        Ok(())
    } else {
        Err(Error::LostLease)
    }
}

pub struct Success {
    pub resource_id: Option<String>,
    pub dataset: Option<(String, Vec<Value>)>,
    pub matched: u64,
    pub review: u64,
    pub gaps: Vec<String>,
}
pub struct Failure {
    pub code: String,
    pub request_id: String,
    pub retryable: bool,
}

impl Lease {
    pub async fn finish(
        &self,
        tx: &mut Tx<'_>,
        g: &Grant<'_>,
        outcome: std::result::Result<Success, Failure>,
    ) -> Result<()> {
        self.lock(tx, g).await?;
        let (state, result, error, resource) = match outcome {
            Err(e) => (
                "failed",
                None,
                Some(
                    json!({"code":e.code,"message":"Job failed","request_id":e.request_id,"retryable":e.retryable}),
                ),
                None,
            ),
            Ok(s) => {
                if s.gaps.iter().any(|v| v.trim().is_empty()) {
                    return Err(Error::Invalid);
                }
                let mut result = json!({"version":self.id,"complete":s.gaps.is_empty(),"gaps":s.gaps,"matched":s.matched,"review":s.review});
                if let Some((dataset, items)) = s.dataset {
                    if dataset.is_empty() || items.iter().any(|i| !valid_item(i)) {
                        return Err(Error::Invalid);
                    }
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,218))")
                        .bind(&dataset)
                        .execute(&mut **tx)
                        .await?;
                    sqlx::query("INSERT INTO fj_versions(tenant,dataset,version) VALUES($1,$2,$3)")
                        .bind(g.tenant)
                        .bind(&dataset)
                        .bind(&self.id)
                        .execute(&mut **tx)
                        .await?;
                    for (index, chunk) in items.chunks(500).enumerate() {
                        sqlx::query("INSERT INTO fj_rows SELECT $1,$2,$3::bigint+n,item FROM jsonb_array_elements($4) WITH ORDINALITY AS r(item,n)")
 .bind(g.tenant).bind(&self.id).bind((index*500) as i64).bind(sqlx::types::Json(chunk)).execute(&mut **tx).await?;
                    }
                    result["dataset_id"] = Value::String(dataset);
                }
                ("succeeded", Some(result), None, s.resource_id)
            }
        };
        let n=sqlx::query("UPDATE fj_jobs SET state=$3,result=$4,error=$5,resource=$6,lease_until=NULL WHERE tenant=$1 AND id=$2 AND lease_until>clock_timestamp()")
 .bind(g.tenant).bind(&self.id).bind(state).bind(result).bind(error).bind(resource).execute(&mut **tx).await?;
        fenced(n.rows_affected())
    }
}
fn valid_item(v: &Value) -> bool {
    v.is_object()
        && v.get("evidence_id")
            .is_none_or(|id| id.as_str().is_some_and(|s| !s.is_empty()))
}

pub async fn cancel(
    tx: &mut Tx<'_>,
    g: &Grant<'_>,
    id: &str,
    key: &str,
    body: &[u8],
) -> Result<Value> {
    g.require(Action::Cancel(id))?;
    if register(tx, g, "POST", &format!("/jobs/{id}/cancel"), key, body)
        .await?
        .fresh
    {
        sqlx::query("UPDATE fj_jobs SET state='cancelled',lease_until=NULL WHERE tenant=$1 AND id=$2 AND state IN ('queued','running')")
 .bind(g.tenant).bind(id).execute(&mut **tx).await?;
    }
    status(tx, g, id, false).await
}
pub async fn get_job(tx: &mut Tx<'_>, g: &Grant<'_>, id: &str) -> Result<Value> {
    match g.action {
        Action::Release(_) => g.require(Action::Release(id))?,
        _ => g.require(Action::Poll(id))?,
    }
    status(tx, g, id, matches!(g.action, Action::Release(_))).await
}
async fn status(tx: &mut Tx<'_>, g: &Grant<'_>, id: &str, release: bool) -> Result<Value> {
    let r=sqlx::query("SELECT state,tier,progress,result,error,resource,actor,generation FROM fj_jobs WHERE tenant=$1 AND id=$2")
 .bind(g.tenant).bind(id).fetch_optional(&mut **tx).await?.ok_or(Error::Missing)?;
    let mut job =
        json!({"id":id,"state":r.get::<String,_>("state"),"queue_tier":r.get::<String,_>("tier")});
    if let Some(e) = r.get::<Option<Value>, _>("error") {
        job["error"] = e;
    }
    if release {
        if r.get::<String, _>("actor") != g.actor
            || r.get::<String, _>("generation") != g.generation
        {
            return Err(Error::Forbidden);
        }
        job["progress"] = r.get("progress");
        if let Some(v) = r.get::<Option<Value>, _>("result") {
            job["result"] = v
        }
        if let Some(v) = r.get::<Option<String>, _>("resource") {
            job["resource_id"] = Value::String(v)
        }
    }
    Ok(job)
}

pub async fn list_rows(
    tx: &mut Tx<'_>,
    g: &Grant<'_>,
    dataset: &str,
    cursor: Option<&str>,
    limit: Option<i64>,
) -> Result<Value> {
    list_rows_at(tx, g, dataset, cursor, limit, None).await
}

pub async fn list_rows_at(
    tx: &mut Tx<'_>,
    g: &Grant<'_>,
    dataset: &str,
    cursor: Option<&str>,
    limit: Option<i64>,
    expected_version: Option<&str>,
) -> Result<Value> {
    g.require(Action::Rows(dataset))?;
    let limit = limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(Error::Invalid);
    }
    let (version, pos): (String, i64) = if let Some(token) = cursor {
        sqlx::query_as("SELECT version,pos FROM fj_pages WHERE tenant=$1 AND actor=$2 AND generation=$3 AND dataset=$4 AND token=$5 AND expires>clock_timestamp()")
 .bind(g.tenant).bind(g.actor).bind(g.generation).bind(dataset).bind(token).fetch_optional(&mut **tx).await?.ok_or(Error::Expired)?
    } else {
        (sqlx::query_scalar("SELECT version FROM fj_versions WHERE tenant=$1 AND dataset=$2 ORDER BY seq DESC LIMIT 1")
 .bind(g.tenant).bind(dataset).fetch_optional(&mut **tx).await?.ok_or(Error::Missing)?,0)
    };
    if expected_version.is_some_and(|v| v != version) {
        return Err(Error::Expired);
    }
    let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM fj_jobs WHERE tenant=$1 AND id=$2 AND actor=$3 AND generation=$4 AND state='succeeded')")
 .bind(g.tenant).bind(&version).bind(g.actor).bind(g.generation).fetch_one(&mut **tx).await?;
    if !allowed {
        return Err(Error::Forbidden);
    }
    let mut items: Vec<Value> = sqlx::query_scalar(
        "SELECT item FROM fj_rows WHERE tenant=$1 AND version=$2 AND pos>$3 ORDER BY pos LIMIT $4",
    )
    .bind(g.tenant)
    .bind(&version)
    .bind(pos)
    .bind(limit + 1)
    .fetch_all(&mut **tx)
    .await?;
    let mut page = json!({});
    if items.len() > limit as usize {
        items.pop();
        let token:String=sqlx::query_scalar("INSERT INTO fj_pages(tenant,actor,generation,dataset,version,pos) VALUES($1,$2,$3,$4,$5,$6) RETURNING token")
 .bind(g.tenant).bind(g.actor).bind(g.generation).bind(dataset).bind(version).bind(pos+limit).fetch_one(&mut **tx).await?;
        page["next_cursor"] = Value::String(token)
    }
    page["items"] = Value::Array(items);
    Ok(page)
}

#[test]
fn evidence_is_optional_but_typed() {
    assert!(valid_item(&json!({})));
    assert!(!valid_item(&json!({"evidence_id":null})));
    assert!(!valid_item(&json!(1)));
}
