pub mod backend;
pub mod health;
use axum::{
    Json, Router,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodRouter, get},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
use url::Url;
use uuid::Uuid;

const CONTRACT: &str = include_str!("../../../docs/openapi.json");
const CORE: [&str; 3] = ["getEntry", "getCapabilities", "getOpenAPI"];

#[derive(Clone, PartialEq, Eq)]
pub struct Access {
    pub revision: [u8; 32],
    pub identity: Option<fulling_auth::Identity>,
    pub tenant: String,
    pub subject: String,
    /// Candidate operation IDs after delegation and caller-type restrictions.
    pub operations: BTreeSet<String>,
}
#[derive(Clone, Copy)]
pub enum Failure {
    Invalid,
    Forbidden,
    Unavailable,
    Inference,
    Recorded(fulling_plans::CallState, Uuid),
    Attempt(fulling_plans::CallState, Uuid),
    Missing,
    Method,
    Argument,
    Revision,
    Conflict,
    Expired,
    TooLarge,
    Unresolved,
    Stale,
    Cas,
    Budget,
}
pub trait Authorizer: Send + Sync + 'static {
    fn verify(
        &self,
        bearer: &str,
        request_id: Uuid,
    ) -> impl Future<Output = Result<Access, Failure>> + Send;
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut r = StatusCode::INTERNAL_SERVER_ERROR.into_response();
        r.extensions_mut().insert(self);
        r
    }
}
async fn diagnostics(mut req: Request, next: Next) -> Response {
    let id = Uuid::new_v4();
    req.extensions_mut().insert(id);
    finalize(id, next.run(req).await)
}
fn finalize(id: Uuid, mut r: Response) -> Response {
    if let Some(f) = r.extensions().get::<Failure>() {
        let (status, code, message) = match f {
            Failure::TooLarge => (413, "FILE_TOO_LARGE", "Check the upload limit."),
            Failure::Unresolved => (
                422,
                "UNRESOLVED_PLAN",
                "Review outstanding fields and resubmit a supported plan.",
            ),
            Failure::Cas => (
                409,
                "CAS_CONFLICT",
                "Read the latest target, preview a new plan and obtain fresh approval.",
            ),
            Failure::Stale => (
                409,
                "PLAN_STALE",
                "Check the original job first. For new work, preview current sources and renew required approvals.",
            ),
            Failure::Budget => (403, "BUDGET_EXCEEDED", "Check the workspace budget."),
            Failure::Invalid => (401, "UNAUTHENTICATED", "Supply a valid Bearer token."),
            Failure::Forbidden => (403, "FORBIDDEN", "Check current access and rediscover."),
            Failure::Recorded(state, _) | Failure::Attempt(state, _) => {
                use fulling_plans::CallState::*;
                let code = match state {
                    Unknown => "INFERENCE_OUTCOME_UNKNOWN",
                    Failed => "INFERENCE_FAILED",
                    NotCommitted => "INFERENCE_NOT_COMMITTED",
                    InProgress => "INFERENCE_IN_PROGRESS",
                    Succeeded => "INFERENCE_COMPLETED",
                };
                (
                    if matches!(f, Failure::Attempt(..)) {
                        503
                    } else {
                        409
                    },
                    code,
                    state.message(),
                )
            }
            Failure::Inference => (
                503,
                "INFERENCE_UNAVAILABLE",
                "Check inference configuration and call audit before retrying.",
            ),
            Failure::Unavailable => (503, "UNAVAILABLE", "Retry after a delay."),
            Failure::Missing => (404, "NOT_FOUND", "Check the discovered path."),
            Failure::Method => (405, "INVALID_ARGUMENT", "Check the discovered method."),
            Failure::Argument => (400, "INVALID_ARGUMENT", "Check request parameters."),
            Failure::Revision => (409, "REVISION_CONFLICT", "Read current revision."),
            Failure::Conflict => (
                409,
                "IDEMPOTENCY_CONFLICT",
                "Check the original operation. Replay only its original key and body.",
            ),
            Failure::Expired => (410, "CURSOR_EXPIRED", "Discard pages and rediscover."),
        };
        eprintln!("request_id={id} status={status} code={code}");
        let retryable = status == 503 && !matches!(f, Failure::Attempt(..));
        let mut error = json!({"code":code,"message":message,"request_id":id.to_string(),"retryable":retryable});
        if let Failure::Recorded(state, reference) | Failure::Attempt(state, reference) = f {
            error["details"] = state.details(*reference);
        }
        r = (StatusCode::from_u16(status).unwrap(), Json(error)).into_response();
        if status == 401 {
            r.headers_mut()
                .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        }
        if retryable {
            r.headers_mut()
                .insert(header::RETRY_AFTER, "1".parse().unwrap());
        }
    }
    r.headers_mut()
        .insert("x-request-id", id.to_string().parse().unwrap());
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    r
}

pub fn public_url(raw: &str) -> Result<Url, &'static str> {
    let err = "Invalid FULLING_PUBLIC_BASE_URL";
    let url = Url::parse(raw).map_err(|_| err)?;
    if url.as_str() != raw
        || raw.contains('@')
        || url.query().is_some()
        || url.fragment().is_some()
        || url.scheme() != "https"
        || !url.path().ends_with('/')
        || url.path().contains("//")
        || !url
            .path()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-~.".contains(&b))
    {
        return Err(err);
    }
    Ok(url)
}

fn spec_for(mut doc: Value, access: &Access) -> Value {
    let mut ids = BTreeSet::new();
    doc["paths"].as_object_mut().unwrap().retain(|_, methods| {
        let methods = methods.as_object_mut().unwrap();
        methods.retain(|_, op| {
            let id = op["operationId"].as_str().unwrap();
            if CORE.contains(&id) || access.operations.contains(id) {
                ids.insert(id.to_owned());
                true
            } else {
                false
            }
        });
        !methods.is_empty()
    });
    if ids.contains("createWorkflow") {
        doc["paths"]["/plans"]["post"]["description"] = json!(
            "intent: schedule <minute> <hour> * * <weekday> <IANA timezone>. Use * or a single number (Sunday 0). One document for expiry or document and table for next-quarter renewals. Approve the schedule separately, then createWorkflow. Read steps[-1].dataset_id after first successful minute for listRows and createDashboard."
        );
    }
    if ids.contains("patchDashboard") {
        doc["components"]["schemas"]["DashboardPatch"]["description"] =
            json!("ops: {op: rename, name: string} or {op: set_widgets, widgets: Widget[]}");
    }
    let nav = &mut doc["x-navigation"];
    // Bindings refer to earlier steps. Only a contiguous prefix is safe.
    let steps = nav["steps"].as_array_mut().unwrap();
    steps.truncate(
        steps
            .iter()
            .take_while(|s| ids.contains(s[1].as_str().unwrap()))
            .count(),
    );
    nav["guards"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| ids.contains(k));
    if !ids.contains("createWorkflow")
        && let Some(s) = nav["guards"]["getPlan"].as_str()
    {
        nav["guards"]["getPlan"] = s
            .replace(
                "Use createWorkflow for schedule.",
                "Stop if scheduling is unavailable.",
            )
            .into();
    }
    let example = &mut doc["paths"]["/capabilities"]["get"]["responses"]["200"]["content"]["application/json"]
        ["example"];
    example["operations"] = json!(ids);
    example["max_upload_bytes"] = upload_limit(&ids).into();
    let mut refs = BTreeSet::new();
    fn collect(v: &Value, refs: &mut BTreeSet<String>) {
        match v {
            Value::Object(m) => {
                if let Some(s) = v["$ref"].as_str() {
                    refs.insert(s.rsplit('/').next().unwrap().to_owned());
                }
                for x in m.values() {
                    collect(x, refs)
                }
            }
            Value::Array(a) => {
                for x in a {
                    collect(x, refs)
                }
            }
            _ => {}
        }
    }
    collect(&doc["paths"], &mut refs);
    loop {
        let before = refs.clone();
        for name in &before {
            collect(&doc["components"]["schemas"][name], &mut refs)
        }
        if before == refs {
            break;
        }
    }
    doc["components"]["schemas"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| refs.contains(k));
    doc
}

/// Register one method router per implemented operation, derived from the contract.
/// Business handlers must enforce resource policy before work and again at release.
pub fn router(
    base: &str,
    auth: impl Authorizer,
    handlers: Vec<(&str, MethodRouter)>,
) -> Result<Router, &'static str> {
    profile_router(base, auth, handlers, false)
}

const MVP_OPS: [&str; 4] = ["uploadDocument", "getJob", "search", "getEvidence"];

fn profile_router(
    base: &str,
    auth: impl Authorizer,
    mut handlers: Vec<(&str, MethodRouter)>,
    mvp: bool,
) -> Result<Router, &'static str> {
    let url = public_url(base)?;
    let prefix = url.path().trim_end_matches('/');
    let mut doc: Value = serde_json::from_str(CONTRACT).unwrap();
    if mvp {
        handlers.retain(|(id, _)| MVP_OPS.contains(id));
        doc["components"]["schemas"]["Capabilities"]["properties"]["operations"]["description"] = json!(
            "Candidate operation IDs only. Individual resources require current authorization."
        );
        doc["paths"]["/jobs/{id}"]["get"]["responses"]["200"]["content"]["application/json"]["examples"].as_object_mut().unwrap().remove("analysis");
        doc["x-navigation"]["steps"] = json!([
            ["upload","uploadDocument",{}],
            ["ingest","getJob",{"id":"upload#/id"}],
            ["hits","search",{"resource_ids[]":"ingest#/resource_id"}],
            ["evidence","getEvidence",{"id":"hits#/items/0/evidence_id"}]
        ]);
        doc["x-navigation"]["recovery"] = json!({"401":"Renew same identity and rediscover","403,404":"Stop and discard inaccessible data","409":"Check original upload key and body before replay","503":"Respect retryable and Retry-After"});
        doc["x-navigation"]["guards"]["getJob"] = json!(
            "Wait until succeeded. Stop on failure. Use resource_id only with read access. Pending review means incomplete extraction. Search page text only."
        );
        doc["paths"]["/documents"]["post"]["summary"] = json!("Upload a text PDF for page search");
        doc["components"]["schemas"]["Job"]["properties"]["result"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("dataset_id");
    }
    doc["servers"] = json!([{"url":base.trim_end_matches('/')}]);
    let entry =
        doc["paths"]["/"]["get"]["responses"]["200"]["content"]["application/json"]["example"]
            .clone();
    let mut app = Router::new();
    let mut enabled = BTreeSet::new();
    for (id, handler) in handlers {
        if CORE.contains(&id) || !enabled.insert(id.to_owned()) {
            return Err("Invalid or disabled operation");
        }
        let path = doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, m)| {
                m.as_object()
                    .unwrap()
                    .values()
                    .any(|v| v["operationId"] == id)
            })
            .ok_or("Unknown operation")?
            .0;
        let op = id.to_owned();
        app = app.route(
            &format!("{prefix}{path}"),
            handler.route_layer(middleware::from_fn(move |req: Request, next: Next| {
                let allowed = req
                    .extensions()
                    .get::<Access>()
                    .is_some_and(|a| a.operations.contains(&op));
                async move {
                    if allowed {
                        next.run(req).await
                    } else {
                        Failure::Forbidden.into_response()
                    }
                }
            })),
        );
    }
    let auth = Arc::new(auth);
    let root = url.path().to_owned();
    let anonymous = root.clone();
    let version = doc["info"]["version"].clone();
    let capabilities = move |axum::Extension(a): axum::Extension<Access>| async move {
        Json(json!({"workspace_id":a.tenant,"operations":a.operations,
                   "max_upload_bytes":upload_limit(&a.operations),"version":version}))
    };
    let specification =
        move |axum::Extension(a): axum::Extension<Access>| async move { Json(spec_for(doc, &a)) };
    let app = app
        .route(&root, get(move || async move { Json(entry) }))
        .route(&format!("{prefix}/openapi.json"), get(specification))
        .route(&format!("{prefix}/capabilities"), get(capabilities))
        .fallback(|| async { Failure::Missing })
        .method_not_allowed_fallback(|| async { Failure::Method });
    let layer = middleware::from_fn(move |mut req: Request, next: Next| {
        let auth = auth.clone();
        let public = req.uri().path() == anonymous && req.method() == "GET";
        let enabled = enabled.clone();
        async move {
            if mvp
                && req
                    .extensions()
                    .get::<axum::extract::MatchedPath>()
                    .is_none()
            {
                return Err(Failure::Missing);
            }
            let mut headers = req.headers().get_all(header::AUTHORIZATION).iter();
            let Some(value) = headers.next() else {
                return if public {
                    Ok(next.run(req).await)
                } else {
                    Err(Failure::Invalid)
                };
            };
            let (scheme, token) = value
                .to_str()
                .ok()
                .and_then(|s| s.split_once(' '))
                .ok_or(Failure::Invalid)?;
            if headers.next().is_some()
                || !scheme.eq_ignore_ascii_case("Bearer")
                || token.is_empty()
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
            {
                return Err(Failure::Invalid);
            }
            let token = token.to_owned();
            req.headers_mut().remove(header::AUTHORIZATION);
            let id = *req.extensions().get::<Uuid>().unwrap();
            let first = auth.verify(&token, id).await?;
            if first.tenant.is_empty() || first.subject.is_empty() {
                return Err(Failure::Invalid);
            }
            let mut access = first.clone();
            access.operations.retain(|k| enabled.contains(k));
            access.operations.extend(CORE.map(String::from));
            req.extensions_mut().insert(access);
            let read = req.method().is_safe();
            let mut response = next.run(req).await;
            let current = auth.verify(&token, id).await?;
            if first.identity != current.identity || (read && first != current) {
                return Err(Failure::Forbidden);
            }
            if let Some(plan) = response.extensions_mut().remove::<backend::PlanDelivery>() {
                return plan.release(&current, id).await;
            }
            Ok(response)
        }
    });
    Ok(app.layer(layer).layer(middleware::from_fn(diagnostics)))
}

pub async fn check_runtime(pool: &sqlx::PgPool) -> Result<(), &'static str> {
    let safe: bool = sqlx::query_scalar(
        "SELECT NOT (rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb)
 AND NOT EXISTS (SELECT FROM pg_class WHERE relkind IN ('r','p') AND pg_has_role(relowner,'USAGE'))
 FROM pg_roles WHERE rolname=current_user",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| "Cannot verify database role")?;
    safe.then_some(()).ok_or("Unsafe database runtime role")
}

pub async fn tls(
    cert: String,
    key: String,
) -> Result<axum_server::tls_rustls::RustlsConfig, &'static str> {
    axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
        .await
        .map_err(|_| "Invalid TLS configuration")
}

fn upload_limit(ids: &BTreeSet<String>) -> usize {
    if ids.contains("uploadDocument") {
        fulling_ingest::LIMIT
    } else {
        0
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use fulling_plans::CallState;
    #[tokio::test]
    async fn recorded_outcomes_never_advise_automatic_retry() {
        let reference = Uuid::new_v4();
        for (failure, status, code) in [
            (
                Failure::Recorded(CallState::Unknown, reference),
                409,
                "INFERENCE_OUTCOME_UNKNOWN",
            ),
            (
                Failure::Attempt(CallState::Unknown, reference),
                503,
                "INFERENCE_OUTCOME_UNKNOWN",
            ),
            (
                Failure::Recorded(CallState::NotCommitted, reference),
                409,
                "INFERENCE_NOT_COMMITTED",
            ),
            (
                Failure::Attempt(CallState::Failed, reference),
                503,
                "INFERENCE_FAILED",
            ),
        ] {
            let r = finalize(Uuid::new_v4(), failure.into_response());
            assert_eq!(r.status(), status);
            assert!(!r.headers().contains_key(header::RETRY_AFTER));
            let data = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
            let v: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(v["code"], code);
            assert_eq!(v["retryable"], false);
            assert_eq!(v["details"]["reference"], reference.to_string());
            assert!(v["message"].as_str().unwrap().contains("another charge"));
        }
        let r = finalize(Uuid::new_v4(), Failure::Unavailable.into_response());
        assert_eq!(r.status(), 503);
        assert!(r.headers().contains_key(header::RETRY_AFTER));
    }
}
