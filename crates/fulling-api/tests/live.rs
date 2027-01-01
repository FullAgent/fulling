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
#[ignore = "Requires a fresh local example and live TLS server"]
async fn two_tenants() {
    let base = Url::parse("https://127.0.0.1:8443/api/v1/").unwrap();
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
    let manager = vars["tenant_a_manager"];
    let writer = vars["tenant_a_writer"];
    let caps = |t: &str| client.get(next(1)).bearer_auth(t);
    let spec = expect(client.get(next(0)).bearer_auth(manager), 200).await;
    let rc = expect(caps(reader), 200).await;
    assert_eq!(rc["workspace_id"], "tenant_a");
    assert_eq!(expect(caps(other), 200).await["workspace_id"], "tenant_b");
    assert_eq!(
        expect(caps(writer), 200).await["operations"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        !rc["operations"]
            .as_array()
            .unwrap()
            .contains(&json!("getPolicy"))
    );
    assert_eq!(
        spec["servers"][0]["url"],
        base.as_str().trim_end_matches('/')
    );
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
    let job = vars["tenant_a_published"];
    let result = expect(call(reader, "getJob", job), 200).await;
    assert_eq!(result["result"]["complete"], false);
    assert_eq!(result["result"]["matched"], 5);
    expect(call(other, "getJob", job), 404).await;
    expect(call(writer, "getJob", job), 403).await;
    let cancel =
        || call(reader, "cancelJob", vars["tenant_a_pending"]).header("Idempotency-Key", "cancel");
    for _ in 0..2 {
        assert_eq!(expect(cancel(), 202).await["state"], "cancelled")
    }
    let page = |t: &str| call(t, "listRows", "ds").query(&[("limit", "2")]);
    let first = expect(page(reader), 200).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let resume = |t: &str, c: &str| page(t).query(&[("cursor", c)]);
    expect(resume(other, cursor), 410).await;
    expect(resume(reader, "invalid"), 410).await;
    let second = expect(resume(reader, cursor), 200).await;
    let last = expect(resume(reader, second["next_cursor"].as_str().unwrap()), 200).await;
    assert_eq!(last["items"][0]["n"], 5);
    assert!(last.get("next_cursor").is_none());
    let key = Uuid::new_v4().to_string();
    let policy = |t: &str, who: &str| {
        call(t, "createPolicy", "")
            .header("Idempotency-Key", &key)
            .json(&json!({"principal_id":who,"resource_id":"ds","action":"read","effect":"deny"}))
    };
    expect(policy(reader, "reader"), 403).await;
    let grant = expect(policy(manager, "reader"), 201).await;
    let id = grant["id"].as_str().unwrap();
    assert_eq!(expect(policy(manager, "reader"), 201).await, grant);
    expect(policy(manager, "writer"), 409).await;
    assert_eq!(expect(call(manager, "getPolicy", id), 200).await, grant);
    expect(call(vars["tenant_b_manager"], "getPolicy", id), 403).await;
    expect(resume(reader, cursor), 403).await;
    expect(call(reader, "getJob", job), 403).await;
    for _ in 0..2 {
        expect(
            call(manager, "deletePolicy", id).header("Idempotency-Key", "delete"),
            204,
        )
        .await;
    }
    expect(resume(reader, cursor), 410).await;
    expect(call(reader, "getJob", job), 403).await;
    expect(call(other, "getJob", vars["tenant_b_published"]), 200).await;
    let owner = sqlx::PgPool::connect_with(
        sqlx::postgres::PgConnectOptions::new()
            .socket(socket)
            .port(55213)
            .username("owner")
            .database("postgres"),
    )
    .await
    .unwrap();
    let denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM auth_audit WHERE outcome='Forbidden' AND operation='Page'",
    )
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(denied > 0);
}
