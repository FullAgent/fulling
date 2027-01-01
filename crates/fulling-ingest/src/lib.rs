//! A domain is the security boundary for its documents. Managed tables
//! additionally require use of their administrator-bound connection.
use fulling_auth::{self as auth, Access, Action, Auth, Identity, Operation, Tx};
use fulling_jobs as jobs;
use object_store::ObjectStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;
mod project;
mod read;
mod worker;
pub use read::*;
pub use worker::*;

#[derive(Debug, thiserror::Error)]
#[error("ingestion failed")]
pub enum Error {
    Plan(fulling_plans::Error),
    Auth(#[from] auth::Error),
    Jobs(jobs::Error),
    Db(#[from] sqlx::Error),
    Invalid,
    Conflict,
    Missing,
    Storage,
}
type Result<T> = std::result::Result<T, Error>;
pub const LIMIT: usize = 8 * 1024 * 1024;
fn hash(b: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(b))
}
fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 255 && !s.chars().any(char::is_control)
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    name: String,
    connection_id: String,
    schema: String,
    table: String,
    #[serde(default)]
    sync_mode: Option<String>,
    #[serde(default)]
    domain_id: Option<String>,
}
pub enum Input {
    Pdf(String, Option<String>, Vec<u8>),
    Table(Table),
}
#[derive(Serialize, Deserialize, Clone)]
struct Source {
    worker: String,
    credential: Uuid,
    domain: String,
    name: String,
    kind: String,
    resource: String,
    connection: Option<String>,
    watermark: Option<i64>,
    digest: String,
}
impl Source {
    async fn check(
        &self,
        c: &Context<'_>,
        tx: &mut Tx<'_>,
        op: Operation,
        action: Action,
    ) -> Result<String> {
        let mut versions = vec![
            c.auth
                .check(
                    tx,
                    c.who,
                    c.request,
                    op,
                    &Access::full(&self.domain, action),
                    None,
                )
                .await?,
        ];
        // Creation is controlled by domain write. When a resource has its own
        // scope (including a revoked scope), writes also need its explicit grant.
        if action == Action::Read
            || sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM auth_scopes WHERE tenant_id=$1 AND resource_id=$2)",
            )
            .bind(c.who.tenant())
            .bind(&self.resource)
            .fetch_one(&mut **tx)
            .await?
        {
            versions.push(
                c.auth
                    .check(
                        tx,
                        c.who,
                        c.request,
                        op,
                        &Access::full(&self.resource, action),
                        None,
                    )
                    .await?,
            );
        }
        if let Some(conn) = &self.connection {
            versions.push(
                c.auth
                    .check(
                        tx,
                        c.who,
                        c.request,
                        op,
                        &Access::full(conn, Action::Read),
                        None,
                    )
                    .await?,
            );
        }
        Ok(hash(json!(versions).to_string()))
    }
}
pub struct Context<'a> {
    pub who: &'a Identity,
    pub auth: &'a Auth,
    pub request: Uuid,
}
impl Context<'_> {
    pub async fn submit(&self, tx: &mut Tx<'_>, key: &str, input: Input) -> Result<Value> {
        let tenant = self.who.tenant();
        let (name, domain, table, mut bytes, path) = match input {
            Input::Pdf(n, d, b) => {
                if b.len() > LIMIT
                    || !b.starts_with(b"%PDF-")
                    || !b.windows(5).any(|v| v == b"%%EOF")
                {
                    return Err(Error::Invalid);
                }
                (n, d, None, b, "/documents")
            }
            Input::Table(t) => {
                if t.sync_mode.as_deref().unwrap_or("managed_sync") != "managed_sync"
                    || ![&t.schema, &t.table, &t.connection_id]
                        .iter()
                        .all(|v| valid(v))
                {
                    return Err(Error::Invalid);
                }
                (
                    t.name.clone(),
                    t.domain_id.clone(),
                    Some(t),
                    vec![],
                    "/tables",
                )
            }
        };
        let domain = domain.unwrap_or_else(|| "default".into());
        if !valid(&domain) || !valid(&name) {
            return Err(Error::Invalid);
        }
        let resource = hash(
            json!([
                tenant,
                domain,
                name,
                path,
                table
                    .as_ref()
                    .map(|t| (&t.connection_id, &t.schema, &t.table))
            ])
            .to_string(),
        );
        let mut s = Source {
            worker: "ingest".into(),
            credential: self.who.credential(),
            domain,
            name,
            resource,
            kind: if table.is_some() { "table" } else { "document" }.into(),
            connection: table.as_ref().map(|t| t.connection_id.clone()),
            watermark: None,
            digest: hash(&bytes),
        };
        let generation = s.check(self, tx, Operation::Queue, Action::Write).await?;
        let body = json!([s.resource, s.digest]).to_string();
        if !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM fi_domains WHERE tenant=$1 AND domain=$2)",
        )
        .bind(tenant)
        .bind(&s.domain)
        .fetch_one(&mut **tx)
        .await?
        {
            return Err(auth::Error::Forbidden.into());
        }
        if let Some(t) = table {
            let (watermark,data):(i64,Value)=sqlx::query_as("SELECT watermark,records FROM fi_sources WHERE tenant=$1 AND domain=$2 AND connection_id=$3 AND namespace=$4 AND relation=$5").bind(tenant).bind(&s.domain).bind(t.connection_id).bind(t.schema).bind(t.table).fetch_optional(&mut **tx).await?.ok_or(Error::Missing)?;
            bytes = data.to_string().into_bytes();
            s.watermark = Some(watermark);
            s.digest = hash(&bytes);
        }
        let mut g = jobs::Grant {
            tenant,
            actor: self.who.principal(),
            generation: &generation,
            action: jobs::Action::Submit("POST", path),
        };
        let r = jobs::enqueue(tx, &g, key, body.as_bytes(), jobs::Tier::Batch, json!(s)).await?;
        if r.fresh {
            if s.kind == "document" {
                // The unique key arbitrates concurrent submissions, even without a grant.
                // Pre-migration jobs (including pending ones) reserve their names too.
                let eligible = !self.who.delegated()
                    && match self
                        .auth
                        .check(
                            tx,
                            self.who,
                            self.request,
                            Operation::Queue,
                            &Access::full(&s.domain, Action::Read),
                            None,
                        )
                        .await
                    {
                        Ok(_) => true,
                        Err(auth::Error::Forbidden) => false,
                        Err(e) => return Err(e.into()),
                    };
                let recorded=sqlx::query_scalar::<_,bool>("INSERT INTO auth_origin(tenant_id,resource_id,job,generation)
                    SELECT $1,$2,$3,(SELECT generation FROM auth_future WHERE tenant_id=$1
                    AND domain_id=$4 AND principal_id=$5 AND revoked_at IS NULL AND $6)
                    WHERE NOT EXISTS(SELECT FROM fj_jobs WHERE tenant=$1 AND id<>$3 AND input->>'resource'=$2)
                    AND NOT EXISTS(SELECT FROM fi_versions WHERE tenant=$1 AND resource=$2)
                    ON CONFLICT DO NOTHING RETURNING generation IS NOT NULL")
                    .bind(tenant).bind(&s.resource).bind(&r.id).bind(&s.domain).bind(self.who.principal())
                    .bind(eligible).fetch_optional(&mut **tx).await?;
                if recorded == Some(true) {
                    auth::audit(
                        tx,
                        Some(self.who),
                        self.request,
                        Operation::RecordOrigin,
                        Some((&s.resource, Action::Read)),
                        None,
                        None,
                    )
                    .await?;
                }
            }
            sqlx::query("INSERT INTO fi_inputs VALUES($1,$2,$3)")
                .bind(tenant)
                .bind(&r.id)
                .bind(bytes)
                .execute(&mut **tx)
                .await?;
        }
        g.action = jobs::Action::Release(&r.id);
        let result = jobs::get_job(tx, &g, &r.id).await?;
        if s.check(self, tx, Operation::Publish, Action::Write).await? != generation {
            return Err(auth::Error::Forbidden.into());
        }
        Ok(result)
    }
    pub async fn poll(
        &self,
        tx: &mut Tx<'_>,
        id: &str,
        input: Value,
        saved: &str,
        cancel: Option<&str>,
    ) -> Result<Value> {
        let s: Source = serde_json::from_value(input).map_err(|_| Error::Invalid)?;
        let g = jobs::Grant {
            tenant: self.who.tenant(),
            actor: self.who.principal(),
            generation: saved,
            action: if cancel.is_some() {
                jobs::Action::Cancel(id)
            } else {
                jobs::Action::Release(id)
            },
        };
        if s.check(self, tx, Operation::Query, Action::Write).await? != saved {
            return Err(auth::Error::Forbidden.into());
        }
        let v = if let Some(key) = cancel {
            jobs::cancel(tx, &g, id, key, b"").await?
        } else {
            jobs::get_job(tx, &g, id).await?
        };
        if s.check(self, tx, Operation::Publish, Action::Write).await? != saved {
            return Err(auth::Error::Forbidden.into());
        }
        Ok(v)
    }
}
impl From<jobs::Error> for Error {
    fn from(e: jobs::Error) -> Self {
        Self::Jobs(e)
    }
}
