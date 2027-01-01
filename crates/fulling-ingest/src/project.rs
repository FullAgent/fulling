//! Project immutable evidence on publication. Build a pair lazily under
//! both publication locks so callers never choose versions or ACL metadata.
use super::*;
use chrono::{Datelike, Months, NaiveDate, Utc};
use fulling_plans as plans;
use fulling_search as search;

pub(super) async fn project(
    tx: &mut Tx<'_>,
    tenant: &str,
    s: &Source,
    n: i64,
    units: &mut Value,
) -> Result<()> {
    sqlx::query("DELETE FROM fp_sources WHERE tenant=$1 AND $2=ANY(resources)")
        .bind(tenant)
        .bind(&s.resource)
        .execute(&mut **tx)
        .await?;
    let mut sources = vec![];
    for (i, u) in units
        .as_array_mut()
        .ok_or(Error::Invalid)?
        .iter_mut()
        .enumerate()
    {
        let evidence_id = hash(json!([tenant, s.resource, n, i, u["quote_hash"]]).to_string());
        u["evidence_id"] = json!(evidence_id);
        let (text, locator) = if let Some(page) = u["page"].as_u64() {
            (
                u["text"].as_str().unwrap_or_default().to_string(),
                search::Locator::Page { page: page as u32 },
            )
        } else {
            (
                u["fields"].to_string(),
                search::Locator::Row {
                    row_id: (i + 1).to_string(),
                },
            )
        };
        if text.trim().is_empty() || text.len() > 262144 {
            let active:Option<i64>=sqlx::query_scalar("SELECT version FROM search_heads WHERE tenant_id=$1 AND resource_id=$2 AND active FOR UPDATE").bind(tenant).bind(&s.resource).fetch_optional(&mut **tx).await?;
            if let Some(old) = active {
                search::withdraw(tx, tenant, &s.resource, old).await?;
            }
            return Ok(());
        }
        sources.push(search::Source {
            evidence_id,
            text,
            locator,
        });
    }
    search::publish(
        tx,
        search::Publication {
            tenant,
            domain_id: &s.domain,
            resource_id: &s.resource,
            version: n,
            sources: &sources,
        },
    )
    .await?;
    sqlx::query("UPDATE search_heads SET connection_id=$3 WHERE tenant_id=$1 AND resource_id=$2")
        .bind(tenant)
        .bind(&s.resource)
        .bind(&s.connection)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
#[derive(Deserialize)]
struct Fields {
    id: String,
    customer_id: String,
    expires_on: NaiveDate,
    currency: plans::Currency,
    cents: u64,
}
pub(super) fn structured(v: &Value) -> bool {
    serde_json::from_value::<Fields>(v.clone()).is_ok()
}
fn string(v: &Value) -> Result<String> {
    v.as_str().map(String::from).ok_or(Error::Invalid)
}
impl Context<'_> {
    pub async fn prepare(&self, tx: &mut Tx<'_>, ids: &[String; 2]) -> Result<()> {
        let tenant = self.who.tenant();
        let mut ordered = ids.clone();
        ordered.sort();
        for id in &ordered {
            self.auth
                .check(
                    tx,
                    self.who,
                    self.request,
                    Operation::Query,
                    &Access::full(id, Action::Read),
                    None,
                )
                .await?;
            super::read::lock(tx, id).await?;
        }
        let single = ids[0] == ids[1];
        let left = self.snapshot(tx, &ids[0], None).await?;
        let right = self.snapshot(tx, &ids[1], None).await?;
        if left.resource["kind"] != "document" || (!single && right.resource["kind"] != "table") {
            return Err(Error::Invalid);
        }
        let count = left.units.as_array().ok_or(Error::Invalid)?.len()
            + right.units.as_array().ok_or(Error::Invalid)?.len();
        if count > 1000 {
            return Err(Error::Invalid);
        }
        let mut contracts = vec![];
        let mut customers = vec![];
        let mut guards = vec![];
        for (idx, s) in [&left, &right].into_iter().enumerate() {
            if idx == 1 && single {
                break;
            }
            let domain = string(&s.resource["domain_id"])?;
            guards.push(domain.clone());
            let v = s.resource["version"].as_u64().ok_or(Error::Invalid)?;
            let conn:Option<String>=sqlx::query_scalar("SELECT metadata->>'connection' FROM fi_versions WHERE tenant=$1 AND resource=$2 AND version=$3").bind(tenant).bind(&ids[idx]).bind(v as i64).fetch_one(&mut **tx).await?;
            if let Some(c) = conn {
                guards.push(c)
            }
            for u in s.units.as_array().ok_or(Error::Invalid)? {
                if u["review"] != false {
                    return Err(Error::Plan(plans::Error::Unresolved));
                }
                let evidence_id = string(&u["evidence_id"])?;
                if idx == 0 {
                    let f: Fields =
                        serde_json::from_value(u["fields"].clone()).map_err(|_| Error::Invalid)?;
                    let target:Option<(i64,Option<String>)>=sqlx::query_as("SELECT version,region FROM fp_targets WHERE tenant=$1 AND resource=$2 AND id=$3 FOR SHARE").bind(tenant).bind(&ids[0]).bind(&f.id).fetch_optional(&mut **tx).await?;
                    let (version, region) = target.unwrap_or((1, None));
                    contracts.push(plans::Contract {
                        id: f.id,
                        customer_id: f.customer_id,
                        domain: domain.clone(),
                        expires_on: f.expires_on,
                        currency: f.currency,
                        cents: f.cents,
                        evidence_id,
                        version: v,
                        target: (!single).then_some(plans::Target { version, region }),
                    });
                } else {
                    let fields = &u["fields"];
                    customers.push(plans::Customer {
                        id: string(&fields["id"])?,
                        customer_id: string(&fields["customer_id"])?,
                        domain: domain.clone(),
                        region: string(&fields["region"])?,
                        version: v,
                        evidence_id,
                    });
                }
            }
        }
        let today = Utc::now().date_naive();
        let from = NaiveDate::from_ymd_opt(today.year(), 1 + 3 * (today.month0() / 3), 1)
            .ok_or(Error::Invalid)?
            + Months::new(3);
        let snapshot = plans::Snapshot {
            contracts,
            customers,
            from,
            before: from + Months::new(3),
            versions: [
                left.resource["version"].to_string(),
                right.resource["version"].to_string(),
            ],
            complete: true,
            cost_cents: 0,
            threshold_cents: 0,
            budget_cents: 0,
        };
        let unchanged:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM fp_sources WHERE tenant=$1 AND resources=$2 AND snapshot=$3 AND guards=$4)").bind(tenant).bind(ids.as_slice()).bind(json!(snapshot)).bind(&guards).fetch_one(&mut **tx).await?;
        if !unchanged {
            plans::publish(tx, tenant, ids, &snapshot)
                .await
                .map_err(|e| {
                    if e == plans::Error::Invalid {
                        Error::Invalid
                    } else {
                        Error::Storage
                    }
                })?;
            sqlx::query("UPDATE fp_sources SET guards=$3 WHERE tenant=$1 AND resources=$2")
                .bind(tenant)
                .bind(ids.as_slice())
                .bind(guards)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }
}
