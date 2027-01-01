#![cfg(feature = "offline")]
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};
use std::{collections::HashMap, env, fs};
use uuid::Uuid;

async fn expect(req: RequestBuilder, status: u16) -> Value {
    let r = req.send().await.unwrap();
    assert_eq!(r.status(), status);
    let id = r.headers()["x-request-id"].to_str().unwrap().to_owned();
    if status == 204 {
        return Value::Null;
    }
    let body: Value = r.json().await.unwrap();
    if status >= 400 {
        assert_eq!(body["request_id"], id);
        for name in ["result", "items", "matched", "evidence_id", "next_cursor"] {
            assert!(body.get(name).is_none())
        }
    }
    body
}

#[tokio::test]
#[ignore = "Requires a fresh offline example and live TLS server"]
async fn ingestion() {
    let base = Url::parse("https://127.0.0.1:18411/api/v1/").unwrap();
    let socket = env::var("FULLING_TEST_SOCKET").unwrap();
    let data = fs::read_to_string(format!("{socket}/fixtures")).unwrap();
    let vars: HashMap<_, _> = data.lines().map(|s| s.split_once('=').unwrap()).collect();
    let ca = fs::read(env::var("SSL_CERT_FILE").unwrap()).unwrap();
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
        .build()
        .unwrap();
    let entry = expect(client.get(base.clone()), 200).await;
    let next = |i: usize| {
        let url = base
            .join(entry["next"][i]["href"].as_str().unwrap())
            .unwrap();
        assert!(url.as_str().starts_with(base.as_str()));
        url
    };
    let reader = vars["tenant_a_reader"];
    let other = vars["tenant_b_reader"];
    let writer = vars["tenant_a_writer"];
    let spec = expect(client.get(next(0)).bearer_auth(writer), 200).await;
    let manager = vars["tenant_a_manager"];
    let human = expect(client.get(next(0)).bearer_auth(manager), 200).await;
    let call = |token: &str, op: &str, id: &str| {
        let spec = if op == "approvePlan" { &human } else { &spec };
        for (path, methods) in spec["paths"].as_object().unwrap() {
            for (method, v) in methods.as_object().unwrap() {
                if v["operationId"] == op {
                    let url = format!(
                        "{}{}",
                        spec["servers"][0]["url"].as_str().unwrap(),
                        path.replace("{id}", id)
                    );
                    assert!(url.starts_with(base.as_str()));
                    return client
                        .request(method.to_uppercase().parse().unwrap(), url)
                        .bearer_auth(token);
                }
            }
        }
        panic!("missing operation {op}")
    };
    let wait = |job: Value| async move {
        let id = job["id"].as_str().unwrap();
        for _ in 0..100 {
            let v = expect(call(writer, "getJob", id), 200).await;
            if !matches!(v["state"].as_str(), Some("running" | "queued")) {
                return v;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
        panic!("job timeout")
    };
    let key = Uuid::new_v4().to_string();
    let table = |k: &str| {
        call(writer, "registerTable", "")
            .header("Idempotency-Key", k)
            .json(&json!({"name":"customers","connection_id":"crm","schema":"public","table":"customers"}))
    };
    let job = expect(table(&key), 202).await;
    assert_eq!(job["id"], expect(table(&key), 202).await["id"]);
    let v = wait(job).await;
    assert_eq!(v["state"], "succeeded");
    assert_eq!(v["result"]["review"], 1);
    let rid = v["resource_id"].as_str().unwrap();
    expect(call(other, "getResource", rid), 404).await;
    let pending = expect(
        call(writer, "listReviews", "").query(&[("resource_id", rid), ("status", "pending")]),
        200,
    )
    .await;
    let review = pending["items"][0]["id"].as_str().unwrap();
    let resolve = |t: &str, k: &str| {
        call(t, "resolveReview", review)
            .header("Idempotency-Key", k)
            .json(&json!({"reason":"verified","override_value":{"region":"west"}}))
    };
    expect(resolve(reader, "deny"), 403).await;
    expect(resolve(writer, "one"), 200).await;
    expect(resolve(writer, "one"), 200).await;
    expect(resolve(writer, "two"), 409).await;
    assert_eq!(
        expect(call(writer, "getResource", rid), 200).await["version"],
        2
    );
    let refreshed = wait(expect(table(&Uuid::new_v4().to_string()), 202).await).await;
    assert_eq!(refreshed["result"]["complete"], true);
    let upload = |bytes: &[u8], k: &str| {
        let mut b=b"--boundary\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nrenewal.pdf\r\n--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.pdf\"\r\nContent-Type: application/pdf\r\n\r\n".to_vec();
        b.extend_from_slice(bytes);
        b.extend_from_slice(b"\r\n--boundary--\r\n");
        call(writer, "uploadDocument", "")
            .header("Idempotency-Key", k)
            .header("Content-Type", "multipart/form-data; boundary=boundary")
            .body(b)
    };
    expect(upload(b"bad", "bad"), 400).await;
    expect(upload(&vec![0; fulling_ingest::LIMIT + 1], "large"), 413).await;
    let pdf = document();
    let j = expect(upload(&pdf, &key), 202).await;
    assert_eq!(j["id"], expect(upload(&pdf, &key), 202).await["id"]);
    expect(upload(b"%PDF-1.4 fake %%EOF", &key), 409).await;
    let doc = wait(j).await;
    assert_eq!(doc["state"], "succeeded", "{doc}");
    let did = doc["resource_id"].as_str().unwrap();
    let search = |t: &str, r: &str, q: &str| {
        call(t, "search", "").json(&json!({"query":q,"resource_ids":[r]}))
    };
    assert_eq!(
        expect(search(reader, did, "Synthetic"), 200).await["items"],
        json!([])
    );
    let results = expect(search(writer, did, "Synthetic"), 200).await;
    let old = results["items"][0]["evidence_id"].as_str().unwrap();
    assert_eq!(
        expect(call(writer, "getEvidence", old), 200).await["locator"]["page"],
        1
    );
    expect(call(other, "getEvidence", old), 404).await;
    let task = expect(
        call(writer, "listReviews", "").query(&[("resource_id", did), ("status", "pending")]),
        200,
    )
    .await;
    let task_id = task["items"][0]["id"].as_str().unwrap();
    use chrono::{Datelike, Months, NaiveDate, Utc};
    let now = Utc::now().date_naive();
    let date = NaiveDate::from_ymd_opt(now.year(), 1 + 3 * (now.month0() / 3), 1).unwrap()
        + Months::new(3);
    let post = |t: &str, op: &str, id: &str, b: Value| {
        call(t, op, id)
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .json(&b)
    };
    expect(post(writer,"resolveReview",task_id,json!({"reason":"verified","override_value":{"id":"Synthetic","customer_id":"c2","expires_on":date,"currency":"USD","cents":12345}})),200).await;
    expect(call(writer, "getEvidence", old), 404).await;
    let hits = expect(search(writer, rid, "west"), 200).await;
    let ev = hits["items"][0]["evidence_id"].as_str().unwrap();
    assert_eq!(
        expect(call(writer, "getEvidence", ev), 200).await["locator"]["row_id"],
        "2"
    );
    let expiry = expect(
        post(
            writer,
            "createPlan",
            "",
            json!({"intent":fulling_plans::EXPIRY,"resource_ids":[did]}),
        ),
        201,
    )
    .await;
    let listed = wait(
        expect(
            post(
                writer,
                "runPlan",
                "",
                json!({"plan_id":expiry["id"],"digest":expiry["digest"]}),
            ),
            202,
        )
        .await,
    )
    .await;
    let dates = expect(
        call(
            writer,
            "listRows",
            listed["result"]["dataset_id"].as_str().unwrap(),
        ),
        200,
    )
    .await;
    assert_eq!(dates["items"][0]["expires_on"], json!(date));
    let pool = sqlx::PgPool::connect(&env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    fulling_api::check_runtime(&pool).await.unwrap();
    let owner = sqlx::PgPool::connect_with(
        sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .port(55211)
            .database("postgres")
            .username("owner"),
    )
    .await
    .unwrap();
    let mut runs = vec![];
    for _ in 0..3 {
        let plan = expect(
            post(
                writer,
                "createPlan",
                "",
                json!({"intent":fulling_plans::WRITE,"resource_ids":[did,rid]}),
            ),
            201,
        )
        .await;
        let pid = plan["id"].as_str().unwrap();
        let mut run = json!({"plan_id":pid,"digest":plan["digest"]});
        expect(post(writer, "runPlan", "", run.clone()), 403).await;
        expect(post(writer, "approvePlan", "", run.clone()), 403).await;
        expect(call(manager, "getPlan", pid), 200).await;
        expect(post(manager, "approvePlan", "", run.clone()), 201).await;
        run["approval_id"] = expect(call(writer, "getPlan", pid), 200).await["approval_id"].clone();
        runs.push(run);
    }
    let submit = |i: usize, k: &str| {
        call(writer, "runPlan", "")
            .header("Idempotency-Key", k)
            .json(&runs[i])
    };
    let mut gate = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('tenant_a',206))")
        .execute(&mut *gate)
        .await
        .unwrap();
    let (a, b) = tokio::join!(
        expect(submit(0, "race-a"), 202),
        expect(submit(1, "race-b"), 202)
    );
    gate.commit().await.unwrap();
    let (a, b) = tokio::join!(wait(a), wait(b));
    let (analysis, loser, i, key) = if a["state"] == "succeeded" {
        (a, b, 0, "race-a")
    } else {
        (b, a, 1, "race-b")
    };
    assert_eq!(analysis["state"], "succeeded");
    assert_eq!(loser["error"]["code"], "PLAN_CONFLICT");
    let inspect = || async {
        let mut tx = fulling_jobs::begin(&owner, "tenant_a").await.unwrap();
        let state: Value = sqlx::query_scalar(
            "SELECT jsonb_build_array(
            (SELECT count(*) FROM fj_jobs WHERE tenant='tenant_a' AND input->>'worker'='plans'),
            (SELECT count(*) FROM fj_requests WHERE tenant='tenant_a' AND path='/runs'),
            (SELECT count(*) FROM fp_history WHERE tenant='tenant_a'),
            (SELECT count(*) FROM fj_versions WHERE tenant='tenant_a'),
            (SELECT count(*) FROM fj_rows WHERE tenant='tenant_a'),
            (SELECT version FROM fp_targets WHERE resource=$1 AND id='Synthetic'),
            (SELECT region FROM fp_targets WHERE resource=$1 AND id='Synthetic'),
            (SELECT body->'used' FROM fp_plans WHERE id=$2))",
        )
        .bind(did)
        .bind(runs[2]["plan_id"].as_str().unwrap())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        state
    };
    let before = inspect().await;
    assert_eq!(before, json!([3, 5, 1, 3, 7, 2, "west", null]));
    let stale = expect(submit(2, "first-stale"), 409).await;
    assert_eq!(stale["code"], "CAS_CONFLICT");
    assert_eq!(stale["retryable"], false);
    assert_eq!(expect(submit(i, key), 202).await["id"], analysis["id"]);
    assert_eq!(
        expect(submit(2, key), 409).await["code"],
        "IDEMPOTENCY_CONFLICT"
    );
    assert_eq!(expect(submit(i, "other"), 409).await["code"], "PLAN_STALE");
    assert_eq!(inspect().await, before);
    let mut audit = fulling_jobs::begin(&owner, "tenant_a").await.unwrap();
    let denied:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM auth_audit WHERE request_id=$1 AND operation='Queue' AND outcome='Stale')").bind(Uuid::parse_str(stale["request_id"].as_str().unwrap()).unwrap()).fetch_one(&mut *audit).await.unwrap();
    assert!(denied);
    audit.commit().await.unwrap();
    let ds = analysis["result"]["dataset_id"].as_str().unwrap();
    let rows = expect(call(writer, "listRows", ds), 200).await;
    assert_eq!(rows["items"][0]["amount"], "123.45");
    assert_eq!(rows["items"][0]["evidence"][0]["customer_evidence_id"], ev);
    let page = rows["items"][0]["evidence_id"].as_str().unwrap();
    assert_eq!(
        expect(call(writer, "getEvidence", page), 200).await["locator"]["page"],
        1
    );
    let auth = fulling_auth::Auth::new(pool.clone(), "local-test", "local-api").unwrap();
    let who = auth
        .authenticate(&format!("Bearer {writer}"), Uuid::new_v4())
        .await
        .unwrap();
    let ctx = fulling_ingest::Context {
        auth: &auth,
        who: &who,
        request: Uuid::new_v4(),
    };
    let mut tx = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    let snap = ctx
        .snapshot(&mut tx, doc["resource_id"].as_str().unwrap(), None)
        .await
        .unwrap();
    assert!(
        snap.units[0]["text"]
            .as_str()
            .unwrap()
            .contains("Synthetic")
    );
    assert_eq!(snap.units[0]["page"], 1);
    assert_eq!(
        ctx.snapshot(&mut tx, rid, Some(1)).await.unwrap().units[1]["fields"]["region"],
        Value::Null
    );
    assert_eq!(
        ctx.snapshot(&mut tx, rid, None).await.unwrap().units[1]["fields"]["region"],
        "west"
    );
    tx.commit().await.unwrap();
    let objects =
        std::path::PathBuf::from(env::var("FULLING_TEST_OBJECTS").unwrap()).join("tenants");
    fs::rename(&objects, objects.with_extension("held")).unwrap();
    fs::write(&objects, b"blocked").unwrap();
    let failed = wait(expect(upload(&pdf, &Uuid::new_v4().to_string()), 202).await).await;
    fs::remove_file(&objects).unwrap();
    fs::rename(objects.with_extension("held"), objects).unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error"]["retryable"], true);
    // Hold the tenant claim lock until revocation commits. No queued source
    // can publish under the old identity when the worker resumes.
    let mut fence = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('tenant_a',206))")
        .execute(&mut *fence)
        .await
        .unwrap();
    let queued = expect(table("before-revoke"), 202).await;
    let admin = fulling_auth::Auth::new(owner, "local-test", "local-api").unwrap();
    admin
        .revoke("tenant_a", who.credential(), Uuid::new_v4())
        .await
        .unwrap();
    fence.commit().await.unwrap();
    let mut stopped = false;
    for _ in 0..50 {
        let mut check = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
        let (state, resource): (String, Option<String>) =
            sqlx::query_as("SELECT state,resource FROM fj_jobs WHERE tenant='tenant_a' AND id=$1")
                .bind(queued["id"].as_str().unwrap())
                .fetch_one(&mut *check)
                .await
                .unwrap();
        check.commit().await.unwrap();
        assert!(resource.is_none());
        if state == "cancelled" {
            stopped = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(stopped);
    expect(submit(i, key), 401).await;
    expect(call(writer, "getResource", rid), 401).await;
    expect(call(writer, "listRows", ds), 401).await;
    expect(call(writer, "getEvidence", page), 401).await;
    let mut tx = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    assert!(ctx.snapshot(&mut tx, rid, None).await.is_err());
}
fn document() -> Vec<u8> {
    use lopdf::{Document, Stream, dictionary};
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font =
        doc.add_object(dictionary! {"Type"=>"Font","Subtype"=>"Type1","BaseFont"=>"Helvetica"});
    let stream = doc.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 14 Tf 20 100 Td (Synthetic) Tj ET".to_vec(),
    ));
    let page=doc.add_object(dictionary!{"Type"=>"Page","Parent"=>pages,"Contents"=>stream,"MediaBox"=>vec![0.into(),0.into(),200.into(),200.into()],"Resources"=>dictionary!{"Font"=>dictionary!{"F1"=>font}}});
    doc.objects.insert(
        pages,
        dictionary! {"Type"=>"Pages","Kids"=>vec![page.into()],"Count"=>1}.into(),
    );
    let root = doc.add_object(dictionary! {"Type"=>"Catalog","Pages"=>pages});
    doc.trailer.set("Root", root);
    let mut bytes = vec![];
    doc.save_to(&mut bytes).unwrap();
    bytes
}
