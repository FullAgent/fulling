//! Include from a test harness only. Supply the isolated database owner pool.
use chrono::{Duration, Utc};
use fulling_auth::{Action, Auth, Effect, Issued, Policy, Result};
use std::collections::BTreeMap;

pub async fn fixtures(
    owner: &Auth,
    resource: &str,
) -> Result<BTreeMap<(&'static str, &'static str), Issued>> {
    let mut users = BTreeMap::new();
    for tenant in ["tenant_a", "tenant_b"] {
        for (principal, action) in [
            ("reader", Action::Read),
            ("writer", Action::Write),
            ("manager", Action::Manage),
        ] {
            let issued = owner
                .issue(tenant, &[principal], Utc::now() + Duration::minutes(30))
                .await?;
            owner
                .seed(
                    tenant,
                    &Policy {
                        principal_id: principal.into(),
                        resource_id: resource.into(),
                        action,
                        effect: Effect::Allow,
                        columns: None,
                        predicate: None,
                        expires_at: None,
                    },
                    false,
                )
                .await?;
            users.insert((tenant, principal), issued);
        }
    }
    Ok(users)
}
