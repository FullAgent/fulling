use chrono::{Duration, Utc};
use fulling_auth::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;
use Action::*;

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
    let socket = std::env::var("SEARCH_TEST_SOCKET").unwrap();
    assert!(socket.starts_with("/tmp/"));
    let options = PgConnectOptions::new()
        .socket(socket)
        .port(55209)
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
    fulling_search::migrate(&owner).await.unwrap();
    sqlx::raw_sql(&include_str!("../runtime.sql").replace("fulling_runtime", &role))
        .execute(&owner)
        .await
        .unwrap();
    sqlx::raw_sql(
        &include_str!("../../fulling-auth/runtime.sql").replace("fulling_runtime", &role),
    )
    .execute(&owner)
    .await
    .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.username(&role))
        .await
        .unwrap();
    use fulling_search::{publish, withdraw, Locator, Publication, Search, Service, Source};
    let admin = Auth::new(owner.clone(), "issuer", "api").unwrap();
    let api = Auth::new(pool.clone(), "issuer", "api").unwrap();
    let request = Uuid::new_v4();
    let mut users = vec![];
    for tenant in ["a", "b"] {
        let token = admin
            .issue(tenant, &["reader"], Utc::now() + Duration::hours(1))
            .await
            .unwrap();
        for resource in ["doc", "table", "private", "east"] {
            let mut p = policy("reader", Read);
            p.resource_id = resource.into();
            admin.seed(tenant, &p, false).await.unwrap();
        }
        let who = api
            .authenticate(&format!("Bearer {}", token.token), request)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        api.check(
            &mut tx,
            &who,
            request,
            Operation::Query,
            &Access::full("doc", Read),
            None,
        )
        .await
        .unwrap();
        for (resource_id, domain_id, key) in [
            ("doc", "east", "1"),
            ("table", "east", "2"),
            ("private", "west", "0"),
        ] {
            let mut sources = [Source {
                evidence_id: format!("{key}{tenant}"),
                locator: if key == "2" {
                    Locator::Row {
                        row_id: "r42".into(),
                    }
                } else {
                    Locator::Page { page: 4 }
                },
                text: format!("合同到期 {tenant} {resource_id}"),
            }];
            for _ in 0..2 {
                publish(
                    &mut tx,
                    Publication {
                        tenant,
                        resource_id,
                        domain_id,
                        version: 3,
                        sources: &sources,
                    },
                )
                .await
                .unwrap();
            }
            sources[0].text.push('!');
            assert!(matches!(
                publish(
                    &mut tx,
                    Publication {
                        tenant,
                        resource_id,
                        domain_id,
                        version: 3,
                        sources: &sources
                    }
                )
                .await,
                Err(Error::Stale)
            ));
        }
        tx.commit().await.unwrap();
        users.push(who);
    }
    let service = Service {
        pool: &pool,
        auth: &api,
        who: &users[0],
        request,
    };
    let input = || Search {
        query: "合同何时到期？".into(),
        resource_ids: vec!["doc".into(), "private".into(), "table".into()],
        limit: 1,
    };
    for offset in 0..2 {
        let hits = service.page(input(), offset).await.unwrap();
        assert_eq!(hits.items.len(), 1);
        let hit = service
            .get_evidence(&hits.items[0].evidence_id)
            .await
            .unwrap();
        assert_eq!(hit.version, 3);
        if offset == 0 {
            assert_eq!(hit.excerpt, "合同到期 a doc");
            assert!(matches!(hit.locator, Locator::Page { page: 4 }))
        } else {
            assert_eq!(hit.excerpt, "合同到期 a table");
            assert!(matches!(hit.locator,Locator::Row{row_id} if row_id=="r42"))
        }
    }
    assert!(service.page(input(), 2).await.unwrap().items.is_empty());
    for key in ["0a", "1b", "unknown"] {
        assert!(matches!(
            service.get_evidence(key).await,
            Err(Error::Forbidden)
        ))
    }
    let mut tx = pool.begin().await.unwrap();
    api.check(
        &mut tx,
        &users[0],
        request,
        Operation::Query,
        &Access::full("doc", Read),
        None,
    )
    .await
    .unwrap();
    // Evidence is immutable even across different resources. A collision must
    // roll back the head update along with the failed projection.
    let forged = [Source {
        evidence_id: "2a".into(),
        locator: Locator::Page { page: 1 },
        text: "wrong source".into(),
    }];
    assert!(publish(
        &mut tx,
        Publication {
            tenant: "a",
            resource_id: "doc",
            domain_id: "east",
            version: 4,
            sources: &forged
        }
    )
    .await
    .is_err());
    tx.rollback().await.unwrap();
    assert_eq!(service.get_evidence("1a").await.unwrap().version, 3);
    let mut tx = pool.begin().await.unwrap();
    api.check(
        &mut tx,
        &users[0],
        request,
        Operation::Query,
        &Access::full("doc", Read),
        None,
    )
    .await
    .unwrap();
    withdraw(&mut tx, "a", "doc", 3).await.unwrap();
    // Retrieval racing withdrawal must wait for the publication lock.
    let other = PgPoolOptions::new()
        .connect_with(pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let concurrent = Service {
        pool: &other,
        ..service
    };
    let read = concurrent.get_evidence("1a");
    tokio::pin!(read);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut read)
            .await
            .is_err()
    );
    tx.commit().await.unwrap();
    assert!(matches!(read.await, Err(Error::Forbidden)));
    admin
        .revoke("a", users[0].credential(), request)
        .await
        .unwrap();
    assert!(matches!(
        service.get_evidence("2a").await,
        Err(Error::Unauthenticated)
    ));
    assert!(matches!(
        service.search(input()).await,
        Err(Error::Unauthenticated)
    ));

    // Hold P0's exclusive tenant lock before a concurrent evidence request.
    // Simulate the two writes of credential revocation in one owner transaction.
    let mut revoking = owner.begin().await.unwrap();
    sqlx::query("update auth_tenants set revocation_epoch=revocation_epoch+1 where tenant_id='b'")
        .execute(&mut *revoking)
        .await
        .unwrap();
    sqlx::query("update auth_credentials set revoked=true where tenant_id='b' and id=$1")
        .bind(users[1].credential())
        .execute(&mut *revoking)
        .await
        .unwrap();
    let b = Service {
        who: &users[1],
        ..service
    };
    let pending = b.get_evidence("2b");
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut pending)
            .await
            .is_err()
    );
    revoking.commit().await.unwrap();
    assert!(matches!(pending.await, Err(Error::Unauthenticated)));
}
