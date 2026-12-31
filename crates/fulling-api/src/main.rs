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
    if env::args().nth(1).as_deref() == Some("--pdf-child") {
        return fulling_ingest::pdf_child().map_err(|e| match e {
            fulling_ingest::Error::Storage => "Child limit unavailable",
            _ => "Invalid PDF",
        });
    }
    let mvp = mvp_enabled(env::var("FULLING_API_PROFILE"))?;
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
    let backend = Backend::new(
        pool.clone(),
        &setting("FULLING_ISSUER")?,
        &setting("FULLING_AUDIENCE")?,
    )?;
    let backend = if mvp { backend.mvp() } else { backend };
    let backend = if configured > 0 {
        backend.with_ingestion(
            fulling_ingest::Worker::configured().map_err(|_| "Invalid OSS settings")?,
        )
    } else {
        backend
    };
    #[cfg(feature = "offline")]
    let backend = if let Ok(dir) = env::var("FULLING_TEST_OBJECTS") {
        if configured > 0 || !bind.ip().is_loopback() {
            return Err("Unsafe test settings");
        }
        backend.with_ingestion(
            fulling_ingest::Worker::offline(
                std::path::Path::new(&dir),
                vec!["tenant_a".into(), "tenant_b".into()],
            )
            .map_err(|_| "Test directory unavailable")?,
        )
    } else {
        backend
    };
    let app = fulling_api::health::attach(backend.app(&base)?, pool);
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

fn mvp_enabled(profile: Result<String, env::VarError>) -> Result<bool, &'static str> {
    match profile {
        Err(env::VarError::NotPresent) => Ok(false),
        Ok(name) if name == "mvp" => Ok(true),
        _ => Err("Invalid FULLING_API_PROFILE"),
    }
}
#[test]
fn profile_must_be_explicit_and_exact() {
    assert_eq!(mvp_enabled(Err(env::VarError::NotPresent)), Ok(false));
    assert_eq!(mvp_enabled(Ok("mvp".into())), Ok(true));
    for invalid in ["", "MVP", "mvp ", "full"] {
        assert!(mvp_enabled(Ok(invalid.into())).is_err());
    }
}
