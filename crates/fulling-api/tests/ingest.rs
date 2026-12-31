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
    let call = |token: &str, op: &str, id: &str| {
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
            .json(&json!({"name":key,"connection_id":"crm","schema":"public","table":"customers"}))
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
        let mut b=format!("--boundary\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\n{key}.pdf\r\n--boundary\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.pdf\"\r\nContent-Type: application/pdf\r\n\r\n").into_bytes();
        b.extend_from_slice(bytes);
        b.extend_from_slice(b"\r\n--boundary--\r\n");
        call(writer, "uploadDocument", "")
            .header("Idempotency-Key", k)
            .header("Content-Type", "multipart/form-data; boundary=boundary")
            .body(b)
    };
    expect(upload(b"bad", "bad"), 400).await;
    expect(upload(&vec![0; fulling_ingest::LIMIT + 1], "large"), 400).await;
    let pdf = document();
    let j = expect(upload(&pdf, &key), 202).await;
    assert_eq!(j["id"], expect(upload(&pdf, &key), 202).await["id"]);
    expect(upload(b"%PDF-1.4 fake %%EOF", &key), 409).await;
    let doc = wait(j).await;
    assert_eq!(doc["state"], "succeeded", "{doc}");
    let pool = sqlx::PgPool::connect(&env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    fulling_api::check_runtime(&pool).await.unwrap();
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
    let owner = sqlx::PgPool::connect_with(
        sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .port(55211)
            .database("postgres")
            .username("owner"),
    )
    .await
    .unwrap();
    let admin = fulling_auth::Auth::new(owner, "local-test", "local-api").unwrap();
    admin
        .revoke("tenant_a", who.credential(), Uuid::new_v4())
        .await
        .unwrap();
    expect(call(writer, "getResource", rid), 401).await;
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
