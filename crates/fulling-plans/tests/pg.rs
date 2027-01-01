use chrono::{Duration, Utc};
use fulling_auth::{Action, Auth, Effect, Identity, Policy};
use fulling_jobs as jobs;
use fulling_plans::*;
use sqlx::{postgres::PgConnectOptions, PgPool};
use uuid::Uuid;

async fn actor(admin: &Auth, auth: &Auth, owner: &PgPool, name: &str) -> Identity {
    let issued = admin
        .issue("t", &[name], Utc::now() + Duration::hours(1))
        .await
        .unwrap();
    for (r, a) in [
        ("contracts", Action::Read),
        ("customers", Action::Read),
        ("contracts", Action::Write),
        ("plans.cost", Action::Manage),
        ("plans.write", Action::Manage),
    ] {
        admin
            .seed(
                "t",
                &Policy {
                    principal_id: name.into(),
                    resource_id: r.into(),
                    action: a,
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
    sqlx::query("insert into fp_people(tenant,credential) values('t',$1)")
        .bind(issued.id)
        .execute(owner)
        .await
        .unwrap();
    auth.authenticate(&format!("Bearer {}", issued.token), Uuid::new_v4())
        .await
        .unwrap()
}
fn snapshot() -> Snapshot {
    let mut s = Snapshot {
        contracts: vec![],
        customers: vec![],
        from: "2027-01-01".parse().unwrap(),
        before: "2027-04-01".parse().unwrap(),
        versions: ["v3".into(), "v2".into()],
        complete: true,
        cost_cents: 50,
        threshold_cents: 20,
        budget_cents: 100,
    };
    for (i, n) in [100, 200, 50, 80].into_iter().enumerate() {
        s.contracts.push(Contract {
            id: i.to_string(),
            customer_id: i.to_string(),
            domain: "A".into(),
            expires_on: s.from,
            currency: if i == 2 { Currency::USD } else { Currency::CNY },
            cents: n * 100,
            evidence_id: format!("ev{i}"),
            version: 3,
            target: Some(Target {
                version: 1,
                region: None,
            }),
        });
    }
    for (i, k) in [0, 1, 2, 3, 3, 0].into_iter().enumerate() {
        s.customers.push(Customer {
            id: i.to_string(),
            customer_id: k.to_string(),
            domain: if i == 5 { "B" } else { "A" }.into(),
            region: if i == 5 { "West" } else { "East" }.into(),
            version: 2,
            evidence_id: format!("a{i}"),
        })
    }
    s
}
#[tokio::test]
#[ignore = "isolated PG16 cluster only"]
async fn lifecycle() {
    let socket = std::env::var("PLAN_SOCKET").unwrap();
    assert!(socket.starts_with("/tmp/pl212."));
    let opts = PgConnectOptions::new()
        .socket(socket)
        .port(55212)
        .database("postgres")
        .username(&std::env::var("USER").unwrap());
    let root = PgPool::connect_with(opts.clone()).await.unwrap();
    let db = format!("p{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {db}"))
        .execute(&root)
        .await
        .unwrap();
    let opts = opts.database(&db);
    let owner = PgPool::connect_with(opts.clone()).await.unwrap();
    fulling_auth::migrate(&owner).await.unwrap();
    let mut m = sqlx::migrate!("../fulling-jobs/migrations");
    m.set_ignore_missing(true);
    m.run(&owner).await.unwrap();
    migrate(&owner).await.unwrap();
    for sql in [
        include_str!("../../fulling-jobs/tests/runtime.sql"),
        include_str!("../../fulling-auth/runtime.sql"),
        include_str!("../runtime.sql"),
    ] {
        sqlx::raw_sql(
            &sql.replace("fulling_runtime", &db)
                .replace("fj_runtime", &db),
        )
        .execute(&owner)
        .await
        .unwrap();
    }
    let pool = PgPool::connect_with(opts.username(&db)).await.unwrap();
    let admin = Auth::new(owner.clone(), "issuer", "api").unwrap();
    let auth = Auth::new(pool.clone(), "issuer", "api").unwrap();
    let svc = Service {
        auth: &auth,
        request: Uuid::new_v4(),
    };
    let user = actor(&admin, &auth, &owner, "user").await;
    let finance = actor(&admin, &auth, &owner, "finance").await;
    let editor = actor(&admin, &auth, &owner, "editor").await;
    let r = PlanRequest {
        resource_ids: ["contracts".into(), "customers".into()],
        intent: WRITE.into(),
    };
    let mut s = snapshot();
    for i in 0..5 {
        let mut t = jobs::begin(&owner, "t").await.unwrap();
        publish(&mut t, "t", &r.resource_ids, &s).await.unwrap();
        t.commit().await.unwrap();
        let mut tx = jobs::begin(&pool, "t").await.unwrap();
        let plan = svc
            .create_plan(&mut tx, &user, &format!("p{i}"), &r)
            .await
            .unwrap();
        assert_eq!(plan["assumptions"][4]["groups"][0]["amount"], "300.00");
        assert_eq!(plan["assumptions"][4]["groups"][1]["amount"], "50.00");
        let req = ApprovalRequest {
            plan_id: plan["id"].as_str().unwrap().into(),
            digest: plan["digest"].as_str().unwrap().into(),
        };
        if i < 2 {
            assert_eq!(plan["assumptions"][3]["matched"], 3);
            assert_eq!(plan["assumptions"][3]["total"], 4);
            assert_eq!(
                plan["unresolved"][0],
                if i == 0 {
                    "ambiguous_customer"
                } else {
                    "unmatched_customer"
                }
            );
            assert_eq!(
                svc.approve_plan(&mut tx, &finance, "bad", &req, Purpose::Cost)
                    .await,
                Err(Error::Unresolved)
            );
            s.customers.retain(|c| c.customer_id != "3");
            if i == 1 {
                s.contracts.pop();
            }
            continue;
        }
        assert_eq!(
            svc.approve_plan(&mut tx, &user, "self", &req, Purpose::Write)
                .await,
            Err(Error::Denied)
        );
        svc.approve_plan(&mut tx, &finance, &format!("c{i}"), &req, Purpose::Cost)
            .await
            .unwrap();
        assert_eq!(
            svc.get_plan(&mut tx, &user, &req.plan_id).await.unwrap()["approval_status"],
            "pending"
        );
        svc.approve_plan(&mut tx, &editor, &format!("w{i}"), &req, Purpose::Write)
            .await
            .unwrap();
        assert!(svc
            .get_plan(&mut tx, &editor, &req.plan_id)
            .await
            .unwrap()
            .get("approval_id")
            .is_none());
        let view = svc.get_plan(&mut tx, &user, &req.plan_id).await.unwrap();
        let run = Run {
            plan_id: req.plan_id,
            digest: req.digest,
            approval_id: Some(view["approval_id"].as_str().unwrap().into()),
            replay_mode: None,
        };
        tx.commit().await.unwrap();
        let mut other = jobs::begin(&pool, "other").await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM fp_plans")
            .fetch_one(&mut *other)
            .await
            .unwrap();
        assert_eq!(n, 0);
        other.rollback().await.unwrap();
        if i == 3 {
            // Change the target in this transaction only, then roll back the
            // fixture and verify the same approval can still be submitted.
            let mut probe = jobs::begin(&pool, "t").await.unwrap();
            compare_and_set(
                &mut probe,
                "t",
                "contracts",
                "2",
                s.contracts[2].target.as_ref().unwrap(),
                Some("West"),
            )
            .await
            .unwrap();
            assert!(matches!(
                svc.run_plan(&mut probe, &user, "fresh-stale", &run).await,
                Err(Error::TargetChanged)
            ));
            let absent:bool=sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM fj_requests WHERE tenant='t' AND key='fresh-stale') AND (SELECT body->>'used' IS NULL FROM fp_plans WHERE tenant='t' AND id=$1)").bind(&run.plan_id).fetch_one(&mut *probe).await.unwrap();
            assert!(absent);
            probe.rollback().await.unwrap();
        }
        if i == 4 {
            sqlx::query("UPDATE fp_plans SET body=jsonb_set(body,'{approvals,Cost,expires}',to_jsonb('2000-01-01T00:00:00Z'::text)) WHERE id=$1").bind(&run.plan_id).execute(&owner).await.unwrap();
            let mut tx = jobs::begin(&pool, "t").await.unwrap();
            assert!(matches!(
                svc.run_plan(&mut tx, &user, "expired", &run).await,
                Err(Error::Expired)
            ));
            break;
        }
        let submit = || async {
            let mut tx = jobs::begin(&pool, "t").await.unwrap();
            let op = svc
                .run_plan(&mut tx, &user, &format!("r{i}"), &run)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            op
        };
        let (x, y) = tokio::join!(submit(), submit());
        assert_eq!(x.id, y.id);
        assert_ne!(x.fresh, y.fresh);
        let mut tx = jobs::begin(&pool, "t").await.unwrap();
        assert!(matches!(
            svc.run_plan(&mut tx, &user, "reuse", &run).await,
            Err(Error::Conflict)
        ));
        tx.rollback().await.unwrap();
        if i == 2 {
            let mut t = jobs::begin(&owner, "t").await.unwrap();
            compare_and_set(
                &mut t,
                "t",
                "contracts",
                "2",
                s.contracts[2].target.as_ref().unwrap(),
                None,
            )
            .await
            .unwrap();
            t.commit().await.unwrap();
            s.contracts[2].target.as_mut().unwrap().version = 2;
        }
        let lease = jobs::claim(&pool, "t", 1, 60).await.unwrap().unwrap();
        svc.process(&pool, "t", &lease).await.unwrap();
        let count: i64 = sqlx::query_scalar("select count(*) from fp_history")
            .fetch_one(&owner)
            .await
            .unwrap();
        assert_eq!(count, if i == 2 { 0 } else { 3 });
        let rows: i64 = sqlx::query_scalar("select count(*) from fj_rows")
            .fetch_one(&owner)
            .await
            .unwrap();
        assert_eq!(rows, if i == 2 { 0 } else { 2 });

        if i == 3 {
            let mut t = jobs::begin(&pool, "t").await.unwrap();
            let replay = svc.run_plan(&mut t, &user, "r3", &run).await.unwrap();
            assert!(!replay.fresh);
            assert_eq!(replay.id, lease.id);
            let changed = Run {
                replay_mode: Some("deterministic".into()),
                plan_id: run.plan_id.clone(),
                digest: run.digest.clone(),
                approval_id: run.approval_id.clone(),
            };
            assert!(matches!(
                svc.run_plan(&mut t, &user, "r3", &changed).await,
                Err(Error::IdempotencyConflict)
            ));
            let released = svc
                .release_job(&mut t, &user, &run.plan_id, &lease.id)
                .await
                .unwrap();
            assert_eq!(released["result"]["dataset_id"], format!("ds_{}", lease.id));
            let page = svc
                .rows(&mut t, &user, &run.plan_id, &lease.id, None, None)
                .await
                .unwrap();
            assert_eq!(page["items"][0]["amount"], "300.00");
            t.commit().await.unwrap();
            for c in &mut s.contracts {
                let target = c.target.as_mut().unwrap();
                target.version += 1;
                target.region = Some("East".into())
            }
        }
    }
    s.cost_cents = 0;
    let read = PlanRequest {
        intent: READ.into(),
        resource_ids: r.resource_ids,
    };
    let mut t = jobs::begin(&owner, "t").await.unwrap();
    publish(&mut t, "t", &read.resource_ids, &s).await.unwrap();
    t.commit().await.unwrap();
    let mut tx = jobs::begin(&pool, "t").await.unwrap();
    let v = svc
        .create_plan(&mut tx, &user, "read", &read)
        .await
        .unwrap();
    let mut run = Run {
        plan_id: v["id"].as_str().unwrap().into(),
        digest: "invalid".into(),
        approval_id: None,
        replay_mode: None,
    };
    assert!(matches!(
        svc.run_plan(&mut tx, &user, "bad", &run).await,
        Err(Error::Conflict)
    ));
    run.digest = v["digest"].as_str().unwrap().into();
    svc.run_plan(&mut tx, &user, "read", &run).await.unwrap();
    tx.commit().await.unwrap();
    let mut t = jobs::begin(&owner, "t").await.unwrap();
    publish(&mut t, "t", &read.resource_ids, &s).await.unwrap();
    t.commit().await.unwrap();
    let mut tx = jobs::begin(&pool, "t").await.unwrap();
    assert_eq!(
        svc.get_plan(&mut tx, &user, &run.plan_id).await,
        Err(Error::Conflict)
    );
    tx.rollback().await.unwrap();
    let mut locked = jobs::begin(&pool, "t").await.unwrap();
    svc.create_plan(&mut locked, &user, "lock", &read)
        .await
        .unwrap();
    let revocation = admin.revoke("t", user.credential(), Uuid::new_v4());
    tokio::pin!(revocation);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), &mut revocation)
            .await
            .is_err()
    );
    locked.commit().await.unwrap();
    revocation.await.unwrap();
    let lease = jobs::claim(&pool, "t", 1, 60).await.unwrap().unwrap();
    svc.process(&pool, "t", &lease).await.unwrap();
    let state: String = sqlx::query_scalar("select state from fj_jobs where id=$1")
        .bind(&lease.id)
        .fetch_one(&owner)
        .await
        .unwrap();
    assert_eq!(state, "failed");

    for (resource, id) in [("contracts", "2"), ("customers", "1")] {
        admin
            .seed(
                "t",
                &Policy {
                    principal_id: "editor".into(),
                    resource_id: resource.into(),
                    action: Action::Read,
                    effect: Effect::Deny,
                    columns: None,
                    predicate: Some(fulling_auth::Predicate::Eq(
                        "row.id".into(),
                        serde_json::json!(id),
                    )),
                    expires_at: None,
                },
                false,
            )
            .await
            .unwrap();
    }
    let mut tx = jobs::begin(&pool, "t").await.unwrap();
    let v = svc
        .create_plan(&mut tx, &editor, "scoped", &read)
        .await
        .unwrap();
    assert_eq!(v["assumptions"][3]["total"], 2);
    assert_eq!(v["assumptions"][3]["matched"], 1);
    assert_eq!(v["unresolved"][0], "unmatched_customer");
    assert!(!v.to_string().contains("ev2"));
    tx.commit().await.unwrap();
    s.cost_cents = s.budget_cents + 1;
    let mut t = jobs::begin(&owner, "t").await.unwrap();
    publish(&mut t, "t", &read.resource_ids, &s).await.unwrap();
    t.commit().await.unwrap();
    let mut tx = jobs::begin(&pool, "t").await.unwrap();
    assert_eq!(
        svc.create_plan(&mut tx, &editor, "budget", &read).await,
        Err(Error::Budget)
    );
}
