//! Runtime composition. Only trusted producers may construct job input and lineage.
use super::{Access, Authorizer, Failure, profile_router};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use fulling_auth::{self as auth, Action, Auth, Command, Identity, Operation, Tx};
use fulling_ingest as fi;
use fulling_jobs as jobs;
use fulling_plans as plans;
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
    let mut ingest = sqlx::migrate!("../fulling-ingest/migrations");
    for m in [&mut jobs, &mut http, &mut ingest] {
        m.set_ignore_missing(true);
        m.run(pool).await.map_err(|_| auth::Error::Storage)?;
    }
    auth::migrate(pool).await?;
    fulling_search::migrate(pool).await?;
    fulling_plans::migrate(pool)
        .await
        .map_err(|_| auth::Error::Storage)
}
#[derive(Clone)]
pub struct Backend {
    pool: PgPool,
    auth: Auth,
    tenants: Vec<String>,
    mvp: bool,
}
// Keep the preview out of the HTTP body until the outer authentication
// middleware has checked the caller again. This includes idempotent replies.
#[derive(Clone)]
pub(super) struct PlanDelivery {
    backend: Backend,
    id: String,
    digest: String,
}

impl PlanDelivery {
    pub(super) async fn release(self, current: &Access, request: Uuid) -> Result<Response> {
        let who = current.identity.as_ref().ok_or(Failure::Invalid)?;
        let mut tx = jobs::begin(&self.backend.pool, who.tenant()).await?;
        let service = plans::Service {
            auth: &self.backend.auth,
            request,
        };
        let result = service.get_plan(&mut tx, who, &self.id).await;
        let response = authorized_preview(&self.digest, result)?;
        tx.commit().await?;
        Ok(response)
    }
}

fn authorized_preview(digest: &str, result: plans::Result<Value>) -> Result<Response> {
    let view = result?;
    if view["digest"].as_str() != Some(digest) {
        return Err(Failure::Stale);
    }
    Ok((StatusCode::CREATED, Json(view)).into_response())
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
        // Include administrative changes in the outer evidence delivery check.
        // Recording an upload never changes this set.
        if !who.delegated() {
            let grants = sqlx::query_scalar::<_, Uuid>(
                "SELECT generation FROM auth_future WHERE tenant_id=$1 AND principal_id=$2
                 AND revoked_at IS NULL ORDER BY generation",
            )
            .bind(who.tenant())
            .bind(who.principal())
            .fetch_all(&mut *tx)
            .await?;
            for grant in grants {
                revision.update(grant.as_bytes());
            }
        }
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
        if self.mvp {
            operations.clear();
        }
        if self.tenants.iter().any(|t| t == who.tenant()) {
            let domains: Vec<String> =
                sqlx::query_scalar("SELECT domain FROM fi_domains WHERE tenant=$1")
                    .bind(who.tenant())
                    .fetch_all(&mut *tx)
                    .await?;
            for d in domains {
                let mut can_read = false;
                for action in [Action::Read, Action::Write] {
                    match self
                        .auth
                        .check(
                            &mut tx,
                            &who,
                            id,
                            Operation::Query,
                            &auth::Access::full(&d, action),
                            None,
                        )
                        .await
                    {
                        Ok(v) => {
                            revision
                                .update(serde_json::to_vec(&v).map_err(|_| Failure::Unavailable)?);
                            if self.mvp {
                                if action == Action::Read {
                                    operations.extend(["search", "getEvidence"].map(String::from))
                                } else {
                                    operations
                                        .extend(["uploadDocument", "getJob"].map(String::from))
                                }
                                continue;
                            }
                            if action == Action::Read {
                                can_read = true;
                                operations.extend(
                                    [
                                        "listResources",
                                        "getResource",
                                        "listReviews",
                                        "search",
                                        "getEvidence",
                                        "createPlan",
                                        "getPlan",
                                        "runPlan",
                                    ]
                                    .map(String::from),
                                );
                            } else {
                                operations.extend(
                                    ["uploadDocument", "getJob", "cancelJob"].map(String::from),
                                );
                                if can_read {
                                    operations.insert("resolveReview".into());
                                }
                                let connections:Vec<String>=sqlx::query_scalar("SELECT DISTINCT connection_id FROM fi_sources WHERE tenant=$1 AND domain=$2").bind(who.tenant()).bind(&d).fetch_all(&mut *tx).await?;
                                for conn in connections {
                                    if self
                                        .auth
                                        .check(
                                            &mut tx,
                                            &who,
                                            id,
                                            Operation::Query,
                                            &auth::Access::full(&conn, Action::Read),
                                            None,
                                        )
                                        .await
                                        .is_ok()
                                    {
                                        operations.insert("registerTable".into());
                                        break;
                                    }
                                }
                            }
                        }
                        Err(auth::Error::Forbidden) => (),
                        Err(e) => return Err(e.into()),
                    }
                }
            }

            if !self.mvp {
                for (resource, action, ops) in [
                    ("dashboards", Action::Read, vec!["getDashboard"]),
                    (
                        "dashboards",
                        Action::Write,
                        vec!["createDashboard", "patchDashboard"],
                    ),
                    ("workflows", Action::Write, vec!["createWorkflow"]),
                    ("workflows", Action::Manage, vec!["removeWorkflow"]),
                ] {
                    if action == Action::Manage && who.delegated() {
                        continue;
                    }
                    if (resource == "workflows"
                        && action == Action::Write
                        && !operations.contains("createPlan"))
                        || (action != Action::Manage
                            && self
                                .auth
                                .check(
                                    &mut tx,
                                    &who,
                                    id,
                                    Operation::Query,
                                    &auth::Access::full(
                                        "datasets",
                                        if resource == "workflows" {
                                            Action::Write
                                        } else {
                                            Action::Read
                                        },
                                    ),
                                    None,
                                )
                                .await
                                .is_err())
                    {
                        continue;
                    }
                    if let Ok(v) = self
                        .auth
                        .check(
                            &mut tx,
                            &who,
                            id,
                            Operation::Query,
                            &auth::Access::full(resource, action),
                            None,
                        )
                        .await
                    {
                        revision.update(serde_json::to_vec(&v).map_err(|_| Failure::Unavailable)?);
                        operations.extend(ops.into_iter().map(String::from));
                    }
                }
            }
        }
        if operations.contains("getPlan") && purpose(&self.auth, &mut tx, &who, id).await?.is_some()
        {
            operations.insert("approvePlan".into());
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
        Ok(Self {
            pool,
            auth,
            tenants: vec![],
            mvp: false,
        })
    }
    pub fn mvp(mut self) -> Self {
        self.mvp = true;
        self
    }
    pub fn with_ingestion(mut self, w: fi::Worker) -> Self {
        self.tenants = w.tenants.clone();
        if self.mvp {
            w.start_documents(self.pool.clone(), self.auth.clone());
            return self;
        }
        let db = self.clone();
        tokio::spawn(async move {
            loop {
                for tenant in &db.tenants {
                    if db.tick(tenant).await.is_err() {
                        eprintln!("Workflow transaction failed")
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
        w.start(self.pool.clone(), self.auth.clone());
        self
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
        let mut routes = vec![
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
        if !self.tenants.is_empty() {
            for op in [
                "createDashboard",
                "getDashboard",
                "patchDashboard",
                "createWorkflow",
                "removeWorkflow",
                "search",
                "getEvidence",
                "createPlan",
                "getPlan",
                "approvePlan",
                "runPlan",
                "uploadDocument",
                "registerTable",
                "getResource",
                "listResources",
                "listReviews",
                "resolveReview",
            ] {
                let db = self.clone();
                let handler = move |Extension(a): Extension<Access>,
                                    Extension(request): Extension<Uuid>,
                                    path: std::result::Result<
                    Path<String>,
                    axum::extract::rejection::PathRejection,
                >,
                                    req: Request| async move {
                    db.ingest(
                        a.identity.ok_or(Failure::Invalid)?,
                        request,
                        op,
                        path.ok().map(|p| p.0).unwrap_or_default(),
                        req,
                    )
                    .await
                };
                routes.push((
                    op,
                    if op == "patchDashboard" {
                        axum::routing::patch(handler)
                    } else if op == "removeWorkflow" {
                        delete(handler)
                    } else if matches!(
                        op,
                        "createDashboard"
                            | "createWorkflow"
                            | "search"
                            | "createPlan"
                            | "approvePlan"
                            | "runPlan"
                            | "uploadDocument"
                            | "registerTable"
                            | "resolveReview"
                    ) {
                        post(handler).layer(axum::extract::DefaultBodyLimit::max(fi::LIMIT + 65536))
                    } else {
                        get(handler)
                    },
                ));
            }
        }
        if self.mvp && self.tenants.is_empty() {
            return Err("MVP requires object storage and ingestion tenants");
        }
        let mvp = self.mvp;
        profile_router(base, self, routes, mvp)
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
        if rows && c.id.starts_with("saved_") {
            let svc = plans::Service {
                auth: &self.auth,
                request: c.request,
            };
            return Ok(Json(
                svc.page(tx, w, &c.id, c.page.cursor.as_deref(), c.page.limit)
                    .await
                    .map_err(|e| {
                        if e == plans::Error::Expired {
                            Failure::Expired
                        } else {
                            e.into()
                        }
                    })?,
            )
            .into_response());
        }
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
        if self.mvp && (input["worker"] != "ingest" || input["kind"] != "document") {
            return Err(Failure::Missing);
        }
        if !rows && input["worker"] == "ingest" {
            let ctx = fi::Context {
                auth: &self.auth,
                who: w,
                request: c.request,
            };
            let v = ctx
                .poll(tx, &c.id, input, &saved, c.cancel.then_some(c.key.as_str()))
                .await?;
            return Ok((
                if c.cancel {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                },
                Json(v),
            )
                .into_response());
        }
        if input["worker"] == "plans" {
            let plan = input["plan_id"].as_str().ok_or(Failure::Forbidden)?;
            let svc = plans::Service {
                auth: &self.auth,
                request: c.request,
            };
            let v = if rows {
                if c.id != format!("ds_{version}") {
                    return Err(Failure::Forbidden);
                }
                svc.rows(
                    tx,
                    w,
                    plan,
                    &version,
                    c.page.cursor.as_deref(),
                    c.page.limit,
                )
                .await?
            } else {
                let job = svc.release_job(tx, w, plan, &version).await?;
                if c.cancel {
                    let grant = jobs::Grant {
                        tenant: w.tenant(),
                        actor: w.principal(),
                        generation: &saved,
                        action: jobs::Action::Cancel(&version),
                    };
                    jobs::cancel(tx, &grant, &version, &c.key, &c.body).await?
                } else {
                    job
                }
            };
            return Ok((
                if c.cancel {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::OK
                },
                Json(v),
            )
                .into_response());
        }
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

impl From<fi::Error> for Failure {
    fn from(e: fi::Error) -> Self {
        match e {
            fi::Error::Plan(e) => e.into(),
            fi::Error::Auth(e) => e.into(),
            fi::Error::Jobs(e) => e.into(),
            fi::Error::Conflict => Self::Conflict,
            fi::Error::Missing => Self::Missing,
            fi::Error::Invalid => Self::Argument,
            _ => Self::Unavailable,
        }
    }
}
impl Backend {
    async fn ingest(
        &self,
        who: Identity,
        request: Uuid,
        op: &str,
        id: String,
        req: Request,
    ) -> Result<Response> {
        let c = fi::Context {
            who: &who,
            request,
            auth: &self.auth,
        };
        let post = req.method() != axum::http::Method::GET;
        let key = if post && op != "search" {
            let mut keys = req.headers().get_all("idempotency-key").iter();
            let k = keys
                .next()
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.trim().is_empty() && s.len() <= 512)
                .ok_or(Failure::Argument)?
                .to_owned();
            if keys.next().is_some() {
                return Err(Failure::Argument);
            }
            k
        } else {
            String::new()
        };
        if (!matches!(op, "listResources" | "listReviews")) && req.uri().query().is_some() {
            return Err(Failure::Argument);
        }
        let p = Query::<fi::Page>::try_from_uri(req.uri())
            .map_err(|_| Failure::Argument)?
            .0;
        let mut input = None;
        let mut body = vec![];
        if op == "uploadDocument" {
            use axum::extract::{FromRequest, Multipart};
            let mut form = Multipart::from_request(req, &())
                .await
                .map_err(|_| Failure::Argument)?;
            let (mut name, mut domain, mut file) = (None, None, None);
            while let Some(field) = form.next_field().await.map_err(multipart_error)? {
                match field.name() {
                    Some("name") if name.is_none() => {
                        name = Some(field.text().await.map_err(|_| Failure::Argument)?)
                    }
                    Some("domain_id") if domain.is_none() => {
                        domain = Some(field.text().await.map_err(|_| Failure::Argument)?)
                    }
                    Some("file") if file.is_none() => {
                        file = Some(field.bytes().await.map_err(multipart_error)?.to_vec())
                    }
                    _ => return Err(Failure::Argument),
                }
            }
            if file.as_ref().is_some_and(|b| b.len() > fi::LIMIT) {
                return Err(Failure::TooLarge);
            }
            input = Some(fi::Input::Pdf(
                name.ok_or(Failure::Argument)?,
                domain,
                file.ok_or(Failure::Argument)?,
            ));
        } else if post && op != "removeWorkflow" {
            if req
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                != Some("application/json")
            {
                return Err(Failure::Argument);
            }
            body = axum::body::to_bytes(req.into_body(), 16384)
                .await
                .map_err(|_| Failure::Argument)?
                .to_vec();
            if op == "registerTable" {
                input = Some(fi::Input::Table(
                    serde_json::from_slice(&body).map_err(|_| Failure::Argument)?,
                ));
            }
        }
        if matches!(op, "search" | "getEvidence") {
            let service = fulling_search::Service {
                pool: &self.pool,
                auth: &self.auth,
                who: &who,
                request,
            };
            let map = |e| {
                if e == auth::Error::Forbidden {
                    Failure::Missing
                } else {
                    Failure::from(e)
                }
            };
            return if op == "search" {
                let mut hits = service.search(parse(&body)?).await.map_err(map)?;
                if self.mvp {
                    hits.items
                        .retain(|h| matches!(h.locator, fulling_search::Locator::Page { .. }));
                }
                Ok(Json(hits).into_response())
            } else {
                let hit = service.get_evidence(&id).await.map_err(map)?;
                if self.mvp && !matches!(hit.locator, fulling_search::Locator::Page { .. }) {
                    return Err(Failure::Missing);
                }
                Ok(Json(hit).into_response())
            };
        }
        let mut tx = jobs::begin(&self.pool, who.tenant()).await?;
        let status = if input.is_some() || op == "runPlan" {
            StatusCode::ACCEPTED
        } else if matches!(
            op,
            "createPlan" | "approvePlan" | "createDashboard" | "createWorkflow"
        ) {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        let svc = plans::Service {
            auth: &self.auth,
            request,
        };
        let result: std::result::Result<Value, fi::Error> = async {
            if let Some(i) = input {
                c.submit(&mut tx, &key, i).await
            } else {
                match op {
                    "createDashboard" | "getDashboard" | "patchDashboard" => svc
                        .board(&mut tx, &who, &id, &key, &body)
                        .await
                        .map_err(fi::Error::Plan),
                    "createWorkflow" | "removeWorkflow" => svc
                        .workflow(&mut tx, &who, &id, &key, &body)
                        .await
                        .map_err(fi::Error::Plan),
                    "createPlan" => {
                        #[derive(Deserialize)]
                        #[serde(deny_unknown_fields)]
                        struct RequestBody {
                            intent: String,
                            inference: Option<plans::Run>,
                            resource_ids: Vec<String>,
                        }
                        let req: RequestBody = parse(&body)?;
                        let resource_ids = match req.resource_ids.as_slice() {
                            [doc] => [doc.clone(), doc.clone()],
                            [a, b] if a != b => [a.clone(), b.clone()],
                            _ => return Err(fi::Error::Invalid),
                        };
                        let input = plans::PlanRequest {
                            intent: req.intent,
                            resource_ids,
                        };
                        c.prepare(&mut tx, &input.resource_ids).await?;
                        svc.plan_http(&self.pool, &mut tx, &who, &key, &input, req.inference)
                            .await
                            .map_err(fi::Error::Plan)
                    }
                    "getPlan" => svc
                        .get_plan(&mut tx, &who, &id)
                        .await
                        .map_err(fi::Error::Plan),
                    "approvePlan" => {
                        let purpose = purpose(&self.auth, &mut tx, &who, request)
                            .await?
                            .ok_or(auth::Error::Forbidden)?;
                        svc.approve_plan(&mut tx, &who, &key, &parse(&body)?, purpose)
                            .await
                            .map_err(fi::Error::Plan)
                    }
                    "runPlan" => {
                        let input: plans::Run = parse(&body)?;
                        let reg = svc
                            .run_plan(&mut tx, &who, &key, &input)
                            .await
                            .map_err(fi::Error::Plan)?;
                        svc.release_job(&mut tx, &who, &input.plan_id, &reg.id)
                            .await
                            .map_err(fi::Error::Plan)
                    }
                    "resolveReview" => c.resolve(&mut tx, &id, &key, &body).await,
                    "getResource" => c.snapshot(&mut tx, &id, None).await.map(|s| s.resource),
                    _ => c.list(&mut tx, p, op == "listReviews").await,
                }
            }
        }
        .await;
        match result {
            Ok(v) => {
                tx.commit().await?;
                if op == "removeWorkflow" {
                    return Ok(StatusCode::NO_CONTENT.into_response());
                }
                if op == "createPlan" {
                    let mut response = StatusCode::CREATED.into_response();
                    response.extensions_mut().insert(PlanDelivery {
                        backend: self.clone(),
                        id: v["id"].as_str().ok_or(Failure::Unavailable)?.into(),
                        digest: v["digest"].as_str().ok_or(Failure::Unavailable)?.into(),
                    });
                    return Ok(response);
                }
                Ok((status, Json(v)).into_response())
            }
            Err(e) => {
                tx.rollback().await?;
                let mut audit = jobs::begin(&self.pool, who.tenant()).await?;
                let reason = match &e {
                    fi::Error::Auth(a) => *a,
                    fi::Error::Plan(
                        plans::Error::TargetChanged
                        | plans::Error::Conflict
                        | plans::Error::Expired,
                    ) => auth::Error::Stale,
                    fi::Error::Plan(plans::Error::Denied) => auth::Error::Forbidden,
                    fi::Error::Db(_) | fi::Error::Storage => auth::Error::Storage,
                    _ => auth::Error::Invalid,
                };
                auth::audit(
                    &mut audit,
                    Some(&who),
                    request,
                    if post {
                        Operation::Queue
                    } else {
                        Operation::Query
                    },
                    None,
                    None,
                    Some(&reason),
                )
                .await?;
                audit.commit().await?;
                Err(e.into())
            }
        }
    }
}
fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> std::result::Result<T, fi::Error> {
    serde_json::from_slice(bytes).map_err(|_| fi::Error::Invalid)
}
impl From<plans::Error> for Failure {
    fn from(e: plans::Error) -> Self {
        match e {
            plans::Error::Revision => Self::Revision,
            plans::Error::Invalid => Self::Argument,
            plans::Error::Inference => Self::Inference,
            plans::Error::CallRecorded(s, r) => Self::Recorded(s, r),
            plans::Error::CallFailed(s, r) => Self::Attempt(s, r),
            plans::Error::Budget => Self::Budget,
            plans::Error::Unresolved => Self::Unresolved,
            plans::Error::IdempotencyConflict => Self::Conflict,
            plans::Error::TargetChanged => Self::Cas,
            plans::Error::Conflict => Self::Stale,
            plans::Error::Expired => Self::Stale,
            plans::Error::Denied => Self::Forbidden,
            _ => Self::Unavailable,
        }
    }
}
async fn purpose(
    auth: &Auth,
    tx: &mut Tx<'_>,
    who: &Identity,
    request: Uuid,
) -> auth::Result<Option<plans::Purpose>> {
    if who.delegated()
        || !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM fp_people WHERE tenant=$1 AND credential=$2)",
        )
        .bind(who.tenant())
        .bind(who.credential())
        .fetch_one(&mut **tx)
        .await?
    {
        return Ok(None);
    }
    let mut selected = None;
    for (r, p) in [
        ("plans.cost", plans::Purpose::Cost),
        ("plans.write", plans::Purpose::Write),
        ("plans.schedule", plans::Purpose::Write),
    ] {
        match auth
            .check(
                tx,
                who,
                request,
                Operation::Query,
                &auth::Access::full(r, Action::Manage),
                None,
            )
            .await
        {
            Ok(_) if selected.is_some_and(|other| other != p) => return Ok(None),
            Ok(_) => selected = Some(p),
            Err(auth::Error::Forbidden) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(selected)
}

fn multipart_error(e: axum::extract::multipart::MultipartError) -> Failure {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Failure::TooLarge
    } else {
        Failure::Argument
    }
}

impl Backend {
    async fn tick(&self, tenant: &str) -> Result<()> {
        use sqlx::Acquire;
        let mut tx = jobs::begin(&self.pool, tenant).await?;
        sqlx::query("SET LOCAL idle_in_transaction_session_timeout='30s'")
            .execute(&mut *tx)
            .await?;
        sqlx::query("SET LOCAL statement_timeout='15s'")
            .execute(&mut *tx)
            .await?;
        let svc = plans::Service {
            auth: &self.auth,
            request: Uuid::new_v4(),
        };
        if let Some(mut b) = svc.claim(&mut tx, tenant).await? {
            let mut sub = tx.begin().await?;
            let who = self.auth.resume_job(&mut sub, tenant, b.credential()).await;
            let result: Result<()> = async {
                let who = who.as_ref().map_err(|_| Failure::Forbidden)?;
                let ctx = fi::Context {
                    auth: &self.auth,
                    who,
                    request: svc.request,
                };
                ctx.prepare(&mut sub, b.resources()).await?;
                svc.refresh(&mut sub, who, &mut b).await?;
                Ok(())
            }
            .await;
            if let Err(e) = result {
                sub.rollback().await?;
                let pause = matches!(e, Failure::Forbidden | Failure::Invalid | Failure::Stale);
                b.fail(&mut tx, tenant, pause).await?;
                if let Ok(ref actor) = who {
                    auth::audit(
                        &mut tx,
                        Some(actor),
                        svc.request,
                        Operation::Publish,
                        Some((&b.id, Action::Write)),
                        None,
                        Some(&if pause {
                            auth::Error::Forbidden
                        } else {
                            auth::Error::Invalid
                        }),
                    )
                    .await?;
                } else {
                    // A revoked credential no longer resolves to an Identity. Keep the
                    // denial tenant-scoped using only the locked workflow's stored binding.
                    sqlx::query("INSERT INTO auth_audit(decision_id,request_id,tenant_id,credential,operation,resource_hash,action,outcome)
 VALUES(gen_random_uuid(),$1,$2,$3,'Publish',$4,'Write','Forbidden')")
 .bind(svc.request).bind(tenant).bind(b.credential()).bind(Sha256::digest(b.id.as_bytes()).to_vec()).execute(&mut *tx).await?;
                }
            } else {
                sub.commit().await?;
                auth::audit(
                    &mut tx,
                    who.as_ref().ok(),
                    svc.request,
                    Operation::Publish,
                    Some((&b.id, Action::Write)),
                    None,
                    None,
                )
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    #[test]
    fn only_current_authorized_preview_is_serialized() {
        let view = || Ok(serde_json::json!({"digest":"bound","steps":[]}));
        assert_eq!(
            authorized_preview("bound", view()).ok().unwrap().status(),
            201
        );
        assert!(matches!(
            authorized_preview("changed", view()),
            Err(Failure::Stale)
        ));
        assert!(matches!(
            authorized_preview("bound", Err(plans::Error::Denied)),
            Err(Failure::Forbidden)
        ));
        assert!(matches!(
            authorized_preview("bound", Err(plans::Error::Storage)),
            Err(Failure::Unavailable)
        ));
    }
}

#[cfg(test)]
mod preview_contract {
    use super::*;
    use crate::finalize;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn preview() -> Value {
        json!({"id":"private-plan","digest":"private-digest","amount":"812.34",
            "steps":[{"source":"private-source"}],"matched":17,"evidence_id":"private-evidence",
            "approval_id":"private-ticket","inference_call":{"reference":"private-reference"}})
    }

    async fn denied(response: Response, status: u16, code: &str, message: &str) {
        assert_eq!(response.status(), status);
        let headers = response.headers();
        let id = headers["x-request-id"].to_str().unwrap().to_owned();
        Uuid::parse_str(&id).unwrap();
        assert_eq!(headers["cache-control"], "private, no-store");
        for (name, value) in headers {
            assert!(!name.as_str().contains("private"));
            let value = value.to_str().unwrap();
            assert!(!value.contains("private-") && !value.contains("812.34"));
        }
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            json!({"request_id":id,"code":code,"message":message,"retryable":status==503})
        );
    }

    // Use the actual Router entirely in memory via ServiceExt's supertrait.
    async fn dispatch<S: axum::ServiceExt<Request<Body>>>(
        mut service: S,
        req: Request<Body>,
    ) -> S::Response {
        service.call(req).await.ok().unwrap()
    }

    struct Verification(Arc<AtomicUsize>, Option<Failure>);
    impl Authorizer for Verification {
        async fn verify(&self, _: &str, _: Uuid) -> Result<Access> {
            if self.0.fetch_add(1, Ordering::SeqCst) % 2 == 1
                && let Some(failure) = self.1
            {
                return Err(failure);
            }
            Ok(Access {
                tenant: "tenant".into(),
                subject: "executor".into(),
                identity: None,
                revision: [0; 32],
                operations: ["createPlan".to_string()].into_iter().collect(),
            })
        }
    }

    #[tokio::test]
    async fn mvp_does_not_register_disabled_handlers_even_when_granted() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let route = post(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { StatusCode::CREATED }
        });
        let app = profile_router(
            "https://fixture.invalid/api/v1/",
            Verification(Arc::new(AtomicUsize::new(0)), None),
            vec![("createPlan", route)],
            true,
        )
        .unwrap();
        for authenticated in [false, true] {
            let mut req = Request::post("/api/v1/plans");
            if authenticated {
                req = req.header("authorization", "Bearer fixture");
            }
            assert_eq!(
                dispatch(app.clone(), req.body(Body::empty()).unwrap())
                    .await
                    .status(),
                404
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn middleware_requires_identity_on_each_delivery_even_with_identical_key() {
        // Supply the handler's output boundary, not a simulated idempotency store.
        // The closed pool cannot connect. Identity must fail before pool acquisition.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new_without_pgpass());
        pool.close().await;
        let backend = Backend::new(pool, "issuer", "audience").unwrap();
        let marker = PlanDelivery {
            backend,
            id: "private-plan".into(),
            digest: "private-digest".into(),
        };
        for (failure, status, code, message) in [
            (None, 401, "UNAUTHENTICATED", "Supply a valid Bearer token."),
            (
                Some(Failure::Invalid),
                401,
                "UNAUTHENTICATED",
                "Supply a valid Bearer token.",
            ),
            (
                Some(Failure::Forbidden),
                403,
                "FORBIDDEN",
                "Check current access and rediscover.",
            ),
            (
                Some(Failure::Unavailable),
                503,
                "UNAVAILABLE",
                "Retry after a delay.",
            ),
        ] {
            let marker = marker.clone();
            let checks = Arc::new(AtomicUsize::new(0));
            let calls = Arc::new(AtomicUsize::new(0));
            let called = calls.clone();
            let route = post(move || {
                let marker = marker.clone();
                called.fetch_add(1, Ordering::SeqCst);
                async move {
                    let mut response = (StatusCode::CREATED, Json(preview())).into_response();
                    response.extensions_mut().insert(marker);
                    response
                }
            });
            let app = crate::router(
                "https://fixture.invalid/api/v1/",
                Verification(checks.clone(), failure),
                vec![("createPlan", route)],
            )
            .unwrap();
            for n in 1..=2 {
                let req = Request::post("/api/v1/plans")
                    .header("authorization", "Bearer fixture")
                    .header("idempotency-key", "same")
                    .body(Body::empty())
                    .unwrap();
                let response = dispatch(app.clone(), req).await;
                assert_eq!(checks.load(Ordering::SeqCst), 2 * n);
                assert_eq!(calls.load(Ordering::SeqCst), n);
                denied(response, status, code, message).await;
            }
        }
    }

    #[tokio::test]
    async fn read_results_control_the_complete_response() {
        let response = authorized_preview("private-digest", Ok(preview()))
            .ok()
            .unwrap();
        assert_eq!(response.status(), 201);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), preview());
        for (result, status, code, message) in [
            (
                Err(plans::Error::Denied),
                403,
                "FORBIDDEN",
                "Check current access and rediscover.",
            ),
            (
                Err(plans::Error::Storage),
                503,
                "UNAVAILABLE",
                "Retry after a delay.",
            ),
            (
                Ok(preview()),
                409,
                "PLAN_STALE",
                "Check the original job first. For new work, preview current sources and renew required approvals.",
            ),
        ] {
            let failure = authorized_preview("other-digest", result).err().unwrap();
            denied(
                finalize(Uuid::new_v4(), failure.into_response()),
                status,
                code,
                message,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn initial_and_recorded_failures_keep_the_same_reconciliation_reference() {
        use plans::CallState::*;
        let reference = Uuid::from_u128(42);
        for (state, name, code) in [
            (Unknown, "unknown", "INFERENCE_OUTCOME_UNKNOWN"),
            (Failed, "failed", "INFERENCE_FAILED"),
            (NotCommitted, "not_committed", "INFERENCE_NOT_COMMITTED"),
        ] {
            // NotCommitted is normally discovered on replay. Both adapter forms
            // are checked here without asserting that every combination is emitted.
            for (error, status) in [
                (plans::Error::CallFailed(state, reference), 503),
                (plans::Error::CallRecorded(state, reference), 409),
            ] {
                let request = Uuid::new_v4();
                let r = finalize(request, Failure::from(error).into_response());
                assert_eq!(r.status(), status);
                assert!(!r.headers().contains_key("retry-after"));
                let bytes = to_bytes(r.into_body(), 4096).await.unwrap();
                let body: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(body["request_id"], request.to_string());
                assert_eq!(body["code"], code);
                assert_eq!(body["retryable"], false);
                assert_eq!(body["details"]["state"], name);
                assert_eq!(body["details"]["reference"], reference.to_string());
                assert_eq!(body["details"]["retryable"], false);
                assert_eq!(body["details"]["message"], body["message"]);
                for phrase in ["Do not retry", "Reconcile", "another charge"] {
                    assert!(body["message"].as_str().unwrap().contains(phrase));
                }
            }
        }
    }
}
