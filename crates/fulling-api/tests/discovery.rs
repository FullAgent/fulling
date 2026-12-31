use fulling_api::{Access, Authorizer, Failure, public_url, router, tls};
use reqwest::{Client, Url};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    net::TcpListener,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use uuid::Uuid;

struct Policy(Arc<AtomicBool>);
impl Authorizer for Policy {
    async fn verify(&self, b: &str, _: Uuid) -> Result<Access, Failure> {
        match b {
            "test" => Ok(Access {
                identity: None,
                revision: [0; 32],
                tenant: "tenant".into(),
                subject: "subject".into(),
                operations: if self.0.load(Ordering::SeqCst) {
                    ["getJob", "uploadDocument", "createPolicy"]
                        .map(String::from)
                        .into()
                } else {
                    Default::default()
                },
            }),
            "offline" => Err(Failure::Unavailable),
            _ => Err(Failure::Invalid),
        }
    }
}
#[test]
fn invalid_bases() {
    for url in [
        "http://127.0.0.1/",
        "http://example.org/",
        "https://user@host/",
        "https://host/a/../",
        "https://host/%2F/",
        "https://host//",
        "https://host/path",
        "https://host/?x",
        "https://host/#x",
    ] {
        assert!(public_url(url).is_err(), "{url}")
    }
}

fn refs(root: &Value, v: &Value) {
    if let Some(r) = v["$ref"].as_str() {
        assert!(root.pointer(r.strip_prefix('#').unwrap()).is_some(), "{r}")
    }
    match v {
        Value::Object(m) => {
            for x in m.values() {
                refs(root, x)
            }
        }
        Value::Array(a) => {
            for x in a {
                refs(root, x)
            }
        }
        _ => (),
    }
}

#[tokio::test]
async fn discovery() {
    let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
    fs::create_dir(&dir).unwrap();
    assert!(
        Command::new("sh")
            .args(["-c", include_str!("ca.sh")])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success()
    );
    let config = tls(
        dir.join("server.pem").display().to_string(),
        dir.join("server.key").display().to_string(),
    )
    .await
    .unwrap();
    let ca = reqwest::Certificate::from_pem(&fs::read(dir.join("ca.pem")).unwrap()).unwrap();
    fs::remove_dir_all(dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = Url::parse(&format!(
        "https://{}/proxy/api/v1/",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let allow = Arc::new(AtomicBool::new(true));
    let revoke = allow.clone();
    let app = router(
        base.as_str(),
        Policy(allow.clone()),
        vec![(
            "getJob",
            axum::routing::get(move || async move {
                revoke.store(false, Ordering::SeqCst);
                "withheld"
            }),
        )],
    )
    .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with(sqlx::postgres::PgConnectOptions::new_without_pgpass());
    pool.close().await;
    let app = fulling_api::health::attach(app, pool);
    let server = axum_server::from_tcp_rustls(listener, config).unwrap();
    let task = tokio::spawn(server.serve(app.into_make_service()));
    assert!(
        Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(base.clone())
            .send()
            .await
            .is_err()
    );
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .add_root_certificate(ca)
        .build()
        .unwrap();
    for (path, status) in [("/livez", 200), ("/readyz", 503)] {
        let response = client.get(base.join(path).unwrap()).send().await.unwrap();
        assert_eq!(response.status(), status);
        assert!(response.headers().contains_key("x-fulling-revision"));
        assert!(response.bytes().await.unwrap().is_empty());
    }

    let entry: Value = client
        .get(base.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let contract: Value = serde_json::from_str(include_str!("../../../docs/openapi.json")).unwrap();
    refs(&contract, &contract);
    assert_eq!(
        entry,
        contract["paths"]["/"]["get"]["responses"]["200"]["content"]["application/json"]["example"]
    );
    assert_eq!(entry["auth"]["scheme"], "Bearer");
    let links: Vec<_> = entry["next"]
        .as_array()
        .unwrap()
        .iter()
        .map(|link| {
            assert_eq!(link["method"], "GET");
            assert_eq!(link["security"], "bearerAuth");
            let u = base
                .join(entry["base"].as_str().unwrap())
                .unwrap()
                .join(link["href"].as_str().unwrap())
                .unwrap();
            assert_eq!(u.origin(), base.origin());
            assert!(u.path().starts_with(base.path()));
            u
        })
        .collect();
    for (url, token, status) in [
        (&base, "bad", 401),
        (&links[0], "bad", 401),
        (&links[1], "offline", 503),
        (&links[1], "", 401),
    ] {
        let mut req = client.get(url.clone());
        if !token.is_empty() {
            req = req.bearer_auth(token)
        }
        let r = req.send().await.unwrap();
        assert_eq!(r.status(), status);
        let id = r.headers()["x-request-id"].to_str().unwrap().to_owned();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["request_id"], id);
        assert_eq!(v["retryable"], status == 503);
    }
    let get = |u: Url| {
        client
            .get(u)
            .bearer_auth("test")
            .header("host", "evil.invalid")
            .header("x-forwarded-host", "evil.invalid")
    };
    assert_eq!(
        get(base.clone())
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        entry
    );
    for permitted in [true, false] {
        let spec: Value = get(links[0].clone())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let caps: Value = get(links[1].clone())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        refs(&spec, &spec);
        assert_eq!(
            spec["servers"][0]["url"],
            base.as_str().trim_end_matches('/')
        );
        assert_eq!(entry["version"], spec["info"]["version"]);
        assert_eq!(entry["version"], caps["version"]);
        assert_eq!(caps["workspace_id"], "tenant");
        assert_eq!(caps["max_upload_bytes"], 0);
        let mut ids = BTreeSet::new();
        for (path, m) in spec["paths"].as_object().unwrap() {
            for op in m.as_object().unwrap().values() {
                let id = op["operationId"].as_str().unwrap();
                assert!(ids.insert(id));
                if id == "getJob" {
                    let url = format!(
                        "{}{}",
                        spec["servers"][0]["url"].as_str().unwrap(),
                        path.replace("{id}", "test")
                    );
                    let r = get(url.parse().unwrap()).send().await.unwrap();
                    assert_eq!(r.status(), 403);
                    assert!(!r.text().await.unwrap().contains("withheld"));
                }
            }
        }
        assert_eq!(ids.contains("getJob"), permitted);
        assert!(!ids.contains("uploadDocument") && !ids.contains("createPolicy"));
        assert_eq!(serde_json::json!(ids), caps["operations"]);
        assert_eq!(
            spec["paths"]["/capabilities"]["get"]["responses"]["200"]["content"]["application/json"]
                ["example"]["operations"],
            caps["operations"]
        );
        assert_eq!(spec["x-navigation"]["steps"], serde_json::json!([]));
    }
    task.abort();
}
