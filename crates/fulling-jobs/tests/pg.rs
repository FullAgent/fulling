use fulling_jobs::*;
use serde_json::{json, Value};
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    PgPool,
};

fn grant(action: Action<'_>) -> Grant<'_> {
    Grant {
        tenant: "a",
        actor: "u",
        generation: "1",
        action,
    }
}
async fn submit(pool: &PgPool, key: &str, body: &[u8]) -> Result<Registration, Error> {
    let mut t = begin(pool, "a").await?;
    let op = enqueue(
        &mut t,
        &grant(Action::Submit("POST", "/run")),
        key,
        body,
        Tier::Batch,
        json!({}),
    )
    .await?;
    t.commit().await?;
    Ok(op)
}
fn result() -> Success {
    Success {
        resource_id: None,
        dataset: Some((
            "d".into(),
            (0..7).map(|i| json!({"n":i,"evidence_id":"e"})).collect(),
        )),
        matched: 6,
        review: 1,
        gaps: vec!["page 8".into()],
    }
}
async fn page(pool: &PgPool, g: Grant<'_>, token: Option<&str>) -> Result<Value, Error> {
    let mut tx = begin(pool, g.tenant).await?;
    let v = list_rows(&mut tx, &g, "d", token, Some(2)).await?;
    tx.commit().await?;
    Ok(v)
}
async fn complete(pool: &PgPool, l: &Lease) -> Result<(), Error> {
    let mut t = begin(pool, "a").await?;
    l.finish(&mut t, &grant(Action::Execute(&l.id)), Ok(result()))
        .await?;
    t.commit().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires fresh isolated PG16 cluster with JOBS_SOCKET and JOBS_PORT"]
async fn postgres() {
    let opts = PgConnectOptions::new()
        .socket(std::env::var("JOBS_SOCKET").unwrap())
        .port(std::env::var("JOBS_PORT").unwrap().parse().unwrap())
        .username("jobs")
        .database("postgres");
    let admin = PgPool::connect_with(opts.clone()).await.unwrap();
    sqlx::migrate!().run(&admin).await.unwrap();
    sqlx::raw_sql(include_str!("runtime.sql"))
        .execute(&admin)
        .await
        .unwrap();
    let opts = opts.username("fj_runtime");
    let pool = PgPool::connect_with(opts.clone()).await.unwrap();
    let (x, y) = tokio::join!(submit(&pool, "k", b"a"), submit(&pool, "k", b"a"));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_ne!(x.fresh, y.fresh);
    assert_eq!(x.id, y.id);
    assert!(matches!(
        submit(&pool, "k", b"b").await,
        Err(Error::Conflict)
    ));
    let single = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .unwrap();
    for (tenant, expected) in [("a", 1), ("b", 0)] {
        let mut t = begin(&single, tenant).await.unwrap();
        let q = "SELECT count(*) FROM fj_jobs";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(q)
                .fetch_one(&mut *t)
                .await
                .unwrap(),
            expected
        );
        t.commit().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(q)
                .fetch_one(&single)
                .await
                .unwrap(),
            0
        );
    }
    assert!(claim(&pool, "b", 1, 60).await.unwrap().is_none());
    let stale = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    stale
        .heartbeat(
            &mut t,
            &grant(Action::Execute(&x.id)),
            60,
            json!({}),
            json!(3),
        )
        .await
        .unwrap();
    t.commit().await.unwrap();
    sqlx::query("UPDATE fj_jobs SET lease_until=now()-interval '1 second'")
        .execute(&admin)
        .await
        .unwrap();
    let lease = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    assert_eq!(complete(&pool, &stale).await, Err(Error::LostLease));
    let mut t = begin(&pool, "a").await.unwrap();
    assert_eq!(
        lease
            .lock(&mut t, &grant(Action::Execute(&x.id)))
            .await
            .unwrap()
            .1,
        Some(json!(3))
    );
    t.rollback().await.unwrap();
    complete(&pool, &lease).await.unwrap();
    assert!(!submit(&pool, "k", b"a").await.unwrap().fresh);
    let mut t = begin(&pool, "a").await.unwrap();
    let job = get_job(&mut t, &grant(Action::Release(&x.id)), &x.id)
        .await
        .unwrap();
    assert_eq!(job["result"]["complete"], false);
    assert_eq!(job["result"]["gaps"], json!(["page 8"]));
    assert!(get_job(&mut t, &grant(Action::Poll(&x.id)), &x.id)
        .await
        .unwrap()
        .get("result")
        .is_none());
    t.commit().await.unwrap();
    let rows = || grant(Action::Rows("d"));
    let first = page(&pool, rows(), None).await.unwrap();
    let token = first["next_cursor"].as_str().unwrap();
    for g in [
        Grant {
            tenant: "b",
            ..rows()
        },
        Grant {
            actor: "v",
            ..rows()
        },
        Grant {
            generation: "2",
            ..rows()
        },
    ] {
        assert_eq!(page(&pool, g, Some(token)).await, Err(Error::Expired));
    }
    assert_eq!(
        page(&pool, rows(), Some(&format!("{token}x"))).await,
        Err(Error::Expired)
    );
    submit(&pool, "next", b"x").await.unwrap();
    let next = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    next.finish(
        &mut t,
        &grant(Action::Execute(&next.id)),
        Ok(Success {
            dataset: Some(("d".into(), vec![])),
            ..result()
        }),
    )
    .await
    .unwrap();
    t.commit().await.unwrap();
    assert_eq!(page(&pool, rows(), None).await.unwrap()["items"], json!([]));
    let mut p = first.clone();
    let mut seen = vec![];
    loop {
        for item in p["items"].as_array().unwrap() {
            assert_eq!(item["evidence_id"], "e");
            seen.push(item["n"].as_i64().unwrap())
        }
        let Some(c) = p["next_cursor"].as_str() else {
            break;
        };
        p = page(&pool, rows(), Some(c)).await.unwrap();
    }
    assert_eq!(seen, (0..7).collect::<Vec<_>>());
    sqlx::query("UPDATE fj_pages SET expires=now()")
        .execute(&admin)
        .await
        .unwrap();
    assert_eq!(page(&pool, rows(), Some(token)).await, Err(Error::Expired));

    let a = submit(&pool, "race", b"").await.unwrap();
    submit(&pool, "fail", b"").await.unwrap();
    let (l, r) = tokio::join!(claim(&pool, "a", 1, 60), claim(&pool, "a", 1, 60));
    let (l, r) = (l.unwrap(), r.unwrap());
    assert_ne!(l.is_some(), r.is_some());
    let l = l.or(r).unwrap();
    assert_eq!(l.id, a.id);
    let mut t = begin(&pool, "a").await.unwrap();
    let cancelled = cancel(&mut t, &grant(Action::Cancel(&a.id)), &a.id, "c", b"")
        .await
        .unwrap();
    assert_eq!(cancelled["state"], "cancelled");
    let (published, commit) = tokio::join!(complete(&pool, &l), t.commit());
    commit.unwrap();
    assert_eq!(published, Err(Error::LostLease));
    let l = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    l.finish(
        &mut t,
        &grant(Action::Execute(&l.id)),
        Err(Failure {
            code: "INTERNAL".into(),
            request_id: "r".into(),
            retryable: false,
        }),
    )
    .await
    .unwrap();
    t.commit().await.unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    let failed = cancel(&mut t, &grant(Action::Cancel(&l.id)), &l.id, "c", b"")
        .await
        .unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error"]["request_id"], "r");
    assert!(failed.get("result").is_none());
    t.commit().await.unwrap();
    submit(&pool, "publish", b"").await.unwrap();
    let l = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    l.finish(&mut t, &grant(Action::Execute(&l.id)), Ok(result()))
        .await
        .unwrap();
    let mut competing = begin(&pool, "a").await.unwrap();
    let cancel_grant = grant(Action::Cancel(&l.id));
    let (late, commit) = tokio::join!(
        cancel(&mut competing, &cancel_grant, &l.id, "late", b""),
        t.commit()
    );
    commit.unwrap();
    assert_eq!(late.unwrap()["state"], "succeeded");
    competing.commit().await.unwrap();
    submit(&pool, "revoked", b"").await.unwrap();
    let l = claim(&pool, "a", 1, 60).await.unwrap().unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    assert_eq!(
        l.lock(
            &mut t,
            &Grant {
                generation: "2",
                ..grant(Action::Execute(&l.id))
            }
        )
        .await,
        Err(Error::Forbidden)
    );
    t.rollback().await.unwrap();
    let mut t = begin(&pool, "a").await.unwrap();
    l.revoked(&mut t).await.unwrap();
    t.commit().await.unwrap();
    assert_eq!(complete(&pool, &l).await, Err(Error::LostLease));
}
