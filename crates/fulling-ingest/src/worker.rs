use super::*;
use object_store::{PutMode, PutOptions, aws::AmazonS3Builder, path::Path};
use std::{env, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, time::timeout};

#[derive(Clone)]
pub struct Worker {
    store: Arc<dyn ObjectStore>,
    pub tenants: Vec<String>,
}
impl Worker {
    pub fn configured() -> Result<Self> {
        let get = |key| env::var(key).map_err(|_| Error::Storage);
        let endpoint = get("FULLING_OSS_ENDPOINT")?;
        let url = url::Url::parse(&endpoint).map_err(|_| Error::Storage)?;
        if url.scheme() != "https"
            || url.password().is_some()
            || !url.username().is_empty()
            || url.query().is_some()
        {
            return Err(Error::Storage);
        }
        let s = AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_region(get("FULLING_OSS_REGION")?)
            .with_bucket_name(get("FULLING_OSS_BUCKET")?)
            .with_access_key_id(get("FULLING_OSS_ACCESS_KEY_ID")?)
            .with_secret_access_key(get("FULLING_OSS_ACCESS_KEY_SECRET")?)
            .build()
            .map_err(|_| Error::Storage)?;
        Ok(Self {
            store: Arc::new(s),
            tenants: get("FULLING_INGEST_TENANTS")?
                .split(',')
                .filter(|t| valid(t))
                .map(String::from)
                .collect(),
        })
    }
    #[cfg(feature = "offline")]
    pub fn offline(dir: &std::path::Path, tenants: Vec<String>) -> Result<Self> {
        Ok(Self {
            store: Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir)
                    .map_err(|_| Error::Storage)?,
            ),
            tenants,
        })
    }
    pub fn start(self, pool: PgPool, auth: Auth) {
        self.launch(pool, auth, false)
    }
    pub fn start_documents(self, pool: PgPool, auth: Auth) {
        self.launch(pool, auth, true)
    }
    fn launch(self, pool: PgPool, auth: Auth, documents: bool) {
        tokio::spawn(async move {
            loop {
                for tenant in &self.tenants {
                    if documents {
                        if let Ok(Some(l)) = jobs::claim_document(&pool, tenant).await {
                            let _ = self.process(&pool, &auth, tenant, &l).await;
                        }
                        continue;
                    }
                    if let Ok(Some(l)) = jobs::claim_for(&pool, tenant, 2, 300, Some("plans")).await
                    {
                        let svc = fulling_plans::Service {
                            auth: &auth,
                            request: Uuid::new_v4(),
                        };
                        let _ = svc.process(&pool, tenant, &l).await;
                    }
                    if let Ok(Some(l)) = jobs::claim_for(&pool, tenant, 2, 90, Some("ingest")).await
                    {
                        let _ = self.process(&pool, &auth, tenant, &l).await;
                    }
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        });
    }
    async fn process(
        &self,
        pool: &PgPool,
        auth: &Auth,
        tenant: &str,
        l: &jobs::Lease,
    ) -> Result<()> {
        let g = jobs::Grant {
            tenant,
            actor: &l.actor,
            generation: &l.generation,
            action: jobs::Action::Execute(&l.id),
        };
        let mut tx = jobs::begin(pool, tenant).await?;
        let (input, _) = l.lock(&mut tx, &g).await?;
        let s: Source = serde_json::from_value(input).map_err(|_| Error::Invalid)?;
        let request = Uuid::new_v4();
        let who = match auth.resume_job(&mut tx, tenant, s.credential).await {
            Ok(w) => w,
            Err(auth::Error::Storage) => return Err(Error::Storage),
            Err(_) => {
                l.revoked(&mut tx).await?;
                tx.commit().await?;
                return Ok(());
            }
        };
        let c = Context {
            auth,
            who: &who,
            request,
        };
        if !authorized(&s, &c, &mut tx, l, Operation::Execute).await? {
            tx.commit().await?;
            return Ok(());
        }
        let bytes: Vec<u8> =
            sqlx::query_scalar("SELECT payload FROM fi_inputs WHERE tenant=$1 AND job=$2")
                .bind(tenant)
                .bind(&l.id)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        let work = timeout(Duration::from_secs(45), self.extract(tenant, &s, bytes))
            .await
            .unwrap_or(Err(Error::Storage));
        let mut tx = jobs::begin(pool, tenant).await?;
        l.lock(&mut tx, &g).await?;
        if !authorized(&s, &c, &mut tx, l, Operation::Publish).await? {
            tx.commit().await?;
            return Ok(());
        }
        let published = match work {
            Ok(units) => publish(&mut tx, tenant, &s, &l.id, units).await,
            Err(e) => Err(e),
        };
        let result = match published {
            Ok(success) => Ok(success),
            Err(e) if !matches!(e, Error::Storage | Error::Invalid | Error::Conflict) => {
                return Err(e);
            }
            Err(e) => {
                let retryable = matches!(e, Error::Storage);
                Err(jobs::Failure {
                    code: if retryable {
                        "STORAGE_UNAVAILABLE"
                    } else {
                        "INVALID_ARGUMENT"
                    }
                    .into(),
                    request_id: request.to_string(),
                    retryable,
                })
            }
        };
        if s.check(&c, &mut tx, Operation::Publish, Action::Write)
            .await?
            != l.generation
        {
            return Err(auth::Error::Stale.into());
        }
        l.finish(&mut tx, &g, result).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn extract(&self, tenant: &str, s: &Source, bytes: Vec<u8>) -> Result<Vec<Value>> {
        if hash(&bytes) != s.digest {
            return Err(Error::Storage);
        }
        if s.connection.is_some() {
            return rows(&bytes);
        }
        let path = Path::from(format!("tenants/{}/pdf/{}", hash(tenant), s.digest));
        match self
            .store
            .put_opts(
                &path,
                bytes.clone().into(),
                PutOptions {
                    mode: PutMode::Create,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) | Err(object_store::Error::AlreadyExists { .. }) => (),
            _ => return Err(Error::Storage),
        }
        let file = self.store.get(&path).await.map_err(|_| Error::Storage)?;
        if file.meta.size != bytes.len() as u64
            || file.bytes().await.map_err(|_| Error::Storage)?.as_ref() != bytes
        {
            return Err(Error::Storage);
        }
        let mut child =
            tokio::process::Command::new(env::current_exe().map_err(|_| Error::Storage)?)
                .env_clear()
                .arg("--pdf-child")
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|_| Error::Storage)?;
        child
            .stdin
            .take()
            .ok_or(Error::Storage)?
            .write_all(&bytes)
            .await
            .map_err(|_| Error::Invalid)?;
        let out = child.wait_with_output().await.map_err(|_| Error::Storage)?;
        if !out.status.success() {
            return Err(Error::Invalid);
        }
        serde_json::from_slice(&out.stdout).map_err(|_| Error::Invalid)
    }
}
async fn authorized(
    s: &Source,
    c: &Context<'_>,
    tx: &mut Tx<'_>,
    l: &jobs::Lease,
    op: Operation,
) -> Result<bool> {
    match s.check(c, tx, op, Action::Write).await {
        Ok(v) if v == l.generation && c.who.principal() == l.actor => Ok(true),
        Err(Error::Auth(auth::Error::Storage)) => Err(Error::Storage),
        _ => {
            l.revoked(tx).await?;
            Ok(false)
        }
    }
}
fn rows(bytes: &[u8]) -> Result<Vec<Value>> {
    let rows: Vec<Value> = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    if rows.is_empty() || rows.len() > 10000 {
        return Err(Error::Invalid);
    }
    let columns = rows[0].as_object().ok_or(Error::Invalid)?;
    if columns.is_empty() || columns.len() > 128 || columns.keys().any(|k| !valid(k)) {
        return Err(Error::Invalid);
    }
    let mut result = vec![];
    for (i, row) in rows.iter().enumerate() {
        let map = row.as_object().ok_or(Error::Invalid)?;
        if map.len() != columns.len()
            || !map.keys().eq(columns.keys())
            || map.values().any(|v| v.is_array() || v.is_object())
        {
            return Err(Error::Invalid);
        }
        if row.to_string().len() > 245760 {
            return Err(Error::Invalid);
        }
        let missing = map
            .values()
            .any(|v| v.is_null() || v.as_str().is_some_and(|v| v.trim().is_empty()));
        result.push(json!({"row":i+1,"fields":row,"review":missing}));
    }
    Ok(result)
}
pub fn pdf_child() -> Result<()> {
    use std::io::Read;
    #[cfg(unix)]
    for (resource, n) in [
        (libc::RLIMIT_CPU, 12),
        (libc::RLIMIT_CORE, 0),
        #[cfg(target_os = "linux")]
        (libc::RLIMIT_AS, 1024 * 1024 * 1024),
    ] {
        let r = libc::rlimit {
            rlim_cur: n,
            rlim_max: n,
        };
        // SAFETY: child only, valid limit structure for the duration of the call.
        if unsafe { libc::setrlimit(resource, &r) } != 0 {
            return Err(Error::Storage);
        }
    }
    let mut bytes = vec![];
    std::io::stdin()
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::Invalid)?;
    serde_json::to_writer(std::io::stdout(), &pages(&bytes)?).map_err(|_| Error::Storage)
}
fn pages(bytes: &[u8]) -> Result<Vec<Value>> {
    let doc = lopdf::Document::load_mem(bytes).map_err(|_| Error::Invalid)?;
    let pages = doc.get_pages();
    if doc.is_encrypted() || pages.is_empty() || pages.len() > 200 {
        return Err(Error::Invalid);
    }
    let mut units = vec![];
    let mut size = 0;
    for (page, id) in pages {
        let text = doc
            .extract_text(&[page])
            .unwrap_or_default()
            .replace('\0', "�");
        size += text.len();
        if text.len() > 262144 || size > 2 * 1024 * 1024 {
            return Err(Error::Invalid);
        }
        let fields: Value = serde_json::from_str(text.trim()).unwrap_or_default();
        let review = !super::project::structured(&fields)
            || text.trim().is_empty()
            || text.contains('�')
            || doc.get_and_decode_page_content(id).map_or(true, |content| {
                content
                    .operations
                    .iter()
                    .any(|o| matches!(o.operator.as_str(), "BI" | "Do"))
            });
        units.push(json!({"page":page,"text":text,"fields":fields,"review":review}));
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rows_require_bounded_uniform_scalar_columns() {
        for records in [
            json!([]),
            json!([{"id":1},{"key":2}]),
            json!([{"id":[]}]),
            json!([{}]),
        ] {
            assert!(rows(records.to_string().as_bytes()).is_err());
        }
        let data = rows(br#"[{"id":1,"region":"west"},{"id":2,"region":null}]"#).unwrap();
        assert_eq!(data[1]["row"], 2);
        assert_eq!(data[1]["review"], true);
        assert_eq!(data[0]["review"], false);
    }
    #[test]
    fn corrupt_pdf_cannot_be_published() {
        assert!(pages(b"%PDF-1.4\n%%EOF").is_err());
    }
}
