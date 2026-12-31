use fulling_api::backend::Backend;
use sqlx::postgres::PgPoolOptions;
use std::{env, net::SocketAddr};
fn setting(name: &'static str) -> Result<String, &'static str> {
    env::var(name)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or(name)
}

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let bind: SocketAddr = setting("FULLING_BIND_ADDR")?
        .parse()
        .map_err(|_| "Invalid FULLING_BIND_ADDR")?;
    let base = setting("FULLING_PUBLIC_BASE_URL")?;
    fulling_api::public_url(&base)?;
    let oss = [
        "FULLING_OSS_ENDPOINT",
        "FULLING_OSS_REGION",
        "FULLING_OSS_BUCKET",
        "FULLING_OSS_ACCESS_KEY_ID",
        "FULLING_OSS_ACCESS_KEY_SECRET",
    ];
    let configured = oss.iter().filter(|k| setting(k).is_ok()).count();
    if configured != 0 && configured != oss.len() {
        return Err("Incomplete OSS configuration");
    }
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&setting("DATABASE_URL")?)
        .await
        .map_err(|_| "Database unavailable")?;
    fulling_api::check_runtime(&pool).await?;
    let app = Backend::new(
        pool,
        &setting("FULLING_ISSUER")?,
        &setting("FULLING_AUDIENCE")?,
    )?
    .app(&base)?;
    if env::var_os("FULLING_TLS_CERT").is_some() || env::var_os("FULLING_TLS_KEY").is_some() {
        let config =
            fulling_api::tls(setting("FULLING_TLS_CERT")?, setting("FULLING_TLS_KEY")?).await?;
        axum_server::bind_rustls(bind, config)
            .serve(app.into_make_service())
            .await
            .map_err(|_| "TLS listener failed")
    } else {
        if !bind.ip().is_loopback() {
            return Err("Gateway backend must bind loopback");
        }
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|_| "Cannot bind HTTP listener")?;
        axum::serve(listener, app)
            .await
            .map_err(|_| "HTTP listener failed")
    }
}
