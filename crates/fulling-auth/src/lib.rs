//! PostgreSQL authorization boundary. See README for trust boundaries and transaction rules.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{types::Json, PgPool, Postgres, Transaction};
use std::collections::BTreeSet;
use uuid::Uuid;

pub type Tx<'a> = Transaction<'a, Postgres>;
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("invalid credential")]
    Unauthenticated,
    #[error("access denied")]
    Forbidden,
    #[error("scope expired")]
    Stale,
    #[error("invalid policy")]
    Invalid,
    #[error("authorization storage failure")]
    Storage,
}
impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}
pub async fn migrate(pool: &PgPool) -> Result<()> {
    let mut m = sqlx::migrate!();
    m.set_ignore_missing(true);
    m.run(pool).await.map_err(|_| Error::Storage)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Read,
    Write,
    Manage,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    Deny,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Predicate {
    Eq(String, Value),
    All(Vec<Predicate>),
}
impl Predicate {
    fn valid(&self) -> bool {
        match self {
            Self::Eq(k, v) => {
                k.strip_prefix("row.").is_some_and(valid_id)
                    && (v.is_boolean() || v.is_string() || v.is_number())
            }
            Self::All(xs) => !xs.is_empty() && xs.iter().all(Self::valid),
        }
    }
    fn matches(&self, row: &Value) -> Option<bool> {
        match self {
            Self::Eq(k, v) => row
                .get(k.strip_prefix("row.")?)
                .filter(|x| !x.is_null() && std::mem::discriminant(*x) == std::mem::discriminant(v))
                .map(|x| x == v),
            Self::All(xs) => xs.iter().try_fold(true, |a, x| Some(x.matches(row)? && a)),
        }
    }
}
fn valid_id(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub principal_id: String,
    pub resource_id: String,
    pub action: Action,
    pub effect: Effect,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub columns: Option<Vec<String>>,
    #[serde(
        rename = "where",
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub predicate: Option<Predicate>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<DateTime<Utc>>,
}
impl Policy {
    fn valid(&self) -> bool {
        valid_id(&self.principal_id)
            && valid_id(&self.resource_id)
            && self
                .columns
                .as_ref()
                .is_none_or(|c| !c.is_empty() && c.iter().all(|x| valid_id(x)))
            && self.predicate.as_ref().is_none_or(Predicate::valid)
    }
    fn covers(&self, column: Option<&str>, row: Option<&Value>) -> bool {
        let deny = self.effect == Effect::Deny;
        self.columns
            .as_ref()
            .is_none_or(|cs| column.map_or(deny, |c| cs.iter().any(|x| x == c)))
            && self
                .predicate
                .as_ref()
                .is_none_or(|p| row.and_then(|r| p.matches(r)).unwrap_or(deny))
    }
}
#[derive(Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub policy: Policy,
}
#[derive(Clone, Copy, Debug)]
pub enum Operation {
    Authenticate,
    Queue,
    Execute,
    Publish,
    Query,
    Page,
    Export,
    CreatePolicy,
    GetPolicy,
    DeletePolicy,
    Revoke,
    Provision,
    RecordOrigin,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Version {
    pub revocation_epoch: i64,
    pub scope_revision: Vec<i64>,
    pub scope_hash: [u8; 32],
    binding: [u8; 32],
}
#[derive(Clone, PartialEq, Eq)]
pub struct Identity {
    tenant: String,
    chain: Vec<String>,
    credential: Uuid,
}
impl Identity {
    pub fn tenant(&self) -> &str {
        &self.tenant
    }
    pub fn principal(&self) -> &str {
        &self.chain[0]
    }
    pub fn credential(&self) -> Uuid {
        self.credential
    }
    pub fn delegated(&self) -> bool {
        self.chain.len() > 1
    }
}
#[derive(Clone)]
pub struct Auth {
    pool: PgPool,
    issuer: String,
    audience: String,
}
pub struct Issued {
    pub id: Uuid,
    pub token: String,
}
pub struct Access<'a> {
    pub resource: &'a str,
    pub action: Action,
    pub columns: &'a [&'a str],
    pub before: Option<&'a Value>,
    /// Trusted, locked search head only. Never populate from user input.
    pub publication: Option<(&'a str, i64)>,
    pub after: Option<&'a Value>,
}
impl<'a> Access<'a> {
    fn original_document(&self, who: &Identity) -> Option<(&'a str, i64)> {
        self.publication.filter(|(_, version)| {
            *version == 1
                && self.action == Action::Read
                && self.columns.is_empty()
                && self.before.is_none()
                && self.after.is_none()
                && !who.delegated()
        })
    }
    pub fn full(resource: &'a str, action: Action) -> Self {
        Self {
            resource,
            action,
            columns: &[],
            before: None,
            publication: None,
            after: None,
        }
    }
}
fn permits(rules: &[Policy], a: &Access) -> bool {
    let check = |col: Option<&str>, row: Option<&Value>| {
        let mut allowed = false;
        for p in rules
            .iter()
            .filter(|p| p.action == a.action && p.covers(col, row))
        {
            if p.effect == Effect::Deny {
                return false;
            }
            allowed = true;
        }
        allowed
    };
    let both = |c| match (a.before, a.after) {
        (Some(old), Some(new)) => check(c, Some(old)) && check(c, Some(new)),
        (x, y) => check(c, x.or(y)),
    };
    if a.columns.is_empty() {
        both(None)
    } else {
        a.columns.iter().all(|c| both(Some(c)))
    }
}
fn digest(v: &impl Serialize) -> Result<[u8; 32]> {
    Ok(Sha256::digest(serde_json::to_vec(v).map_err(|_| Error::Invalid)?).into())
}

pub async fn audit(
    tx: &mut Tx<'_>,
    who: Option<&Identity>,
    request: Uuid,
    op: Operation,
    target: Option<(&str, Action)>,
    version: Option<&Version>,
    error: Option<&Error>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO
                auth_audit(decision_id,request_id,tenant_id,principal_id,credential,operation,resource_hash,action,version,outcome)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
.bind(id)
.bind(request)
.bind(who.map(Identity::tenant))
.bind(who.map(Identity::principal))
.bind(who.map(Identity::credential))
.bind(format!("{op:?}"))
.bind(target.map(|(s,_)|Sha256::digest(s.as_bytes()).to_vec()))
.bind(target.map(|(_,a)|format!("{a:?}")))
.bind(version.map(Json))
.bind(error.map_or_else(||"Allowed".into(),|e|format!("{e:?}")))
.execute(&mut **tx).await?;
    Ok(id)
}
async fn context(tx: &mut Tx<'_>, tenant: &str) -> Result<()> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT nullif(current_setting('app.tenant_id',true),'')")
            .fetch_one(&mut **tx)
            .await?;
    if current.as_deref().is_some_and(|x| x != tenant) {
        return Err(Error::Forbidden);
    }
    sqlx::query("SELECT set_config('app.tenant_id',$1,true)")
        .bind(tenant)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
impl Auth {
    pub fn new(pool: PgPool, issuer: &str, audience: &str) -> Result<Self> {
        if !valid_id(issuer) || !valid_id(audience) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            pool,
            issuer: issuer.into(),
            audience: audience.into(),
        })
    }
    /// Deployment only. Chain is immutable and attested by the issuer.
    pub async fn issue(
        &self,
        tenant: &str,
        chain: &[&str],
        expires: DateTime<Utc>,
    ) -> Result<Issued> {
        if !valid_id(tenant)
            || chain.is_empty()
            || chain.iter().any(|s| !valid_id(s))
            || expires <= Utc::now()
        {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        context(&mut tx, tenant).await?;
        sqlx::query("INSERT INTO auth_tenants(tenant_id) VALUES($1) ON CONFLICT DO NOTHING")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let id = Uuid::new_v4();
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO auth_credentials(tenant_id,id,digest,issuer,audience,expires_at)
                VALUES($1,$2,$3,$4,$5,$6)",
        )
        .bind(tenant)
        .bind(id)
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(&self.issuer)
        .bind(&self.audience)
        .bind(expires)
        .execute(&mut *tx)
        .await?;
        for (pos, p) in chain.iter().enumerate() {
            sqlx::query("INSERT INTO auth_principals VALUES($1,$2) ON CONFLICT DO NOTHING")
                .bind(tenant)
                .bind(p)
                .execute(&mut *tx)
                .await?;
            sqlx::query("INSERT INTO auth_chain VALUES($1,$2,$3,$4)")
                .bind(tenant)
                .bind(id)
                .bind(pos as i32)
                .bind(p)
                .execute(&mut *tx)
                .await?;
        }
        let who = Identity {
            tenant: tenant.into(),
            credential: id,
            chain: chain.iter().map(|x| x.to_string()).collect(),
        };
        audit(
            &mut tx,
            Some(&who),
            Uuid::new_v4(),
            Operation::Provision,
            None,
            None,
            None,
        )
        .await?;
        tx.commit().await?;
        Ok(Issued { id, token })
    }
    pub async fn authenticate(&self, header: &str, request: Uuid) -> Result<Identity> {
        let mut tx = self.pool.begin().await?;
        let token = header.split_once(' ').filter(|(s, t)| {
            s.eq_ignore_ascii_case("Bearer")
                && t.len() == 64
                && t.bytes().all(|b| b.is_ascii_hexdigit())
        });
        let who = if let Some((_, t)) = token {
            sqlx::query_as::<_, (String, Uuid, Vec<String>)>(
                "SELECT * FROM auth_lookup_token($1,$2,$3)",
            )
            .bind(Sha256::digest(t.as_bytes()).to_vec())
            .bind(&self.issuer)
            .bind(&self.audience)
            .fetch_optional(&mut *tx)
            .await?
            .map(|(tenant, credential, chain)| Identity {
                tenant,
                credential,
                chain,
            })
        } else {
            None
        };
        if let Some(w) = &who {
            context(&mut tx, w.tenant()).await?
        }
        let result = who.ok_or(Error::Unauthenticated);
        audit(
            &mut tx,
            result.as_ref().ok(),
            request,
            Operation::Authenticate,
            None,
            None,
            result.as_ref().err(),
        )
        .await?;
        tx.commit().await?;
        result
    }
    /// Only for a trusted worker reading immutable job metadata. Never accept HTTP input.
    pub async fn resume_job(
        &self,
        tx: &mut Tx<'_>,
        tenant: &str,
        credential: Uuid,
    ) -> Result<Identity> {
        context(tx, tenant).await?;
        let chain = sqlx::query_scalar::<_, String>(
            "SELECT principal_id FROM auth_chain
            WHERE tenant_id=$1 AND credential=$2 ORDER BY position",
        )
        .bind(tenant)
        .bind(credential)
        .fetch_all(&mut **tx)
        .await?;
        if chain.is_empty() {
            return Err(Error::Unauthenticated);
        }
        let who = Identity {
            tenant: tenant.into(),
            credential,
            chain,
        };
        self.lock(tx, &who, false).await?;
        Ok(who)
    }

    async fn lock(&self, tx: &mut Tx<'_>, w: &Identity, exclusive: bool) -> Result<i64> {
        context(tx, w.tenant()).await?;
        let query = if exclusive {
            "SELECT revocation_epoch FROM auth_tenants WHERE tenant_id=$1 FOR UPDATE"
        } else {
            "SELECT revocation_epoch FROM auth_tenants WHERE tenant_id=$1 FOR SHARE"
        };
        let epoch = sqlx::query_scalar(query)
            .bind(w.tenant())
            .fetch_one(&mut **tx)
            .await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM auth_credentials WHERE tenant_id=$1 AND id=$2
                AND issuer=$3 AND audience=$4 AND NOT revoked AND
                expires_at>clock_timestamp() AND
                current_setting('transaction_isolation')='read committed')",
        )
        .bind(w.tenant())
        .bind(w.credential)
        .bind(&self.issuer)
        .bind(&self.audience)
        .fetch_one(&mut **tx)
        .await?;
        if !valid {
            return Err(Error::Unauthenticated);
        }
        Ok(epoch)
    }
    async fn resolve(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        a: &Access<'_>,
        exclusive: bool,
    ) -> Result<(Version, bool)> {
        let epoch = self.lock(tx, w, exclusive).await?;
        let mut revisions = vec![];
        let mut normalized = BTreeSet::new();
        let mut allowed = true;
        let rules = sqlx::query_as::<_, (Json<Policy>,)>(
            "SELECT policy FROM auth_policies WHERE tenant_id=$1 AND principal_id=ANY($2)
                AND resource_id=$3 AND (expires_at IS NULL OR
                expires_at>statement_timestamp())",
        )
        .bind(w.tenant())
        .bind(&w.chain)
        .bind(a.resource)
        .fetch_all(&mut **tx)
        .await?;
        for principal in &w.chain {
            let revision = sqlx::query_scalar::<_, i64>(
                "SELECT scope_revision FROM auth_scopes WHERE tenant_id=$1 AND
                principal_id=$2 AND resource_id=$3",
            )
            .bind(w.tenant())
            .bind(principal)
            .bind(a.resource)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or_default();
            revisions.push(revision);
            let mut policies = vec![];
            let mut group = BTreeSet::new();
            for (Json(p),) in rules
                .iter()
                .filter(|(p,)| &p.principal_id == principal && p.action == a.action)
            {
                let mut clean = p.clone();
                clean.principal_id.clear();
                if let Some(cols) = &mut clean.columns {
                    cols.sort();
                    cols.dedup()
                }
                group.insert(digest(&clean)?);
                policies.push(p.clone());
            }
            // Only a direct creator can use a publication-bound grant.
            if let Some((domain, version)) = a.original_document(w) {
                let grant = sqlx::query_scalar::<_, Uuid>(
                    "SELECT f.generation FROM auth_future f JOIN auth_origin o USING(tenant_id,generation)
                     JOIN auth_original_version v USING(tenant_id,resource_id,job)
                     WHERE f.tenant_id=$1 AND f.principal_id=$2 AND f.domain_id=$3
                     AND o.resource_id=$4 AND v.version=$5 AND f.revoked_at IS NULL",
                )
                .bind(w.tenant()).bind(principal).bind(domain).bind(a.resource).bind(version)
                .fetch_optional(&mut **tx).await?;
                if let Some(generation) = grant {
                    group.insert(digest(&(generation, domain, version))?);
                    policies.push(Policy {
                        principal_id: principal.clone(),
                        resource_id: a.resource.into(),
                        action: Action::Read,
                        effect: Effect::Allow,
                        columns: None,
                        predicate: None,
                        expires_at: None,
                    });
                }
            }
            normalized.insert(group);
            allowed &= permits(&policies, a);
        }
        let binding = digest(&(&w.tenant, &w.chain, a.resource, a.action))?;
        Ok((
            Version {
                revocation_epoch: epoch,
                scope_revision: revisions,
                scope_hash: digest(&normalized)?,
                binding,
            },
            allowed,
        ))
    }
    pub async fn check(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        request: Uuid,
        op: Operation,
        a: &Access<'_>,
        expected: Option<&Version>,
    ) -> Result<Version> {
        let resolved = self.resolve(tx, w, a, false).await;
        let result = match &resolved {
            Ok((v, _)) if expected.is_some_and(|old| old != v) => Err(Error::Stale),
            Ok((v, true)) => Ok(v.clone()),
            Ok(_) => Err(Error::Forbidden),
            Err(e) => Err(*e),
        };
        audit(
            tx,
            Some(w),
            request,
            op,
            Some((a.resource, a.action)),
            resolved.as_ref().ok().map(|(v, _)| v),
            result.as_ref().err(),
        )
        .await?;
        result
    }
    /// Owner connection only. A revoked generation is never reused.
    pub async fn future_documents(
        &self,
        tenant: &str,
        principal: &str,
        domain: &str,
        enable: bool,
    ) -> Result<()> {
        if ![tenant, principal, domain].into_iter().all(valid_id) {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        context(&mut tx, tenant).await?;
        sqlx::query("SELECT tenant_id FROM auth_tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
        if !sqlx::query_scalar::<_,bool>("SELECT pg_has_role(relowner,'USAGE') FROM pg_class WHERE oid='public.auth_future'::regclass").fetch_one(&mut *tx).await? {
            return Err(Error::Forbidden)
        }
        let changed = if enable {
            sqlx::query(
                "INSERT INTO auth_future(tenant_id,principal_id,domain_id,generation)
            VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
            )
            .bind(tenant)
            .bind(principal)
            .bind(domain)
            .bind(Uuid::new_v4())
            .execute(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "UPDATE auth_future SET revoked_at=clock_timestamp() WHERE tenant_id=$1
            AND principal_id=$2 AND domain_id=$3 AND revoked_at IS NULL",
            )
            .bind(tenant)
            .bind(principal)
            .bind(domain)
            .execute(&mut *tx)
            .await?
        };
        if changed.rows_affected() > 0 {
            sqlx::query("INSERT INTO auth_audit(decision_id,request_id,tenant_id,principal_id,operation,resource_hash,action,outcome) VALUES($1,$2,$3,$4,$5,$6,'Read','Allowed')").bind(Uuid::new_v4()).bind(Uuid::new_v4()).bind(tenant).bind(principal).bind(if enable {"FutureGrant"} else {"FutureRevoke"}).bind(Sha256::digest(domain.as_bytes()).to_vec()).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    /// Owner-only bootstrap. Delegation is an independent capability on a full allow.
    pub async fn seed(&self, tenant: &str, p: &Policy, delegable: bool) -> Result<Grant> {
        if !p.valid()
            || delegable
                && (p.effect != Effect::Allow || p.columns.is_some() || p.predicate.is_some())
        {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool.begin().await?;
        context(&mut tx, tenant).await?;
        let owner: bool = sqlx::query_scalar(
            "SELECT pg_has_role(relowner, 'USAGE')
            FROM pg_class WHERE oid='public.auth_policies'::regclass",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !owner {
            return Err(Error::Forbidden);
        }
        sqlx::query("SELECT 1 FROM auth_tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
        let grant = insert(&mut tx, tenant, p, delegable).await?;
        sqlx::query("INSERT INTO
                auth_audit(decision_id,request_id,tenant_id,principal_id,operation,resource_hash,action,outcome)
                VALUES($1,$2,$3,$4,'Provision',$5,$6,'Allowed')")
.bind(Uuid::new_v4())
.bind(Uuid::new_v4())
.bind(tenant)
.bind(&p.principal_id)
.bind(Sha256::digest(p.resource_id.as_bytes()).to_vec())
.bind(format!("{:?}",p.action))
.execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(grant)
    }
    pub async fn policy(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        request: Uuid,
        command: Command<'_>,
    ) -> Result<Grant> {
        let op = match command {
            Command::Create(_) | Command::ReplayCreate(_) => Operation::CreatePolicy,
            Command::Get(_) => Operation::GetPolicy,
            Command::Delete(_) | Command::ReplayDelete(_) => Operation::DeletePolicy,
        };
        let mut target = None;
        let mut version = None;
        let result = async {
            self.lock(tx, w, true).await?;
            let (id, p) = match command {
                Command::Create(p) => (String::new(), p.clone()),
                Command::ReplayDelete(g) => (g.id.clone(), g.policy.clone()),
                Command::Get(id) | Command::ReplayCreate(id) | Command::Delete(id) => {
                    let Json(p) = sqlx::query_scalar::<_, Json<Policy>>(
                        "SELECT policy FROM auth_policies WHERE tenant_id=$1 AND id=$2",
                    )
                    .bind(w.tenant())
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?
                    .ok_or(Error::Forbidden)?;
                    (id.to_owned(), p)
                }
            };
            target = Some(p.resource_id.clone());
            let (v, allowed) = self
                .resolve(tx, w, &Access::full(&p.resource_id, Action::Manage), true)
                .await?;
            version = Some(v);
            if !allowed || w.delegated() {
                return Err(Error::Forbidden);
            }
            if !matches!(command, Command::Get(_)) {
                if !p.valid() {
                    return Err(Error::Invalid);
                }
                let can: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM auth_policies WHERE tenant_id=$1 AND
                principal_id=$2 AND resource_id=$3 AND delegable AND policy->>'action'=$4
                AND (expires_at IS NULL OR expires_at>= $5 AND
                expires_at>clock_timestamp()))",
                )
                .bind(w.tenant())
                .bind(w.principal())
                .bind(&p.resource_id)
                .bind(
                    serde_json::to_value(p.action)
                        .map_err(|_| Error::Invalid)?
                        .as_str(),
                )
                .bind(p.expires_at)
                .fetch_one(&mut **tx)
                .await?;
                if !can
                    || !self
                        .resolve(tx, w, &Access::full(&p.resource_id, p.action), true)
                        .await?
                        .1
                {
                    return Err(Error::Forbidden);
                }
                if matches!(command, Command::Create(_)) {
                    if p.expires_at.is_some_and(|t| t <= Utc::now()) {
                        return Err(Error::Invalid);
                    }
                    let exists: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM auth_principals WHERE tenant_id=$1 AND
                principal_id=$2)",
                    )
                    .bind(w.tenant())
                    .bind(&p.principal_id)
                    .fetch_one(&mut **tx)
                    .await?;
                    if !exists {
                        return Err(Error::Forbidden);
                    }
                    return insert(tx, w.tenant(), &p, false).await;
                }
                if matches!(command, Command::ReplayDelete(_) | Command::ReplayCreate(_)) {
                    return Ok(Grant { id, policy: p });
                }
                let n = sqlx::query(
                    "DELETE FROM auth_policies WHERE tenant_id=$1 AND id=$2 AND NOT delegable",
                )
                .bind(w.tenant())
                .bind(&id)
                .execute(&mut **tx)
                .await?;
                if n.rows_affected() != 1 {
                    return Err(Error::Forbidden);
                }
                bump(tx, w.tenant(), &p).await?;
            }
            Ok(Grant { id, policy: p })
        }
        .await;
        audit(
            tx,
            Some(w),
            request,
            op,
            target.as_deref().map(|r| (r, Action::Manage)),
            version.as_ref(),
            result.as_ref().err(),
        )
        .await?;
        result
    }
    /// Deployment emergency revocation. The trusted tenant comes from the issuance ledger.
    pub async fn revoke(&self, tenant: &str, credential: Uuid, request: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        context(&mut tx, tenant).await?;
        sqlx::query(
            "UPDATE auth_tenants SET revocation_epoch=revocation_epoch+1 WHERE
                tenant_id=$1",
        )
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        let n =
            sqlx::query("UPDATE auth_credentials SET revoked=true WHERE tenant_id=$1 AND id=$2")
                .bind(tenant)
                .bind(credential)
                .execute(&mut *tx)
                .await?;
        if n.rows_affected() != 1 {
            return Err(Error::Forbidden);
        }
        sqlx::query(
            "INSERT INTO
                auth_audit(decision_id,request_id,tenant_id,credential,operation,outcome)
                VALUES($1,$2,$3,$4,'Revoke','Allowed')",
        )
        .bind(Uuid::new_v4())
        .bind(request)
        .bind(tenant)
        .bind(credential)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
#[derive(Clone, Copy)]
pub enum Command<'a> {
    Create(&'a Policy),
    Get(&'a str),
    Delete(&'a str),
    ReplayDelete(&'a Grant),
    ReplayCreate(&'a str),
}
async fn bump(tx: &mut Tx<'_>, tenant: &str, p: &Policy) -> Result<()> {
    sqlx::query(
        "INSERT INTO auth_scopes VALUES($1,$2,$3,1) ON
                CONFLICT(tenant_id,principal_id,resource_id) DO UPDATE SET
                scope_revision=auth_scopes.scope_revision+1",
    )
    .bind(tenant)
    .bind(&p.principal_id)
    .bind(&p.resource_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
async fn insert(tx: &mut Tx<'_>, tenant: &str, p: &Policy, delegable: bool) -> Result<Grant> {
    bump(tx, tenant, p).await?;
    let id = Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO auth_policies VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(tenant)
        .bind(&id)
        .bind(&p.principal_id)
        .bind(&p.resource_id)
        .bind(Json(p))
        .bind(p.expires_at)
        .bind(delegable)
        .execute(&mut **tx)
        .await?;
    Ok(Grant {
        id,
        policy: p.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn row_column_pairs_and_images() {
        let mut rules = vec![];
        for (col, region) in [("name", "east"), ("amount", "south")] {
            rules.push(serde_json::from_value(json!({"principal_id":"p","resource_id":"r","effect":"allow","action":"write","columns":[col],"where":{"all":[{"eq":["row.region",region]}]}})).unwrap());
        }
        let east = json!({"region":"east"});
        let south = json!({"region":"south"});
        let mut a = Access::full("r", Action::Write);
        assert!(!permits(&rules, &a));
        a.before = Some(&east);
        a.columns = &["amount"];
        assert!(!permits(&rules, &a));
        a.columns = &["name", "amount"];
        assert!(!permits(&rules, &a));
        a.columns = &["name"];
        assert!(permits(&rules, &a));
        a.after = Some(&south);
        assert!(!permits(&rules, &a));
        a.after = None;
        let mut deny = rules[0].clone();
        deny.effect = Effect::Deny;
        deny.predicate = Some(Predicate::Eq("row.missing".into(), json!(true)));
        rules.push(deny);
        assert!(!permits(&rules, &a));
    }
    #[test]
    fn original_document_is_direct_and_read_only() {
        let mut who = Identity {
            tenant: "t".into(),
            chain: vec!["writer".into()],
            credential: Uuid::new_v4(),
        };
        let mut a = Access::full("r", Action::Read);
        assert_eq!(a.original_document(&who), None);
        a.publication = Some(("domain", 2));
        assert_eq!(a.original_document(&who), None);
        a.publication = Some(("domain", 1));
        assert_eq!(a.original_document(&who), a.publication);
        for action in [Action::Write, Action::Manage] {
            a.action = action;
            assert_eq!(a.original_document(&who), None);
        }
        a.action = Action::Read;
        who.chain.push("agent".into());
        assert_eq!(a.original_document(&who), None);
    }
    #[test]
    fn rejects_malformed() {
        let base = json!({"principal_id":"p","resource_id":"r","effect":"allow","action":"read"});
        for (field, value) in [
            ("where", Value::Null),
            ("where", json!({"sql":"true"})),
            ("columns", Value::Null),
            ("columns", json!([])),
            ("where", json!({"all":[]})),
        ] {
            let mut v = base.clone();
            v[field] = value;
            assert!(!serde_json::from_value::<Policy>(v).is_ok_and(|p| p.valid()));
        }
    }
}
