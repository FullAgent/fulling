//! Runtime composition. Only trusted producers may construct job input and lineage.
use super::{Access, Authorizer, Failure, router};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use fulling_auth::{self as auth, Action, Auth, Command, Identity, Operation, Tx};
use fulling_jobs as jobs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Failure>;
impl From<auth::Error> for Failure {
    fn from(e: auth::Error) -> Self {
        match e {
            auth::Error::Forbidden => Self::Forbidden,
            auth::Error::Unauthenticated => Self::Invalid,
            auth::Error::Invalid => Self::Argument,
            auth::Error::Stale => Self::Expired,
            auth::Error::Storage => Self::Unavailable,
        }
    }
}
impl From<sqlx::Error> for Failure {
    fn from(_: sqlx::Error) -> Self {
        Self::Unavailable
    }
}
impl From<jobs::Error> for Failure {
    fn from(e: jobs::Error) -> Self {
        match e {
            jobs::Error::Invalid => Self::Argument,
            jobs::Error::Forbidden => Self::Forbidden,
            jobs::Error::Conflict => Self::Conflict,
            jobs::Error::Missing => Self::Missing,
            jobs::Error::Expired => Self::Expired,
            _ => Self::Unavailable,
        }
    }
}

pub async fn migrate(pool: &PgPool) -> auth::Result<()> {
    let mut jobs = sqlx::migrate!("../fulling-jobs/migrations");
    let mut http = sqlx::migrate!();
    for m in [&mut jobs, &mut http] {
        m.set_ignore_missing(true);
        m.run(pool).await.map_err(|_| auth::Error::Storage)?;
    }
    auth::migrate(pool).await
}
#[derive(Clone)]
pub struct Backend {
    pool: PgPool,
    auth: Auth,
}
impl Authorizer for Backend {
    async fn verify(&self, token: &str, id: Uuid) -> Result<Access> {
        let who = self
            .auth
            .authenticate(&format!("Bearer {token}"), id)
            .await?;
        let mut tx = jobs::begin(&self.pool, who.tenant()).await?;
        let scopes:Vec<(String,bool)>=sqlx::query_as("SELECT resource_id,bool_or(delegable) FROM auth_policies WHERE tenant_id=$1 AND principal_id=$2 AND (expires_at IS NULL OR expires_at>clock_timestamp()) GROUP BY resource_id ORDER BY resource_id").bind(who.tenant()).bind(who.principal()).fetch_all(&mut *tx).await?;
        let mut revision = Sha256::new();
        let mut operations = std::collections::BTreeSet::new();
        for (resource, delegable) in scopes {
            for action in [Action::Read, Action::Manage] {
                if action == Action::Manage && who.delegated() {
                    continue;
                }
                match self
                    .auth
                    .check(
                        &mut tx,
                        &who,
                        id,
                        Operation::Query,
                        &auth::Access::full(&resource, action),
                        None,
                    )
                    .await
                {
                    Ok(v) if action == Action::Read => {
                        revision.update(serde_json::to_vec(&v).map_err(|_| Failure::Unavailable)?);
                        operations.extend(["getJob", "listRows", "cancelJob"].map(String::from))
                    }
                    Ok(v) => {
                        revision.update(serde_json::to_vec(&v).map_err(|_| Failure::Unavailable)?);
                        operations.insert("getPolicy".into());
                        if delegable {
                            operations.extend(["createPolicy", "deletePolicy"].map(String::from));
                        }
                    }
                    Err(auth::Error::Forbidden) => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        tx.commit().await?;
        Ok(Access {
            tenant: who.tenant().into(),
            subject: who.principal().into(),
            identity: Some(who),
            revision: revision.finalize().into(),
            operations,
        })
    }
}

/// Immutable worker metadata. Include all source versions, evidence and dependencies.
#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub credential: Uuid,
    pub dataset: String,
    pub sources: std::collections::BTreeMap<String, String>,
    pub evidence: std::collections::BTreeSet<String>,
    pub query_digest: String,
}
impl Manifest {
    pub async fn generation(
        &self,
        auth: &Auth,
        tx: &mut Tx<'_>,
        who: &Identity,
        request: Uuid,
        op: Operation,
    ) -> auth::Result<String> {
        if self.sources.is_empty()
            || self.query_digest.is_empty()
            || self.sources.values().any(String::is_empty)
        {
            return Err(auth::Error::Forbidden);
        }
        let mut versions = Vec::new();
        for resource in std::iter::once(&self.dataset)
            .chain(self.sources.keys())
            .chain(self.evidence.iter())
        {
            versions.push(
                auth.check(
                    tx,
                    who,
                    request,
                    op,
                    &auth::Access::full(resource, Action::Read),
                    None,
                )
                .await?,
            );
        }
        let bytes = serde_json::to_vec(&(self, versions)).map_err(|_| auth::Error::Invalid)?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    limit: Option<i64>,
    cursor: Option<String>,
}

struct Call {
    who: Identity,
    request: Uuid,
    op: Operation,
    id: String,
    page: Page,
    key: String,
    body: Vec<u8>,
    cancel: bool,
}

impl Backend {
    pub fn new(
        pool: PgPool,
        issuer: &str,
        audience: &str,
    ) -> std::result::Result<Self, &'static str> {
        let auth = Auth::new(pool.clone(), issuer, audience)
            .map_err(|_| "Invalid authentication settings")?;
        Ok(Self { pool, auth })
    }
    pub fn app(self, base: &str) -> std::result::Result<Router, &'static str> {
        let handler = |op, cancel| {
            let db = self.clone();
            move |Extension(a): Extension<Access>,
                  Extension(request): Extension<Uuid>,
                  path: std::result::Result<
                Path<String>,
                axum::extract::rejection::PathRejection,
            >,
                  req: Request| async move {
                let who = a.identity.ok_or(Failure::Invalid)?;
                let id = if matches!(op, Operation::CreatePolicy) {
                    String::new()
                } else {
                    path.map_err(|_| Failure::Argument)?.0
                };
                if id.contains(['/', '\\']) || matches!(id.as_str(), "." | "..") {
                    return Err(Failure::Argument);
                }
                let page = Query::<Page>::try_from_uri(req.uri())
                    .map_err(|_| Failure::Argument)?
                    .0;
                if !matches!(op, Operation::Page) && (page.limit.is_some() || page.cursor.is_some())
                {
                    return Err(Failure::Argument);
                }
                let mut keys = req.headers().get_all("idempotency-key").iter();
                let key =
                    if cancel || matches!(op, Operation::CreatePolicy | Operation::DeletePolicy) {
                        let key = keys
                            .next()
                            .and_then(|k| k.to_str().ok())
                            .filter(|s| !s.trim().is_empty() && s.len() <= 512)
                            .ok_or(Failure::Argument)?;
                        if keys.next().is_some() {
                            return Err(Failure::Argument);
                        }
                        key.to_owned()
                    } else {
                        String::new()
                    };
                if matches!(op, Operation::CreatePolicy)
                    && req
                        .headers()
                        .get("content-type")
                        .and_then(|h| h.to_str().ok())
                        .and_then(|s| s.split(';').next())
                        != Some("application/json")
                {
                    return Err(Failure::Argument);
                }
                let body = axum::body::to_bytes(req.into_body(), 65536)
                    .await
                    .map_err(|_| Failure::Argument)?
                    .to_vec();
                if !matches!(op, Operation::CreatePolicy) && !body.is_empty() {
                    return Err(Failure::Argument);
                }
                db.run(Call {
                    who,
                    request,
                    op,
                    id,
                    page,
                    key,
                    body,
                    cancel,
                })
                .await
            }
        };
        let routes = vec![
            ("getJob", get(handler(Operation::Query, false))),
            ("cancelJob", post(handler(Operation::Query, true))),
            ("listRows", get(handler(Operation::Page, false))),
            (
                "createPolicy",
                post(handler(Operation::CreatePolicy, false)),
            ),
            ("getPolicy", get(handler(Operation::GetPolicy, false))),
            (
                "deletePolicy",
                delete(handler(Operation::DeletePolicy, false)),
            ),
        ];
        router(base, self, routes)
    }
    async fn run(&self, c: Call) -> Result<Response> {
        let mut tx = jobs::begin(&self.pool, c.who.tenant()).await?;
        let result = match c.op {
            Operation::Query | Operation::Page => self.job(&mut tx, &c).await,
            _ => self.policy(&mut tx, &c).await,
        };
        match result {
            Ok(r) => {
                tx.commit().await?;
                Ok(r)
            }
            Err(e) => {
                tx.rollback().await?;
                let mut audit = jobs::begin(&self.pool, c.who.tenant()).await?;
                let reason = match e {
                    Failure::Expired => auth::Error::Stale,
                    Failure::Unavailable => auth::Error::Storage,
                    Failure::Invalid => auth::Error::Unauthenticated,
                    Failure::Argument | Failure::Conflict => auth::Error::Invalid,
                    _ => auth::Error::Forbidden,
                };
                auth::audit(
                    &mut audit,
                    Some(&c.who),
                    c.request,
                    c.op,
                    None,
                    None,
                    Some(&reason),
                )
                .await?;
                audit.commit().await?;
                Err(e)
            }
        }
    }

    async fn policy(&self, tx: &mut Tx<'_>, c: &Call) -> Result<Response> {
        let w = &c.who;
        if matches!(c.op, Operation::GetPolicy) {
            return Ok(Json(
                self.auth
                    .policy(tx, w, c.request, Command::Get(&c.id))
                    .await?,
            )
            .into_response());
        }
        // Serialize idempotency lookup with policy mutation on this tenant.
        sqlx::query("SELECT tenant_id FROM auth_tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(w.tenant())
            .fetch_one(&mut **tx)
            .await?;
        let route = format!("{:?}/{}", c.op, c.id);
        let key = Sha256::digest(&c.key).to_vec();
        let digest = Sha256::digest(&c.body).to_vec();
        let old:Option<(Vec<u8>,sqlx::types::Json<auth::Grant>)>=sqlx::query_as("SELECT body_hash,response FROM api_policy_keys WHERE tenant=$1 AND actor=$2 AND route=$3 AND key_hash=$4").bind(w.tenant()).bind(w.principal()).bind(&route).bind(&key).fetch_optional(&mut **tx).await?;
        let create = matches!(c.op, Operation::CreatePolicy);
        let grant = if let Some((hash, grant)) = old {
            let command = if create {
                Command::ReplayCreate(&grant.id)
            } else {
                Command::ReplayDelete(&grant)
            };
            let current = self.auth.policy(tx, w, c.request, command).await?;
            if hash != digest {
                return Err(Failure::Conflict);
            }
            current
        } else {
            let p;
            let command = if create {
                p = serde_json::from_slice(&c.body).map_err(|_| Failure::Argument)?;
                Command::Create(&p)
            } else {
                Command::Delete(&c.id)
            };
            let grant = self.auth.policy(tx, w, c.request, command).await?;
            sqlx::query("INSERT INTO api_policy_keys VALUES($1,$2,$3,$4,$5,$6)")
                .bind(w.tenant())
                .bind(w.principal())
                .bind(route)
                .bind(key)
                .bind(digest)
                .bind(sqlx::types::Json(&grant))
                .execute(&mut **tx)
                .await?;
            grant
        };
        Ok(if create {
            (StatusCode::CREATED, Json(grant)).into_response()
        } else {
            StatusCode::NO_CONTENT.into_response()
        })
    }

    async fn job(&self, tx: &mut Tx<'_>, c: &Call) -> Result<Response> {
        let w = &c.who;
        let rows = matches!(c.op, Operation::Page);
        let version = if !rows {
            c.id.clone()
        } else if let Some(cursor) = &c.page.cursor {
            sqlx::query_scalar("SELECT version FROM fj_pages WHERE tenant=$1 AND actor=$2 AND dataset=$3 AND token=$4 AND expires>clock_timestamp()").bind(w.tenant()).bind(w.principal()).bind(&c.id).bind(cursor).fetch_optional(&mut **tx).await?.ok_or(Failure::Expired)?
        } else {
            sqlx::query_scalar("SELECT version FROM fj_versions WHERE tenant=$1 AND dataset=$2 ORDER BY seq DESC LIMIT 1").bind(w.tenant()).bind(&c.id).fetch_optional(&mut **tx).await?.ok_or(Failure::Missing)?
        };
        let (input, saved): (Value, String) = sqlx::query_as(
            "SELECT input,generation FROM fj_jobs WHERE tenant=$1 AND id=$2 AND actor=$3",
        )
        .bind(w.tenant())
        .bind(&version)
        .bind(w.principal())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Failure::Missing)?;
        let manifest: Manifest = serde_json::from_value(input).map_err(|_| Failure::Forbidden)?;
        if rows && manifest.dataset != c.id {
            return Err(Failure::Forbidden);
        }
        let generation = manifest
            .generation(&self.auth, tx, w, c.request, c.op)
            .await?;
        if generation != saved {
            return Err(if c.page.cursor.is_some() {
                Failure::Expired
            } else {
                Failure::Forbidden
            });
        }
        let grant = jobs::Grant {
            tenant: w.tenant(),
            actor: w.principal(),
            generation: &generation,
            action: if rows {
                jobs::Action::Rows(&c.id)
            } else if c.cancel {
                jobs::Action::Cancel(&c.id)
            } else {
                jobs::Action::Release(&c.id)
            },
        };
        let result = if rows {
            jobs::list_rows_at(
                tx,
                &grant,
                &c.id,
                c.page.cursor.as_deref(),
                c.page.limit,
                Some(&version),
            )
            .await?
        } else if c.cancel {
            jobs::cancel(tx, &grant, &c.id, &c.key, &c.body).await?
        } else {
            jobs::get_job(tx, &grant, &c.id).await?
        };
        if result.get("resource_id").is_some()
            || result["result"]["dataset_id"]
                .as_str()
                .is_some_and(|d| d != manifest.dataset)
        {
            return Err(Failure::Forbidden);
        }
        let unknown:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM fj_rows WHERE tenant=$1 AND version=$2 AND item ? 'evidence_id' AND NOT ((item->>'evidence_id')=ANY($3)))").bind(w.tenant()).bind(&version).bind(manifest.evidence.iter().collect::<Vec<_>>()).fetch_one(&mut **tx).await?;
        if unknown
            || manifest
                .generation(&self.auth, tx, w, c.request, c.op)
                .await?
                != generation
        {
            return Err(Failure::Forbidden);
        }
        Ok((
            if c.cancel {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            },
            Json(result),
        )
            .into_response())
    }
}
