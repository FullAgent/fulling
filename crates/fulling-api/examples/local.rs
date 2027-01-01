//! Disposable socket-only test cluster. Never linked into the API.
#[path = "../../fulling-auth/tests/support/mod.rs"]
mod support;
use fulling_api::backend::{Manifest, migrate};
use fulling_auth::{Action, Auth, Effect, Operation, Policy};
use fulling_jobs as jobs;
use serde_json::json;
use sqlx::{PgPool, postgres::PgConnectOptions};
use std::{
    env, fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};
use uuid::Uuid;

#[tokio::main]
async fn main() {
    let dir = PathBuf::from(env::var("FULLING_TEST_SOCKET").unwrap());
    assert!(dir.is_absolute() && dir.metadata().unwrap().permissions().mode() & 0o077 == 0);
    let options = PgConnectOptions::new()
        .socket(&dir)
        .port(if cfg!(feature = "offline") {
            55228
        } else {
            55213
        })
        .username("owner")
        .database("postgres");
    let owner = PgPool::connect_with(options.clone()).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW listen_addresses")
            .fetch_one(&owner)
            .await
            .unwrap(),
        ""
    );
    sqlx::raw_sql("CREATE ROLE fulling_runtime LOGIN NOSUPERUSER NOBYPASSRLS; REVOKE CREATE ON SCHEMA public FROM PUBLIC").execute(&owner).await.unwrap();
    for _ in 0..2 {
        migrate(&owner).await.unwrap();
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations WHERE success")
            .fetch_one(&owner)
            .await
            .unwrap(),
        8
    );
    let grants = include_str!("../../fulling-auth/runtime.sql");
    for sql in [
        grants.split("-- Only required").next().unwrap(),
        include_str!("../../fulling-plans/runtime.sql"),
        include_str!("../../fulling-search/runtime.sql"),
        include_str!("../runtime.sql"),
        include_str!("../../fulling-jobs/tests/runtime.sql"),
        &grants.replace("fulling_runtime", "fj_runtime"),
    ] {
        sqlx::raw_sql(sql).execute(&owner).await.unwrap();
    }
    let issuer = env::var("FULLING_ISSUER").unwrap();
    let audience = env::var("FULLING_AUDIENCE").unwrap();
    let admin = Auth::new(owner.clone(), &issuer, &audience).unwrap();
    #[allow(unused_mut)]
    let mut users = support::fixtures(&admin, "ds").await.unwrap();
    #[cfg(feature = "offline")]
    for tenant in ["tenant_a", "tenant_b"] {
        let approver = admin
            .issue(
                tenant,
                &["cost"],
                chrono::Utc::now() + chrono::Duration::minutes(30),
            )
            .await
            .unwrap();
        let mut tx = jobs::begin(&owner, tenant).await.unwrap();
        sqlx::query("INSERT INTO fp_people(tenant,credential) VALUES($1,$2)")
            .bind(tenant)
            .bind(approver.id)
            .execute(&mut *tx)
            .await
            .unwrap();
        users.insert((tenant, "cost"), approver);
        sqlx::query("INSERT INTO fi_domains VALUES($1,'default')")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fi_sources VALUES($1,'default','crm','public','customers',1,$2)")
            .bind(tenant)
            .bind(json!([{"id":"a","customer_id":"c1","region":"north"},{"id":"b","customer_id":"c2","region":null}]))
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO fp_people(tenant,credential) VALUES($1,$2)")
            .bind(tenant)
            .bind(users[&(tenant, "manager")].id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        use sha2::{Digest, Sha256};
        let rid = |v: serde_json::Value| format!("{:x}", Sha256::digest(v.to_string()));
        let doc = rid(json!([
            tenant,
            "default",
            "renewal.pdf",
            "/documents",
            null
        ]));
        let table = rid(json!([
            tenant,
            "default",
            "customers",
            "/tables",
            ["crm", "public", "customers"]
        ]));
        for (principal_id, resource_id, action) in [
            ("reader", "default", Action::Read),
            ("writer", "default", Action::Read),
            ("writer", "default", Action::Write),
            ("writer", "crm", Action::Read),
            ("cost", "plans.cost", Action::Manage),
            ("cost", "crm", Action::Read),
            ("cost", "default", Action::Read),
            ("cost", &doc, Action::Read),
            ("cost", &table, Action::Read),
            ("manager", "crm", Action::Read),
            ("manager", "default", Action::Read),
            ("manager", "datasets", Action::Read),
            ("manager", "dashboards", Action::Read),
            ("manager", "plans.schedule", Action::Manage),
            ("writer", "workflows", Action::Write),
            ("manager", "workflows", Action::Manage),
            ("writer", "dashboards", Action::Write),
            ("writer", "dashboards", Action::Read),
            ("reader", "dashboards", Action::Read),
            ("reader", "datasets", Action::Read),
            ("writer", "datasets", Action::Read),
            ("writer", "datasets", Action::Write),
            ("manager", "plans.write", Action::Manage),
            ("manager", &doc, Action::Read),
            ("manager", &doc, Action::Write),
            ("manager", &table, Action::Read),
            ("writer", &doc, Action::Read),
            ("writer", &doc, Action::Write),
            ("writer", &table, Action::Read),
            ("writer", &table, Action::Write),
        ] {
            admin
                .seed(
                    tenant,
                    &Policy {
                        principal_id: principal_id.into(),
                        resource_id: resource_id.into(),
                        action,
                        effect: Effect::Allow,
                        columns: None,
                        predicate: None,
                        expires_at: None,
                    },
                    false,
                )
                .await
                .unwrap();
        }
    }
    let worker = PgPool::connect_with(options.username("fj_runtime"))
        .await
        .unwrap();
    let auth = Auth::new(worker.clone(), &issuer, &audience).unwrap();
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(dir.join("fixtures"))
        .unwrap();
    for ((tenant, name), issued) in &users {
        writeln!(out, "{tenant}_{name}={}", issued.token).unwrap();
    }
    for tenant in ["tenant_a", "tenant_b"] {
        for (principal_id, resource_id, delegable) in [
            ("reader", "doc", false),
            ("reader", "ev", false),
            ("manager", "ds", true),
        ] {
            admin
                .seed(
                    tenant,
                    &Policy {
                        principal_id: principal_id.into(),
                        resource_id: resource_id.into(),
                        action: Action::Read,
                        effect: Effect::Allow,
                        columns: None,
                        predicate: None,
                        expires_at: None,
                    },
                    delegable,
                )
                .await
                .unwrap();
        }
        let issued = &users[&(tenant, "reader")];
        let manifest = Manifest {
            credential: issued.id,
            dataset: "ds".into(),
            sources: [("doc".into(), "v1".into())].into(),
            evidence: ["ev".into()].into(),
            query_digest: "synthetic-query-v1".into(),
        };
        let who = auth
            .authenticate(&format!("Bearer {}", issued.token), Uuid::new_v4())
            .await
            .unwrap();
        for key in ["published", "pending"] {
            let mut tx = jobs::begin(&worker, tenant).await.unwrap();
            let generation = manifest
                .generation(&auth, &mut tx, &who, Uuid::new_v4(), Operation::Queue)
                .await
                .unwrap();
            let grant = jobs::Grant {
                tenant,
                actor: who.principal(),
                generation: &generation,
                action: jobs::Action::Submit("POST", "/runs"),
            };
            let job = jobs::enqueue(
                &mut tx,
                &grant,
                key,
                b"synthetic-query-v1",
                jobs::Tier::Interactive,
                json!(manifest),
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            writeln!(out, "{tenant}_{key}={}", job.id).unwrap();
            if key == "pending" {
                continue;
            }
            let lease = jobs::claim(&worker, tenant, 1, 30).await.unwrap().unwrap();
            let mut tx = jobs::begin(&worker, tenant).await.unwrap();
            let actor = auth
                .resume_job(&mut tx, tenant, manifest.credential)
                .await
                .unwrap();
            for op in [Operation::Execute, Operation::Publish] {
                let current = manifest
                    .generation(&auth, &mut tx, &actor, Uuid::new_v4(), op)
                    .await
                    .unwrap();
                assert!(current == lease.generation);
            }
            let grant = jobs::Grant {
                tenant,
                actor: actor.principal(),
                generation: &generation,
                action: jobs::Action::Execute(&lease.id),
            };
            lease
                .finish(
                    &mut tx,
                    &grant,
                    Ok(jobs::Success {
                        resource_id: None,
                        dataset: Some((
                            "ds".into(),
                            (1..=5).map(|n| json!({"n":n,"evidence_id":"ev"})).collect(),
                        )),
                        matched: 5,
                        review: 1,
                        gaps: vec!["page 8".into()],
                    }),
                )
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }
    }
}
