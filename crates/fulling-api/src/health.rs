//! Anonymous operational routes, outside the authenticated API contract.
use axum::{
    Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use std::{future::Future, time::Duration};

pub fn valid_revision(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

fn revision(value: Option<&'static str>) -> &'static str {
    value.filter(|v| valid_revision(v)).unwrap_or("unknown")
}

fn response(status: StatusCode) -> Response {
    let id = revision(option_env!("FULLING_BUILD_REVISION"));
    (status, [("x-fulling-revision", id)], ()).into_response()
}

pub fn attach(app: Router, pool: sqlx::PgPool) -> Router {
    routes(app, move || {
        let pool = pool.clone();
        async move { ready(&pool).await }
    })
}

fn routes<F, Fut>(app: Router, check: F) -> Router
where
    F: Fn() -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<(), &'static str>> + Send + 'static,
{
    app.route("/livez", get(|| async { response(StatusCode::OK) }))
        .route(
            "/readyz",
            get(move || {
                let result = check();
                async move {
                    let status = match tokio::time::timeout(Duration::from_secs(2), result).await {
                        Ok(Ok(())) => StatusCode::OK,
                        _ => StatusCode::SERVICE_UNAVAILABLE,
                    };
                    response(status)
                }
            }),
        )
}

async fn ready(pool: &sqlx::PgPool) -> Result<(), &'static str> {
    crate::check_runtime(pool).await?;
    let ok: bool = sqlx::query_scalar(
        "SELECT NOT has_schema_privilege('public','CREATE')
        AND NOT has_database_privilege(current_database(),'CREATE,TEMP')
        AND NOT EXISTS (SELECT FROM pg_auth_members WHERE member=current_user::regrole)
        AND has_column_privilege('fp_calls','status','UPDATE')
        AND has_column_privilege('fp_calls','tokens','UPDATE')
        AND NOT has_table_privilege('auth_future','INSERT,UPDATE,DELETE')
        AND NOT has_any_column_privilege('auth_future','INSERT,UPDATE')
        AND has_column_privilege('auth_origin','tenant_id','INSERT')
        AND has_column_privilege('auth_origin','resource_id','INSERT')
        AND has_column_privilege('auth_origin','job','INSERT')
        AND has_column_privilege('auth_origin','generation','INSERT')
        AND NOT has_column_privilege('auth_origin','recorded_at','INSERT')
        AND has_table_privilege('auth_original_version','INSERT')
        AND NOT has_any_column_privilege('auth_origin','UPDATE')
        AND NOT has_any_column_privilege('auth_original_version','UPDATE')
        AND NOT has_table_privilege('auth_origin','DELETE')
        AND NOT has_table_privilege('auth_original_version','DELETE')
        AND NOT has_column_privilege('fp_calls','units','UPDATE')",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| "Role check failed")?;
    if !ok {
        return Err("Unsafe runtime grants");
    }
    sqlx::query("SELECT c.id FROM auth_credentials c, auth_chain, auth_future, auth_origin, auth_original_version, fj_jobs, api_policy_keys, fi_inputs, search_heads, fp_plans, fp_boards, fp_flows, fp_batches, fp_calls LIMIT 0")
        .execute(pool).await.map_err(|_| "Missing API schema or access")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use std::future::pending;

    #[test]
    fn revision_is_exact_or_unknown() {
        const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
        assert_eq!(revision(Some(SHA)), SHA);
        for bad in [
            None,
            Some(""),
            Some("short"),
            Some("0000000000000000000000000000000000000000"),
            Some("1234567890ABCDEF1234567890abcdef12345678"),
            Some("1234567890abcdef1234567890abcdef1234567g"),
            Some("1234567890abcdef1234567890abcdef12345678 "),
        ] {
            assert_eq!(revision(bad), "unknown");
        }
    }

    async fn request<S: axum::ServiceExt<Request<Body>, Response = Response>>(
        mut app: S,
        path: &str,
        status: u16,
    ) {
        let resp = app
            .call(Request::get(path).body(Body::empty()).unwrap())
            .await
            .ok()
            .unwrap();
        assert_eq!(resp.status(), status);
        assert_eq!(
            resp.headers()["x-fulling-revision"],
            revision(option_env!("FULLING_BUILD_REVISION"))
        );
        assert!(
            resp.headers()
                .keys()
                .all(|h| matches!(h.as_str(), "x-fulling-revision" | "content-length"))
        );
        assert!(to_bytes(resp.into_body(), 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn probes_are_independent_and_redact_failures() {
        let live = routes(Router::new(), || async { panic!("must not check") });
        request(live, "/livez", 200).await;
        request(routes(Router::new(), || async { Ok(()) }), "/readyz", 200).await;
        request(
            routes(Router::new(), || async {
                Err("sensitive dependency detail")
            }),
            "/readyz",
            503,
        )
        .await;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new_without_pgpass());
        pool.close().await;
        request(attach(Router::new(), pool), "/readyz", 503).await;
    }

    #[tokio::test]
    async fn readiness_is_bounded() {
        tokio::time::timeout(
            Duration::from_secs(3),
            request(routes(Router::new(), pending), "/readyz", 503),
        )
        .await
        .unwrap();
    }
}
