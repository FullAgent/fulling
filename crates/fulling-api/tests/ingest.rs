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
    let base = Url::parse(&env::var("FULLING_PUBLIC_BASE_URL").unwrap()).unwrap();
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
    let ops = expect(client.get(next(1)).bearer_auth(writer), 200).await;
    let low = expect(client.get(next(1)).bearer_auth(reader), 200).await;
    let mvp = env::var("FULLING_API_PROFILE").as_deref() == Ok("mvp");
    if !mvp {
        for op in ["createWorkflow", "createDashboard", "patchDashboard"] {
            assert!(ops["operations"].as_array().unwrap().contains(&json!(op)));
            assert!(!low["operations"].as_array().unwrap().contains(&json!(op)));
        }
    }
    let manager = vars["tenant_a_manager"];
    let human = expect(client.get(next(0)).bearer_auth(manager), 200).await;
    let call = |token: &str, op: &str, id: &str| {
        let spec = if matches!(op, "approvePlan" | "removeWorkflow") {
            &human
        } else {
            &spec
        };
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
    let named = |name: &str, bytes: &[u8], k: &str| {
        let mut b=format!("--boundary\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{name}\r\n--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.pdf\"\r\nContent-Type: application/pdf\r\n\r\n").into_bytes();
        b.extend_from_slice(bytes);
        b.extend_from_slice(b"\r\n--boundary--\r\n");
        call(writer, "uploadDocument", "")
            .header("Idempotency-Key", k)
            .header("Content-Type", "multipart/form-data; boundary=boundary")
            .body(b)
    };
    let upload = |bytes: &[u8], k: &str| named("renewal.pdf", bytes, k);
    if mvp {
        let allowed = [
            "getEntry",
            "getCapabilities",
            "getOpenAPI",
            "uploadDocument",
            "getJob",
            "search",
            "getEvidence",
        ];
        fn check_refs(node: &Value, root: &Value) {
            if let Some(reference) = node["$ref"].as_str() {
                assert!(
                    root.pointer(reference.strip_prefix('#').unwrap()).is_some(),
                    "{reference}"
                );
            }
            match node {
                Value::Object(obj) => obj.values().for_each(|v| check_refs(v, root)),
                Value::Array(items) => items.iter().for_each(|v| check_refs(v, root)),
                _ => (),
            }
        }
        check_refs(&spec, &spec);
        let advertised = ops["operations"].as_array().unwrap();
        assert_eq!(advertised.len(), allowed.len());
        for name in allowed {
            assert!(advertised.contains(&json!(name)));
        }
        assert!(
            !low["operations"]
                .as_array()
                .unwrap()
                .contains(&json!("uploadDocument"))
        );
        let contract: Value =
            serde_json::from_str(include_str!("../../../docs/openapi.json")).unwrap();
        for (path, methods) in contract["paths"].as_object().unwrap() {
            for (method, v) in methods.as_object().unwrap() {
                let op = v["operationId"].as_str().unwrap();
                if allowed.contains(&op) {
                    assert_eq!(spec["paths"][path][method]["operationId"], op);
                    continue;
                }
                assert!(!spec.to_string().contains(op), "{op}");
                let url = format!(
                    "{}{}",
                    base,
                    path.trim_start_matches('/').replace("{id}", "fixture")
                );
                let request = client
                    .request(method.to_uppercase().parse().unwrap(), url)
                    .bearer_auth(writer);
                expect(request, 404).await;
            }
        }
        assert_eq!(spec["x-navigation"]["steps"][3][1], "getEvidence");
        let pdf = document();
        let j = expect(upload(&pdf, &key), 202).await;
        assert_eq!(j["id"], expect(upload(&pdf, &key), 202).await["id"]);
        let doc = wait(j).await;
        assert_eq!(doc["state"], "succeeded");
        assert_eq!(doc["result"]["complete"], false);
        let search = |token: &str| {
            call(token, "search", "")
                .json(&json!({"query":"Synthetic","resource_ids":[doc["resource_id"]]}))
        };
        let hits = expect(search(writer), 200).await;
        let ev = hits["items"][0]["evidence_id"].as_str().unwrap();
        assert_eq!(
            expect(call(writer, "getEvidence", ev), 200).await["locator"]["page"],
            1
        );
        assert_eq!(expect(search(reader), 200).await["items"], json!([]));
        expect(call(other, "getEvidence", ev), 404).await;
        let owner = sqlx::PgPool::connect_with(
            sqlx::postgres::PgConnectOptions::new()
                .socket(&socket)
                .port(55228)
                .username("owner")
                .database("postgres"),
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SHOW listen_addresses")
                .fetch_one(&owner)
                .await
                .unwrap(),
            ""
        );
        let admin = fulling_auth::Auth::new(owner.clone(), "local-test", "local-api").unwrap();
        let set = |enabled| admin.future_documents("tenant_a", "writer", "default", enabled);
        let query = |token: &str, id: &Value| {
            call(token, "search", "").json(&json!({"query":"Synthetic","resource_ids":[id]}))
        };
        let mut created: Vec<(String, Value, String)> = vec![];
        let existing = format!("{}.pdf", Uuid::new_v4());
        for i in 0..5 {
            if i == 1 {
                set(true).await.unwrap();
            }
            let name = match i {
                0 | 1 => existing.clone(),
                4 => created[0].0.clone(),
                _ => format!("{}.pdf", Uuid::new_v4()),
            };
            let k = Uuid::new_v4().to_string();
            let job = expect(named(&name, &pdf, &k), 202).await;
            assert_eq!(job["id"], expect(named(&name, &pdf, &k), 202).await["id"]);
            let published = wait(job).await;
            assert_eq!(published["state"], "succeeded");
            let id = &published["resource_id"];
            let hits = expect(query(writer, id), 200).await;
            if matches!(i, 0 | 1 | 4) {
                assert_eq!(hits["items"], json!([]));
                if i == 4 {
                    assert_eq!(id, &created[0].1);
                }
                continue;
            }
            let evidence = hits["items"][0]["evidence_id"].as_str().unwrap();
            assert_eq!(
                expect(call(writer, "getEvidence", evidence), 200).await["locator"]["page"],
                1
            );
            assert_eq!(expect(query(reader, id), 200).await["items"], json!([]));
            expect(call(other, "getEvidence", evidence), 404).await;
            created.push((name, id.clone(), evidence.to_owned()));
        }
        let (_, id, evidence) = &created[1];
        set(false).await.unwrap();
        expect(call(writer, "getEvidence", evidence), 404).await;
        assert_eq!(
            expect(search(writer), 200).await["items"][0]["evidence_id"],
            ev
        );
        set(true).await.unwrap();
        assert_eq!(expect(query(writer, id), 200).await["items"], json!([]));
        let third = format!("{}.pdf", Uuid::new_v4());
        let job = wait(expect(named(&third, &pdf, &third), 202).await).await;
        let resource = &job["resource_id"];
        let hits = expect(query(writer, resource), 200).await;
        let denied = hits["items"][0]["evidence_id"].as_str().unwrap();
        admin
            .seed(
                "tenant_a",
                &fulling_auth::Policy {
                    principal_id: "writer".into(),
                    resource_id: resource.as_str().unwrap().into(),
                    action: fulling_auth::Action::Read,
                    effect: fulling_auth::Effect::Deny,
                    columns: None,
                    predicate: None,
                    expires_at: None,
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            expect(query(writer, resource), 200).await["items"],
            json!([])
        );
        expect(call(writer, "getEvidence", denied), 404).await;
        let counts:(i64,i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM auth_original_version),
            (SELECT count(*) FROM auth_audit WHERE operation='FutureGrant' AND octet_length(resource_hash)=32),
            (SELECT count(*) FROM auth_audit WHERE operation='FutureRevoke'), (SELECT count(*) FROM auth_audit WHERE operation='RecordOrigin' AND octet_length(resource_hash)=32)").fetch_one(&owner).await.unwrap();
        assert_eq!(counts, (3, 2, 1, 3));
        return;
    }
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
    let owner = sqlx::PgPool::connect_with(
        sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .port(55228)
            .database("postgres")
            .username("owner"),
    )
    .await
    .unwrap();
    if base.port() == Some(18529) {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:19229")
            .await
            .unwrap();
        let mock = tokio::spawn(async move {
            let handler = move |headers: axum::http::HeaderMap,
                                axum::Json(v): axum::Json<Value>| {
                let n = count.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(headers["authorization"], "Bearer synthetic-only");
                    assert_eq!(v["model"], "qwen-flash");
                    assert!(!v.to_string().contains("Synthetic"));
                    assert_eq!(
                        v["messages"][1]["content"],
                        if n == 1 {
                            "请按地区和币种汇总下季度合同金额"
                        } else {
                            "帮我列出合同到期日期从晚到早"
                        }
                    );
                    let payload = match n {
                        0 => json!({"op":"latest_first"}),
                        1 => json!({"op":"regional_total"}),
                        2 => {
                            json!({"op":"latest_first","sql":"secret_marker","url":"https://invalid","resource_ids":["foreign"],"purpose":"write"})
                        }
                        3 => {
                            return (
                                axum::http::StatusCode::TOO_MANY_REQUESTS,
                                axum::Json(Value::Null),
                            );
                        }
                        _ => {
                            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                            Value::Null
                        }
                    };
                    (
                        axum::http::StatusCode::OK,
                        axum::Json(
                            json!({"choices":[{"finish_reason":"stop","message":{"content":payload.to_string()}}],"usage":{"total_tokens":42}}),
                        ),
                    )
                }
            };
            let app =
                axum::Router::new().route("/v1/chat/completions", axum::routing::post(handler));
            axum::serve(listener, app).await.unwrap()
        });
        let cost = vars["tenant_a_cost"];
        assert!(
            expect(client.get(next(1)).bearer_auth(cost), 200).await["operations"]
                .as_array()
                .unwrap()
                .contains(&json!("approvePlan"))
        );
        expect(
            post(
                writer,
                "createPlan",
                "",
                json!({"intent":"合同 1234","resource_ids":[did]}),
            ),
            400,
        )
        .await;
        expect(
            post(
                writer,
                "createPlan",
                "",
                json!({"intent":"列出合同","model":"override","resource_ids":[did]}),
            ),
            400,
        )
        .await;
        expect(
            post(
                other,
                "createPlan",
                "",
                json!({"intent":"列出合同","resource_ids":[did]}),
            ),
            403,
        )
        .await;
        for i in [0, 1, 2, 3, 4, 5, 6, 7] {
            let mut b = if i == 1 {
                json!({"intent":"请按地区和币种汇总下季度合同金额","resource_ids":[did,rid]})
            } else {
                json!({"intent":"帮我列出合同到期日期从晚到早","resource_ids":[did]})
            };
            let draft = expect(post(writer, "createPlan", "", b.clone()), 201).await;
            assert_eq!(draft["approval_status"], "pending");
            let mut ticket = json!({"plan_id":draft["id"],"digest":draft["digest"]});
            b["inference"] = ticket.clone();
            expect(post(writer, "createPlan", "", b.clone()), 403).await;
            expect(post(manager, "approvePlan", "", ticket.clone()), 400).await;
            assert_eq!(calls.load(Ordering::SeqCst), i.min(5));
            expect(post(cost, "approvePlan", "", ticket.clone()), 201).await;
            ticket["approval_id"] = expect(
                call(writer, "getPlan", draft["id"].as_str().unwrap()),
                200,
            )
            .await["approval_id"]
                .clone();
            expect(post(writer, "runPlan", "", ticket.clone()), 403).await;
            b["inference"] = ticket;
            if i == 0 {
                let mut changed = b.clone();
                changed["intent"] = json!("查看合同");
                expect(post(writer, "createPlan", "", changed), 403).await;
                assert_eq!(calls.load(Ordering::SeqCst), 0);
            }
            if i >= 6 {
                let mut seed = fulling_jobs::begin(&owner, "tenant_a").await.unwrap();
                if i == 6 {
                    sqlx::query("UPDATE fp_plans SET body=jsonb_set(body,'{approvals,Cost,expires}',to_jsonb(now()-interval '1 hour')) WHERE tenant='tenant_a' AND id=$1").bind(draft["id"].as_str().unwrap()).execute(&mut *seed).await.unwrap();
                } else {
                    sqlx::query("DELETE FROM fp_people WHERE tenant='tenant_a' AND credential IN (SELECT credential FROM auth_chain WHERE tenant_id='tenant_a' AND principal_id='cost')").execute(&mut *seed).await.unwrap();
                }
                seed.commit().await.unwrap();
                let denial = expect(
                    post(writer, "createPlan", "", b),
                    if i == 6 { 409 } else { 403 },
                )
                .await;
                assert_eq!(
                    denial["code"],
                    if i == 6 { "PLAN_STALE" } else { "FORBIDDEN" }
                );
            } else if i < 2 {
                let submit = || expect(post(writer, "createPlan", "", b.clone()), 201);
                let (plan, again) = tokio::join!(submit(), submit());
                assert_eq!(plan, again);
                let j = wait(
                    expect(
                        post(
                            writer,
                            "runPlan",
                            "",
                            json!({"plan_id":plan["id"],"digest":plan["digest"]}),
                        ),
                        202,
                    )
                    .await,
                )
                .await;
                let rows = expect(
                    call(
                        writer,
                        "listRows",
                        j["result"]["dataset_id"].as_str().unwrap(),
                    ),
                    200,
                )
                .await;
                assert!(!rows["items"].as_array().unwrap().is_empty());
                if i == 1 {
                    assert_eq!(rows["items"][0]["amount"], "123.45");
                    assert_eq!(rows["items"][0]["evidence"][0]["customer_evidence_id"], ev);
                } else {
                    assert_eq!(rows["items"][0]["expires_on"], json!(date));
                    expect(
                        call(
                            writer,
                            "getEvidence",
                            rows["items"][0]["evidence_id"].as_str().unwrap(),
                        ),
                        200,
                    )
                    .await;
                }
            } else {
                let err = expect(
                    post(writer, "createPlan", "", b.clone()),
                    if i == 5 { 403 } else { 503 },
                )
                .await;
                assert!(!err.to_string().contains("secret_marker"));
                if i == 2 {
                    expect(post(writer, "createPlan", "", b.clone()), 409).await;
                }
                if i == 5 {
                    assert_eq!(err["code"], "BUDGET_EXCEEDED");
                }
            }
            assert_eq!(calls.load(Ordering::SeqCst), (i + 1).min(5));
        }
        mock.abort();
        let runtime = sqlx::PgPool::connect(&env::var("DATABASE_URL").unwrap())
            .await
            .unwrap();
        let mut audit = fulling_jobs::begin(&runtime, "tenant_a").await.unwrap();
        let states: Vec<String> =
            sqlx::query_scalar("SELECT status FROM fp_calls WHERE units=2048 ORDER BY created_at")
                .fetch_all(&mut *audit)
                .await
                .unwrap();
        assert_eq!(
            states,
            ["validated", "validated", "invalid", "limited", "timeout"]
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM fp_calls WHERE tokens=42")
                .fetch_one(&mut *audit)
                .await
                .unwrap(),
            2
        );
        audit.commit().await.unwrap();
        let mut foreign = fulling_jobs::begin(&runtime, "tenant_b").await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM fp_calls")
                .fetch_one(&mut *foreign)
                .await
                .unwrap(),
            0
        );
    } else {
        let error = expect(
            post(
                writer,
                "createPlan",
                "",
                json!({"intent":"列出合同到期日期","resource_ids":[did]}),
            ),
            503,
        )
        .await;
        assert!(error.to_string().contains("INFERENCE_UNAVAILABLE"));
    }
    let schedule = expect(
        post(
            writer,
            "createPlan",
            "",
            json!({"intent":"schedule * * * * * UTC","resource_ids":[did,rid]}),
        ),
        201,
    )
    .await;
    let plan_id = schedule["id"].as_str().unwrap();
    let saved = schedule["steps"].as_array().unwrap().last().unwrap()["dataset_id"]
        .as_str()
        .unwrap();
    let mut rule = json!({"plan_id":plan_id,"digest":schedule["digest"]});
    expect(post(writer, "approvePlan", "", rule.clone()), 403).await;
    expect(post(manager, "approvePlan", "", rule.clone()), 201).await;
    rule["approval_id"] =
        expect(call(writer, "getPlan", plan_id), 200).await["approval_id"].clone();
    rule["name"] = json!("Weekly");
    rule["cron"] = json!("0 * * * *");
    rule["timezone"] = json!("UTC");
    expect(post(writer, "createWorkflow", "", rule.clone()), 403).await;
    rule["cron"] = json!("* * * * *");
    let submit = || {
        call(writer, "createWorkflow", "")
            .header("Idempotency-Key", "workflow")
            .json(&rule)
    };
    let (f, g) = tokio::join!(expect(submit(), 201), expect(submit(), 201));
    assert_eq!(f, g);
    let flow = f["id"].as_str().unwrap();
    assert_eq!(
        expect(post(writer, "createWorkflow", "", rule.clone()), 409).await["code"],
        "PLAN_STALE"
    );
    for _ in 0..30 {
        if call(writer, "listRows", saved)
            .send()
            .await
            .unwrap()
            .status()
            == 200
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(
        expect(call(writer, "listRows", saved), 200).await["items"][0]["amount"],
        "123.45"
    );
    let board=expect(post(writer,"createDashboard","",json!({"name":"Renewals","dataset_id":saved,"source_process_id":flow,"widgets":[{"id":"sum","type":"metric","fields":["amount"]}]})),201).await;
    let bid = board["id"].as_str().unwrap();
    expect(call(manager, "getDashboard", bid), 200).await;
    expect(call(manager, "listRows", saved), 200).await;
    expect(call(reader, "getDashboard", bid), 403).await;
    expect(call(other, "getDashboard", bid), 403).await;
    expect(call(reader, "listRows", saved), 403).await;
    let edit = |name: &str| {
        post(
            writer,
            "patchDashboard",
            bid,
            json!({"base_revision":1,"ops":[{"op":"rename","name":name}]}),
        )
    };
    let (a, b) = tokio::join!(edit("a").send(), edit("b").send());
    let mut statuses = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    assert_eq!(
        expect(edit("stale"), 409).await["code"],
        "REVISION_CONFLICT"
    );
    assert_eq!(
        expect(call(writer, "getDashboard", bid), 200).await["revision"],
        2
    );
    let pool = sqlx::PgPool::connect(&env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    fulling_api::check_runtime(&pool).await.unwrap();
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
    // Two approved gateway plans each publish one additional read-only row.
    let extra = if base.port() == Some(18529) { 2 } else { 0 };
    assert_eq!(
        before,
        json!([
            3 + extra,
            5 + extra,
            1,
            3 + extra,
            7 + extra,
            2,
            "west",
            null
        ])
    );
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
    let svc = fulling_plans::Service {
        auth: &auth,
        request: Uuid::new_v4(),
    };
    // Simulate recovery on the same slot and ensure a second consumer skips the lock.
    use sqlx::Acquire;
    sqlx::query("UPDATE fp_flows SET due=latest-interval '1 day' WHERE id=$1")
        .bind(flow)
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut attempt = tx.begin().await.unwrap();
    let first = svc.claim(&mut attempt, "tenant_a").await.unwrap().unwrap();
    let mut concurrent = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    assert!(
        svc.claim(&mut concurrent, "tenant_a")
            .await
            .unwrap()
            .is_none()
    );
    concurrent.rollback().await.unwrap();
    attempt.rollback().await.unwrap();
    let mut retry = svc.claim(&mut tx, "tenant_a").await.unwrap().unwrap();
    assert_eq!(retry.slot, first.slot);
    let mut empty = tx.begin().await.unwrap();
    sqlx::query(
        "UPDATE fp_sources SET snapshot=jsonb_set(snapshot,'{contracts}','[]') WHERE resources=$1",
    )
    .bind(retry.resources().as_slice())
    .execute(&mut *empty)
    .await
    .unwrap();
    assert_eq!(
        svc.refresh(&mut empty, &who, &mut retry).await,
        Err(fulling_plans::Error::Unresolved)
    );
    empty.rollback().await.unwrap();
    retry.fail(&mut tx, "tenant_a", false).await.unwrap();
    sqlx::query("UPDATE fp_flows SET due=latest-interval '1 day' WHERE id=$1")
        .bind(flow)
        .execute(&mut *tx)
        .await
        .unwrap();
    assert!(svc.claim(&mut tx, "tenant_a").await.unwrap().is_none());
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
    expect(call(manager, "listRows", saved), 200).await;
    let objects =
        std::path::PathBuf::from(env::var("FULLING_TEST_OBJECTS").unwrap()).join("tenants");
    fs::rename(&objects, objects.with_extension("held")).unwrap();
    fs::write(&objects, b"blocked").unwrap();
    let failed = wait(expect(upload(&pdf, &Uuid::new_v4().to_string()), 202).await).await;
    fs::remove_file(&objects).unwrap();
    fs::rename(objects.with_extension("held"), objects).unwrap();
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error"]["retryable"], true);
    // Advance the synthetic upstream watermark. Re-import via the normal
    // HTTPS job path, then advance only the fixture's due clock.
    for (region, expected) in [("east", "east"), ("", "east")] {
        let mut seed = fulling_jobs::begin(&owner, "tenant_a").await.unwrap();
        let records = if region.is_empty() {
            json!([{"id":"a","customer_id":"c1","region":"north"}])
        } else {
            json!([{"id":"a","customer_id":"c1","region":"north"},{"id":"b","customer_id":"c2","region":region}])
        };
        sqlx::query(
            "UPDATE fi_sources SET watermark=watermark+1,records=$1 WHERE tenant='tenant_a'",
        )
        .bind(records)
        .execute(&mut *seed)
        .await
        .unwrap();
        seed.commit().await.unwrap();
        assert_eq!(
            wait(expect(table(&Uuid::new_v4().to_string()), 202).await).await["state"],
            "succeeded"
        );
        let mut advance = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
        let slot: chrono::DateTime<Utc> = sqlx::query_scalar(
            "UPDATE fp_flows SET due=clock_timestamp() WHERE id=$1 RETURNING due",
        )
        .bind(flow)
        .fetch_one(&mut *advance)
        .await
        .unwrap();
        advance.commit().await.unwrap();
        let mut published = None;
        for _ in 0..50 {
            let mut check = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
            published = sqlx::query_scalar::<_, bool>(
                "SELECT rows IS NOT NULL FROM fp_batches WHERE id=$1 AND slot=$2",
            )
            .bind(flow)
            .bind(slot)
            .fetch_optional(&mut *check)
            .await
            .unwrap();
            check.commit().await.unwrap();
            if published.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(published, Some(!region.is_empty()));
        assert_eq!(
            expect(call(manager, "listRows", saved), 200).await["items"][0]["region"],
            expected
        );
    }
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
    expect(call(manager, "listRows", saved), 403).await;
    let mut trigger = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
    sqlx::query("UPDATE fp_flows SET due=latest-interval '2 days' WHERE id=$1")
        .bind(flow)
        .execute(&mut *trigger)
        .await
        .unwrap();
    trigger.commit().await.unwrap();
    let mut paused = false;
    for _ in 0..50 {
        let mut check = fulling_jobs::begin(&pool, "tenant_a").await.unwrap();
        paused = sqlx::query_scalar("SELECT state='paused' FROM fp_flows WHERE id=$1")
            .bind(flow)
            .fetch_one(&mut *check)
            .await
            .unwrap();
        check.commit().await.unwrap();
        if paused {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(paused);
    expect(
        call(manager, "removeWorkflow", flow).header("Idempotency-Key", "stop"),
        204,
    )
    .await;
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
