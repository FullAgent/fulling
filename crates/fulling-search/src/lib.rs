pub use fulling_auth::Error;
use fulling_auth::{Access, Action, Auth, Identity, Operation, Version};
use fulling_jobs::Tx;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgPool};
use std::collections::BTreeMap;
use uuid::Uuid;

type Result<T> = std::result::Result<T, Error>;

pub async fn migrate(owner: &PgPool) -> Result<()> {
    let mut m = sqlx::migrate!();
    m.set_ignore_missing(true);
    m.run(owner).await.map_err(|_| Error::Storage)
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Locator {
    Page { page: u32 },
    Row { row_id: String },
}
#[derive(Serialize)]
pub struct Source {
    pub evidence_id: String,
    pub locator: Locator,
    pub text: String,
}
pub struct Publication<'a> {
    pub tenant: &'a str,
    pub resource_id: &'a str,
    pub domain_id: &'a str,
    pub version: i64,
    pub sources: &'a [Source],
}
fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
async fn bound(tx: &mut Tx<'_>, tenant: &str) -> Result<()> {
    let ok: Option<bool> = sqlx::query_scalar("select current_setting('app.tenant_id',true)=$1")
        .bind(tenant)
        .fetch_one(&mut **tx)
        .await?;
    if ok != Some(true) {
        return Err(Error::Forbidden);
    }
    Ok(())
}
/// Trusted publisher only. Roll back the enclosing publication on any error.
pub async fn publish(tx: &mut Tx<'_>, p: Publication<'_>) -> Result<()> {
    bound(tx, p.tenant).await?;
    if ![p.tenant, p.resource_id, p.domain_id]
        .into_iter()
        .all(valid)
        || p.resource_id == p.domain_id
        || p.version < 1
        || p.sources.is_empty()
        || p.sources.len() > 100_000
    {
        return Err(Error::Invalid);
    }
    let mut hash = Sha256::new();
    let mut bytes = 0;
    for s in p.sources {
        bytes += s.text.len();
        if !valid(&s.evidence_id)
            || s.text.trim().is_empty()
            || s.text.contains('\0')
            || s.text.len() > 262144
            || bytes > 64 * 1024 * 1024
            || !match &s.locator {
                Locator::Page { page } => *page > 0,
                Locator::Row { row_id } => valid(row_id),
            }
        {
            return Err(Error::Invalid);
        }
        hash.update(serde_json::to_vec(s).map_err(|_| Error::Invalid)?);
    }
    let digest = hash.finalize().to_vec();
    let changed = sqlx::query(
        "insert into search_heads(tenant_id,resource_id,domain_id,version,fingerprint)
     values($1,$2,$3,$4,$5)
 on conflict(tenant_id,resource_id) do update set domain_id=$3,version=$4,
     fingerprint=$5,active=true where search_heads.version<$4",
    )
    .bind(p.tenant)
    .bind(p.resource_id)
    .bind(p.domain_id)
    .bind(p.version)
    .bind(&digest)
    .execute(&mut **tx)
    .await?;
    if changed.rows_affected() == 0 {
        let same: bool = sqlx::query_scalar(
            "select active and domain_id=$3 and version=$4
         and fingerprint=$5 from search_heads where tenant_id=$1 and resource_id=$2",
        )
        .bind(p.tenant)
        .bind(p.resource_id)
        .bind(p.domain_id)
        .bind(p.version)
        .bind(digest)
        .fetch_one(&mut **tx)
        .await?;
        return if same { Ok(()) } else { Err(Error::Stale) };
    }
    for chunk in p.sources.chunks(500) {
        let mut q = sqlx::QueryBuilder::new(
            "insert into search_sources(tenant_id,resource_id,version,evidence_id,locator,body) ",
        );
        q.push_values(chunk, |mut b, s| {
            b.push_bind(p.tenant)
                .push_bind(p.resource_id)
                .push_bind(p.version)
                .push_bind(&s.evidence_id)
                .push_bind(Json(&s.locator))
                .push_bind(&s.text);
        });
        q.build().execute(&mut **tx).await?;
    }
    Ok(())
}
pub async fn withdraw(tx: &mut Tx<'_>, tenant: &str, id: &str, version: i64) -> Result<()> {
    bound(tx, tenant).await?;
    if sqlx::query(
        "update search_heads set active=false where tenant_id=$1 and resource_id=$2 and version=$3",
    )
    .bind(tenant)
    .bind(id)
    .bind(version)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        != 1
    {
        return Err(Error::Stale);
    }
    Ok(())
}
fn default_limit() -> u32 {
    10
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    pub query: String,
    pub resource_ids: Vec<String>,
    #[serde(default = "default_limit")]
    pub limit: u32,
}
#[derive(Serialize, sqlx::FromRow)]
pub struct Hit {
    pub resource_id: String,
    pub version: i64,
    pub evidence_id: String,
    pub excerpt: String,
    #[sqlx(json)]
    pub locator: Locator,
}
#[derive(Serialize)]
pub struct Hits {
    pub items: Vec<Hit>,
}

pub struct Service<'a> {
    pub pool: &'a PgPool,
    pub auth: &'a Auth,
    pub who: &'a Identity,
    pub request: Uuid,
}
impl Service<'_> {
    pub async fn search(&self, input: Search) -> Result<Hits> {
        self.page(input, 0).await
    }
    /// Internal offset within the current publication. V1 exposes only offset zero.
    pub async fn page(&self, input: Search, offset: u32) -> Result<Hits> {
        if !valid(&input.query)
            || input.resource_ids.is_empty()
            || input.resource_ids.len() > 100
            || !input.resource_ids.iter().all(|x| valid(x))
            || !(1..=100).contains(&input.limit)
            || offset > 100000
        {
            return Err(Error::Invalid);
        }
        self.read(input, None, offset).await
    }
    pub async fn get_evidence(&self, id: &str) -> Result<Hit> {
        if !valid(id) {
            return Err(Error::Forbidden);
        }
        self.read(
            Search {
                query: String::new(),
                resource_ids: vec![],
                limit: 1,
            },
            Some(id),
            0,
        )
        .await?
        .items
        .pop()
        .ok_or(Error::Forbidden)
    }
    async fn read(&self, input: Search, id: Option<&str>, offset: u32) -> Result<Hits> {
        let mut tx = fulling_jobs::begin(self.pool, self.who.tenant())
            .await
            .map_err(|_| Error::Storage)?;
        sqlx::query("SET LOCAL statement_timeout = '5s'")
            .execute(&mut *tx)
            .await?;
        let result = self.resolve(&mut tx, input, id, offset).await;
        if !matches!(result, Err(Error::Storage)) {
            fulling_auth::audit(
                &mut tx,
                Some(self.who),
                self.request,
                Operation::Query,
                None,
                None,
                result.as_ref().err(),
            )
            .await?;
            tx.commit().await?;
        }
        result
    }
    async fn can_read(
        &self,
        tx: &mut Tx<'_>,
        key: &str,
        checked: &mut BTreeMap<String, Version>,
    ) -> Result<bool> {
        if checked.contains_key(key) {
            return Ok(true);
        }
        match self
            .auth
            .check(
                tx,
                self.who,
                self.request,
                Operation::Query,
                &Access::full(key, Action::Read),
                None,
            )
            .await
        {
            Ok(v) => {
                checked.insert(key.to_owned(), v);
                Ok(true)
            }
            Err(Error::Forbidden) => Ok(false),
            Err(e) => Err(e),
        }
    }
    async fn resolve(
        &self,
        tx: &mut Tx<'_>,
        mut input: Search,
        id: Option<&str>,
        offset: u32,
    ) -> Result<Hits> {
        let tenant = self.who.tenant();
        if let Some(key) = id {
            input.resource_ids = sqlx::query_scalar(
                "select resource_id from search_sources where tenant_id=$1 and evidence_id=$2",
            )
            .bind(tenant)
            .bind(key)
            .fetch_all(&mut **tx)
            .await?;
        }
        input.resource_ids.sort();
        input.resource_ids.dedup();
        let mut checked = BTreeMap::<String, Version>::new();
        let mut visible = Vec::new();
        let mut publications = vec![];
        for resource in input.resource_ids {
            // Pin the publication through final authorization and commit.
            let domain: Option<(String, Option<String>, i64)> = sqlx::query_as(
                "select domain_id,connection_id,version from search_heads where tenant_id=$1
                 and resource_id=$2 and active for share",
            )
            .bind(tenant)
            .bind(&resource)
            .fetch_optional(&mut **tx)
            .await?;
            if let Some((domain, connection, version)) = domain {
                if let Some(conn) = connection {
                    if !self.can_read(tx, &conn, &mut checked).await? {
                        continue;
                    }
                }
                if self.can_read(tx, &domain, &mut checked).await? {
                    let mut access = Access::full(&resource, Action::Read);
                    access.publication = Some((&domain, version));
                    match self
                        .auth
                        .check(tx, self.who, self.request, Operation::Query, &access, None)
                        .await
                    {
                        Ok(v) => publications.push((resource.clone(), domain, version, v)),
                        Err(Error::Forbidden) => continue,
                        Err(e) => return Err(e),
                    }
                    visible.push(resource);
                }
            }
        }
        let query = input.query.trim();
        let terms = terms(query);
        let items = sqlx::query_as::<_, Hit>(include_str!("rank.sql"))
            .bind(tenant)
            .bind(visible)
            .bind(id)
            .bind(query)
            .bind(terms)
            .bind(i64::from(input.limit))
            .bind(i64::from(offset))
            .fetch_all(&mut **tx)
            .await?;
        for (resource, domain, version, v) in publications {
            let mut access = Access::full(&resource, Action::Read);
            access.publication = Some((&domain, version));
            self.auth
                .check(
                    tx,
                    self.who,
                    self.request,
                    Operation::Page,
                    &access,
                    Some(&v),
                )
                .await?;
        }
        for (key, v) in checked {
            self.auth
                .check(
                    tx,
                    self.who,
                    self.request,
                    Operation::Page,
                    &Access::full(&key, Action::Read),
                    Some(&v),
                )
                .await?;
        }
        if id.is_some() && items.is_empty() {
            return Err(Error::Forbidden);
        }
        Ok(Hits { items })
    }
}
fn terms(query: &str) -> Vec<String> {
    let chars: Vec<_> = query.chars().collect();
    chars
        .windows(2)
        .filter(|w| w.iter().all(|c| matches!(c, '\u{3400}'..='\u{9fff}')))
        .take(16)
        .map(|w| w.iter().collect())
        .collect()
}

#[test]
fn wire() {
    let s: Search = serde_json::from_str(r#"{"query":"合同","resource_ids":["doc"]}"#).unwrap();
    assert_eq!(s.limit, 10);
    assert!(serde_json::from_str::<Search>(
        r#"{"query":"合同","resource_ids":["doc"],"tenant":"a"}"#
    )
    .is_err());
    assert_eq!(terms("合同？"), ["合同"]);
}
