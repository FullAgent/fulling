use super::*;

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Rule {
    cron: String,
    timezone: String,
}
impl Rule {
    pub(super) async fn parse(tx: &mut Tx<'_>, intent: &str) -> Result<Option<Self>> {
        let Some(rule) = intent.strip_prefix("schedule ") else {
            return Ok(None);
        };
        let (cron, timezone) = rule.rsplit_once(' ').ok_or(Error::Invalid)?;
        let fields: Vec<_> = cron.split(' ').collect();
        if !matches!(fields.as_slice(), [_, _, "*", "*", _])
            || ![59, 23, 31, 12, 6].into_iter().zip(fields).all(|(max, x)| {
                x == "*"
                    || x.parse::<u8>()
                        .is_ok_and(|v| v <= max && x == v.to_string())
            })
            || !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT FROM pg_timezone_names WHERE name=$1)",
            )
            .bind(timezone)
            .fetch_one(&mut **tx)
            .await?
        {
            return Err(Error::Invalid);
        }
        Ok(Some(Self {
            cron: cron.into(),
            timezone: timezone.into(),
        }))
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    name: String,
    plan_id: String,
    digest: String,
    approval_id: String,
    cron: String,
    timezone: String,
}

pub(super) async fn guards(tx: &mut Tx<'_>, tenant: &str, p: &Plan) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT guards FROM fp_sources WHERE tenant=$1 AND resources=$2 FOR SHARE",
    )
    .bind(tenant)
    .bind(p.resources.as_slice())
    .fetch_one(&mut **tx)
    .await?)
}

pub struct Batch {
    pub id: String,
    p: Plan,
    pub slot: DateTime<Utc>,
    scope: String,
    guards: Vec<String>,
}
impl Batch {
    pub fn resources(&self) -> &[String; 2] {
        &self.p.resources
    }
    pub fn credential(&self) -> Uuid {
        self.p.credential
    }
    pub async fn fail(&self, tx: &mut Tx<'_>, tenant: &str, pause: bool) -> Result<()> {
        sqlx::query("INSERT INTO fp_batches(tenant,id,slot) VALUES($1,$2,$3)")
            .bind(tenant)
            .bind(&self.id)
            .bind(self.slot)
            .execute(&mut **tx)
            .await?;
        if pause {
            sqlx::query("UPDATE fp_flows SET state='paused' WHERE tenant=$1 AND id=$2")
                .bind(tenant)
                .bind(&self.id)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }
}
impl Service<'_> {
    async fn allow(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        id: &str,
        action: Action,
    ) -> Result<Version> {
        Ok(self
            .auth
            .check(
                tx,
                w,
                self.request,
                Operation::Query,
                &Access::full(id, action),
                None,
            )
            .await?)
    }
    pub(super) async fn flow_scope(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        p: &Plan,
    ) -> Result<String> {
        let guards = guards(tx, w.tenant(), p).await?;
        self.bound_scope(tx, w, p, &guards).await
    }
    async fn bound_scope(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        p: &Plan,
        guards: &[String],
    ) -> Result<String> {
        let mut versions = vec![
            self.allow(tx, w, "workflows", Action::Write).await?,
            self.allow(tx, w, "datasets", Action::Write).await?,
        ];
        for id in p.resources.iter().chain(guards) {
            versions.push(self.allow(tx, w, id, Action::Read).await?)
        }
        hash(&versions)
    }
    pub async fn workflow(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        id: &str,
        k: &str,
        body: &[u8],
    ) -> Result<Value> {
        let t = w.tenant();
        if !id.is_empty() {
            self.allow(tx, w, "workflows", Action::Manage).await?;
            key(tx, w, "/workflows/delete", k, &id).await?;
            if sqlx::query("UPDATE fp_flows SET state='stopped' WHERE tenant=$1 AND id=$2")
                .bind(t)
                .bind(id)
                .execute(&mut **tx)
                .await?
                .rows_affected()
                == 0
            {
                return Err(Error::Denied);
            }
            return Ok(Value::Null);
        }
        let r: Schedule = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
        let (id, fresh) = key(tx, w, "/workflows", k, &r).await?;
        let mut p = load(tx, t, &r.plan_id).await?;
        let scope = self.flow_scope(tx, w, &p).await?;
        if p.credential != w.credential()
            || r.name.trim().is_empty()
            || p.schedule.as_ref()
                != Some(&Rule {
                    cron: r.cron,
                    timezone: r.timezone,
                })
            || p.ticket != r.approval_id
        {
            return Err(Error::Denied);
        }
        if fresh {
            let (a, s) = self.analyze(tx, w, &mut p).await?;
            p.check(&r.digest, &a)?;
            if !p.ready(&a) || p.used.is_some() {
                return Err(Error::Conflict);
            }
            self.verify(tx, t, &p, &s).await?;
            p.used = Some(id.clone());
            p.save(tx, t).await?;
            sqlx::query("INSERT INTO fp_flows(tenant,id,plan,scope,guards) VALUES($1,$2,$3,$4,$5)")
                .bind(t)
                .bind(&id)
                .bind(&p.id)
                .bind(scope)
                .bind(guards(tx, t, &p).await?)
                .execute(&mut **tx)
                .await?;
        }
        let status: String =
            sqlx::query_scalar("SELECT state FROM fp_flows WHERE tenant=$1 AND id=$2")
                .bind(t)
                .bind(&id)
                .fetch_one(&mut **tx)
                .await?;
        Ok(json!({"id":id,"name":r.name,"kind":"workflow","version":1,"status":status}))
    }
    // Claim and publication share a transaction. A lost connection rolls back both.
    pub async fn claim(&self, tx: &mut Tx<'_>, t: &str) -> Result<Option<Batch>> {
        type Due = (String, String, String, Vec<String>, DateTime<Utc>);
        let row:Option<Due>=sqlx::query_as("WITH next AS (SELECT id,due AS slot FROM fp_flows WHERE tenant=$1 AND state='active' AND due<=statement_timestamp() ORDER BY due LIMIT 1 FOR UPDATE SKIP LOCKED)
 UPDATE fp_flows f SET due=date_trunc('minute',statement_timestamp())+interval '1 minute' FROM next WHERE tenant=$1 AND f.id=next.id RETURNING f.id,plan,scope,guards,next.slot").bind(t).fetch_optional(&mut **tx).await?;
        let Some((id, plan, scope, guards, slot)) = row else {
            return Ok(None);
        };
        if sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT FROM fp_batches WHERE tenant=$1 AND id=$2 AND slot=$3)",
        )
        .bind(t)
        .bind(&id)
        .bind(slot)
        .fetch_one(&mut **tx)
        .await?
        {
            return Ok(None);
        }
        let p = load(tx, t, &plan).await?;
        let rule = p.schedule.as_ref().ok_or(Error::Invalid)?;
        let local:Vec<i32>=sqlx::query_scalar("SELECT ARRAY[extract(minute FROM d)::int,extract(hour FROM d)::int,0,0,extract(dow FROM d)::int] FROM (SELECT timezone($1,$2::timestamptz) d) s").bind(&rule.timezone).bind(slot).fetch_one(&mut **tx).await?;
        if !rule
            .cron
            .split(' ')
            .zip(local)
            .all(|(x, v)| x == "*" || x == v.to_string())
        {
            return Ok(None);
        }
        Ok(Some(Batch {
            id,
            p,
            slot,
            scope,
            guards,
        }))
    }
    pub async fn refresh(&self, tx: &mut Tx<'_>, w: &Identity, b: &mut Batch) -> Result<()> {
        let t = w.tenant();
        let p = &mut b.p;
        if p.used.as_ref() != Some(&b.id)
            || p.write
            || !p.approvals.contains_key(&Purpose::Write)
            || b.scope != self.flow_scope(tx, w, p).await?
            || b.guards != guards(tx, t, p).await?
        {
            return Err(Error::Denied);
        }
        p.digest.clear();
        let (a, s) = self.analyze(tx, w, p).await?;
        self.verify(tx, t, p, &s).await?;
        if a.rows.is_empty() || a.view["unresolved"] != json!([]) {
            return Err(Error::Unresolved);
        }
        sqlx::query("INSERT INTO fp_batches VALUES($1,$2,$3,$4,$5)")
            .bind(t)
            .bind(&b.id)
            .bind(b.slot)
            .bind(Json(s))
            .bind(Json(a.rows))
            .execute(&mut **tx)
            .await?;
        sqlx::query("UPDATE fp_flows SET latest=$3 WHERE tenant=$1 AND id=$2 AND (latest IS NULL OR latest<$3)")
            .bind(t)
            .bind(&b.id)
            .bind(b.slot)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Board {
    name: String,
    dataset_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_process_id: Option<String>,
    widgets: Vec<Widget>,
    #[serde(default)]
    revision: i64,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Widget {
    id: String,
    r#type: String,
    fields: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    base_revision: i64,
    ops: Vec<Edit>,
}
#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Edit {
    Rename { name: String },
    SetWidgets { widgets: Vec<Widget> },
}
impl Service<'_> {
    async fn dataset(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        ds: &str,
    ) -> Result<(String, Vec<Value>, String)> {
        let plan = ds.strip_prefix("saved_").ok_or(Error::Invalid)?;
        let mut viewer = vec![self.allow(tx, w, "datasets", Action::Read).await?];
        type Published = (
            String,
            Json<Plan>,
            Vec<String>,
            String,
            Json<Vec<Value>>,
            String,
            String,
            Json<Snapshot>,
        );
        let (id,Json(p),guards,state,rows,slot,scope,Json(snapshot)):Published=sqlx::query_as(
 "SELECT f.id,p.body,f.guards,f.state,b.rows,extract(epoch FROM b.slot)::bigint::text,f.scope,b.snapshot
 FROM fp_flows f JOIN fp_plans p ON p.tenant=f.tenant AND p.id=f.plan
 JOIN fp_batches b ON b.tenant=f.tenant AND b.id=f.id AND b.slot=f.latest
 WHERE f.tenant=$1 AND f.plan=$2 FOR SHARE OF f")
 .bind(w.tenant()).bind(plan).fetch_optional(&mut **tx).await?.ok_or(Error::Denied)?;
        if state == "paused" || rows.0.is_empty() {
            return Err(Error::Denied);
        }
        let owner = self.auth.resume_job(tx, w.tenant(), p.credential).await?;
        if scope != self.bound_scope(tx, &owner, &p, &guards).await? {
            return Err(Error::Denied);
        }
        self.verify(tx, w.tenant(), &p, &snapshot).await?;
        for r in p.resources.iter().chain(&guards) {
            viewer.push(self.allow(tx, w, r, Action::Read).await?);
        }
        Ok((id, rows.0, hash(&(slot, viewer))?))
    }
    pub async fn page(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        ds: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Value> {
        let (_, rows, slot) = self.dataset(tx, w, ds).await?;
        let n = limit.unwrap_or(20);
        if !(1..=100).contains(&n) {
            return Err(Error::Invalid);
        }
        let token = |i: usize| hash(&(w.credential(), ds, &slot, i));
        let start = match cursor {
            None => 0,
            Some(c) => (1..rows.len())
                .find(|i| token(*i).as_deref() == Ok(c))
                .ok_or(Error::Expired)?,
        };
        let end = rows.len().min(start + n as usize);
        let mut v = json!({"items":rows[start..end]});
        if end < rows.len() {
            v["next_cursor"] = json!(token(end)?)
        }
        Ok(v)
    }
    pub async fn board(
        &self,
        tx: &mut Tx<'_>,
        w: &Identity,
        id: &str,
        k: &str,
        body: &[u8],
    ) -> Result<Value> {
        let t = w.tenant();
        self.allow(
            tx,
            w,
            "dashboards",
            if k.is_empty() {
                Action::Read
            } else {
                Action::Write
            },
        )
        .await?;
        let create = id.is_empty();
        let (mut b, id, fresh) = if create {
            let b: Board = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
            let (id, fresh) = key(tx, w, "/dashboards", k, &b).await?;
            (b, id, fresh)
        } else {
            let Json(mut b): Json<Board> = sqlx::query_scalar(
                "SELECT body FROM fp_boards WHERE tenant=$1 AND id=$2 FOR UPDATE",
            )
            .bind(t)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Error::Denied)?;
            let mut fresh = false;
            if !k.is_empty() {
                let patch: Patch = serde_json::from_slice(body).map_err(|_| Error::Invalid)?;
                if patch.ops.is_empty() || patch.base_revision < 1 {
                    return Err(Error::Invalid);
                }
                fresh = key(tx, w, &format!("/dashboards/{id}"), k, &patch).await?.1;
                if fresh {
                    if patch.base_revision != b.revision {
                        return Err(Error::Revision);
                    }
                    for edit in patch.ops {
                        match edit {
                            Edit::Rename { name } => b.name = name,
                            Edit::SetWidgets { widgets } => b.widgets = widgets,
                        }
                    }
                    b.revision += 1;
                }
            }
            (b, id.to_string(), fresh)
        };
        let (flow, rows, _) = self.dataset(tx, w, &b.dataset_id).await?;
        let mut ids = BTreeSet::new();
        if b.name.trim().is_empty()
            || b.widgets.is_empty()
            || b.source_process_id.as_ref().is_some_and(|x| *x != flow)
            || b.widgets.iter().any(|x| {
                let fields = &x.fields;
                x.id.trim().is_empty()
                    || !ids.insert(&x.id)
                    || fields.is_empty()
                    || fields
                        .iter()
                        .any(|f| f == "evidence" || rows[0].get(f).is_none())
                    || match x.r#type.as_str() {
                        "table" => false,
                        "metric" => fields != &["amount"],
                        "bar" | "line" => {
                            fields.len() != 2
                                || !matches!(fields[0].as_str(), "region" | "currency")
                                || fields[1] != "amount"
                        }
                        _ => true,
                    }
            })
        {
            return Err(Error::Invalid);
        }
        if create {
            b.revision = 1;
            if fresh {
                sqlx::query("INSERT INTO fp_boards VALUES($1,$2,$3)")
                    .bind(t)
                    .bind(&id)
                    .bind(Json(&b))
                    .execute(&mut **tx)
                    .await?;
            }
            return Ok(
                json!({"id":id,"kind":"dashboard","status":"ready","version":1,"name":b.name}),
            );
        }
        if fresh {
            sqlx::query("UPDATE fp_boards SET body=$3 WHERE tenant=$1 AND id=$2")
                .bind(t)
                .bind(id)
                .bind(Json(&b))
                .execute(&mut **tx)
                .await?;
        }
        Ok(json!(b))
    }
}
