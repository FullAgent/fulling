mod support;
use chrono::{Duration, Utc};
use fulling_auth::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;
use Action::*;
use Operation::*;

fn policy(user: &str, action: Action) -> Policy {
    Policy {
        principal_id: user.into(),
        resource_id: "r".into(),
        action,
        effect: Effect::Allow,
        columns: None,
        predicate: None,
        expires_at: None,
    }
}

#[tokio::test]
#[ignore = "requires disposable local cluster, see README"]
async fn restricted_runtime() {
    let socket = std::env::var("AUTH_TEST_SOCKET").unwrap();
    assert!(socket.starts_with("/tmp/"));
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(55210)
        .database("postgres")
        .username(&std::env::var("USER").unwrap());
    let root = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let db = format!("auth_{}", Uuid::new_v4().simple());
    let role = format!("run_{db}");
    for stmt in [
        format!("CREATE DATABASE {db}"),
        format!("CREATE ROLE {role} LOGIN NOSUPERUSER NOBYPASSRLS"),
    ] {
        sqlx::query(&stmt).execute(&root).await.unwrap();
    }
    let options = options.database(&db);
    let owner = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    migrate(&owner).await.unwrap();
    sqlx::raw_sql(&include_str!("../runtime.sql").replace("fulling_runtime", &role))
        .execute(&owner)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.username(&role))
        .await
        .unwrap();
    let admin = Auth::new(owner.clone(), "issuer", "api").unwrap();
    let api = Auth::new(pool.clone(), "issuer", "api").unwrap();
    let req = Uuid::new_v4();
    let fixtures = support::fixtures(&admin, "fixture").await.unwrap();
    for ((tenant, principal), issued) in fixtures {
        let actor = api
            .authenticate(&format!("Bearer {}", issued.token), req)
            .await
            .unwrap();
        assert_eq!(actor.tenant(), tenant);
        let mut tx = pool.begin().await.unwrap();
        for (expected, action) in [("reader", Read), ("writer", Write), ("manager", Manage)] {
            assert_eq!(
                api.check(
                    &mut tx,
                    &actor,
                    req,
                    Query,
                    &Access::full("fixture", action),
                    None
                )
                .await
                .is_ok(),
                expected == principal
            );
        }
        tx.commit().await.unwrap();
    }
    let expiry = Utc::now() + Duration::hours(1);
    let mut users = vec![];
    let mut tokens = vec![];
    for (tenant, chain) in [
        ("a", vec!["reader"]),
        ("b", vec!["reader"]),
        ("a", vec!["boss"]),
        ("a", vec!["writer"]),
        ("a", vec!["reader", "agent"]),
    ] {
        let issued = admin.issue(tenant, &chain, expiry).await.unwrap();
        let header = format!("Bearer {}", issued.token);
        users.push(api.authenticate(&header, req).await.unwrap());
        tokens.push(header);
    }
    let [reader, other, boss, writer, agent] = users.as_slice() else {
        panic!()
    };
    for bad in ["", "Basic invalid", "Bearer invalid"] {
        assert!(matches!(
            api.authenticate(bad, req).await,
            Err(Error::Unauthenticated)
        ))
    }
    for (i, a) in [("wrong", "api"), ("issuer", "wrong")] {
        assert!(Auth::new(pool.clone(), i, a)
            .unwrap()
            .authenticate(&tokens[0], req)
            .await
            .is_err());
    }
    admin
        .seed("a", &policy("boss", Manage), false)
        .await
        .unwrap();
    admin
        .seed("a", &policy("writer", Write), false)
        .await
        .unwrap();
    let p = policy("reader", Read);
    assert!(matches!(
        api.seed("a", &p, true).await,
        Err(Error::Forbidden)
    ));
    let mut tx = pool.begin().await.unwrap();
    let resumed = api
        .resume_job(&mut tx, "a", reader.credential())
        .await
        .unwrap();
    assert_eq!(resumed.principal(), reader.principal());
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(api
        .resume_job(&mut tx, "b", reader.credential())
        .await
        .is_err());
    tx.rollback().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(matches!(
        api.policy(&mut tx, boss, req, Command::Create(&p)).await,
        Err(Error::Forbidden)
    ));
    tx.commit().await.unwrap();
    admin.seed("a", &policy("boss", Read), true).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let grant = api
        .policy(&mut tx, boss, req, Command::Create(&p))
        .await
        .unwrap();
    api.policy(&mut tx, boss, req, Command::Get(&grant.id))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    for (user, allowed) in [
        (reader, Some(Read)),
        (other, None),
        (writer, Some(Write)),
        (agent, None),
    ] {
        let mut tx = pool.begin().await.unwrap();
        for action in [Read, Write, Manage] {
            let result = api
                .check(
                    &mut tx,
                    user,
                    req,
                    Execute,
                    &Access::full("r", action),
                    None,
                )
                .await;
            assert_eq!(result.is_ok(), allowed == Some(action));
        }
        if user.tenant() == "b" {
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT count(*) FROM auth_policies")
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap(),
                0
            );
            tx.rollback().await.unwrap();
        } else {
            tx.commit().await.unwrap();
        }
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM auth_policies")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
    }
    let read = Access::full("r", Read);
    let mut tx = pool.begin().await.unwrap();
    let v = api
        .check(&mut tx, reader, req, Queue, &read, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    admin
        .seed("a", &policy("writer", Read), false)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    api.check(&mut tx, reader, req, Execute, &read, Some(&v))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    api.policy(&mut tx, boss, req, Command::Delete(&grant.id))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    for op in [Execute, Publish, Query, Page] {
        assert!(matches!(
            api.check(&mut tx, reader, req, op, &read, Some(&v)).await,
            Err(Error::Stale)
        ));
    }
    assert!(matches!(
        api.check(&mut tx, reader, req, Query, &read, None).await,
        Err(Error::Forbidden)
    ));
    tx.commit().await.unwrap();
    admin.seed("a", &p, false).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let current = api
        .check(&mut tx, reader, req, Publish, &read, None)
        .await
        .unwrap();
    let revoke = admin.revoke("a", writer.credential(), req);
    tokio::pin!(revoke);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(150), &mut revoke)
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    revoke.await.unwrap();
    assert!(api.authenticate(&tokens[3], req).await.is_err());
    let mut tx = pool.begin().await.unwrap();
    assert!(matches!(
        api.check(&mut tx, reader, req, Page, &read, Some(&current))
            .await,
        Err(Error::Stale)
    ));
    assert!(matches!(
        api.check(&mut tx, writer, req, Query, &read, None).await,
        Err(Error::Unauthenticated)
    ));
    assert!(api
        .check(
            &mut tx,
            reader,
            req,
            Query,
            &Access::full("sensitive-value", Read),
            None
        )
        .await
        .is_err());
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(api
        .resume_job(&mut tx, "a", writer.credential())
        .await
        .is_err());
    tx.rollback().await.unwrap();
    sqlx::query("UPDATE auth_credentials SET expires_at=clock_timestamp() WHERE id=$1")
        .bind(other.credential())
        .execute(&owner)
        .await
        .unwrap();
    assert!(api.authenticate(&tokens[1], req).await.is_err());
    let logs: String =
        sqlx::query_scalar("SELECT json_agg(a)::text FROM auth_audit a WHERE request_id=$1")
            .bind(req)
            .fetch_one(&owner)
            .await
            .unwrap();
    for expected in [
        "Allowed",
        "Forbidden",
        "Stale",
        "Unauthenticated",
        "reader",
        "Publish",
    ] {
        assert!(logs.contains(expected))
    }
    assert!(!logs.contains("sensitive-value"));
    for token in tokens {
        assert!(!logs.contains(&token[7..]))
    }
    assert!(sqlx::query("SELECT digest FROM auth_credentials")
        .execute(&pool)
        .await
        .is_err());
    pool.close().await;
    owner.close().await;
    for stmt in [format!("DROP DATABASE {db}"), format!("DROP ROLE {role}")] {
        sqlx::query(&stmt).execute(&root).await.unwrap();
    }
}
