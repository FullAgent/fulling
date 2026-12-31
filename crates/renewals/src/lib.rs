//! Exact aggregation over a pre-authorized snapshot of current contracts.
//! The caller resolves fiscal boundaries to integer days in one calendar.
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Currency {
    Cny,
    Usd,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Contract<'a> {
    pub id: &'a str,
    pub customer_key: &'a str,
    pub expires_day: i32,
    pub currency: Currency,
    pub cents: u64,
}

pub struct Account<'a> {
    pub customer_key: &'a str,
    pub region: &'a str,
}

#[derive(Default, Debug)]
pub struct Bucket<'a> {
    pub cents: u128,
    pub contracts: Vec<&'a str>,
}

#[derive(Default, Debug)]
pub struct Report<'a> {
    pub groups: BTreeMap<(&'a str, Currency), Bucket<'a>>,
    pub review: Vec<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    InvalidInterval,
    MissingContractId,
    ConflictingContract,
}

pub fn summarize<'a>(
    contracts: &[Contract<'a>],
    accounts: &[Account<'a>],
    allowed_regions: &BTreeSet<&str>,
    start: i32,
    end: i32,
) -> Result<Report<'a>, Error> {
    if start >= end {
        return Err(Error::InvalidInterval);
    }
    let mut customers = BTreeMap::<_, Vec<_>>::new();
    for a in accounts {
        if !a.customer_key.trim().is_empty() {
            customers.entry(a.customer_key).or_default().push(a.region);
        }
    }
    let mut unique = BTreeMap::new();
    for &c in contracts {
        if c.id.trim().is_empty() {
            return Err(Error::MissingContractId);
        }
        if let Some(previous) = unique.insert(c.id, c) {
            if previous != c {
                return Err(Error::ConflictingContract);
            }
        }
    }
    let mut report = Report::default();
    for c in unique
        .into_values()
        .filter(|c| (start..end).contains(&c.expires_day))
    {
        let regions = customers
            .get(c.customer_key)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // An unresolved match cannot establish a region grant.
        if regions.is_empty() || regions.iter().any(|r| !allowed_regions.contains(r)) {
            continue;
        }
        if let [region] = regions {
            let bucket = report.groups.entry((*region, c.currency)).or_default();
            bucket.cents += u128::from(c.cents);
            bucket.contracts.push(c.id);
        } else {
            report.review.push(c.id);
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: Contract = Contract {
        id: "a",
        customer_key: "1",
        expires_day: 10,
        currency: Currency::Cny,
        cents: 10_000,
    };
    const EAST: Account = Account {
        customer_key: "1",
        region: "East",
    };
    #[test]
    fn bounds_duplicates_and_currency() {
        let rows = [
            BASE,
            BASE,
            Contract {
                id: "b",
                currency: Currency::Usd,
                ..BASE
            },
            Contract {
                id: "c",
                expires_day: 20,
                ..BASE
            },
            Contract {
                id: "d",
                expires_day: 9,
                ..BASE
            },
        ];
        let report = summarize(&rows, &[EAST], &BTreeSet::from(["East"]), 10, 20).unwrap();
        assert_eq!(report.groups.len(), 2);
        assert_eq!(report.groups[&("East", Currency::Cny)].cents, 10_000);
        assert_eq!(report.groups[&("East", Currency::Usd)].contracts, ["b"]);
    }
    #[test]
    fn never_infer_access_from_one_possible_match() {
        let east = BTreeSet::from(["East"]);
        for accounts in [
            vec![],
            vec![
                EAST,
                Account {
                    customer_key: "1",
                    region: "West",
                },
            ],
        ] {
            let report = summarize(&[BASE], &accounts, &east, 10, 20).unwrap();
            assert!(report.groups.is_empty() && report.review.is_empty());
        }
        let report = summarize(&[BASE], &[EAST, EAST], &east, 10, 20).unwrap();
        assert_eq!(report.review, ["a"]);
        assert!(report.groups.is_empty());
    }
    #[test]
    fn conflicting_versions_and_invalid_windows_fail() {
        let rows = [BASE, Contract { cents: 20, ..BASE }];
        assert_eq!(
            summarize(&rows, &[], &BTreeSet::new(), 10, 20).unwrap_err(),
            Error::ConflictingContract
        );
        assert_eq!(
            summarize(&[], &[], &BTreeSet::new(), 20, 20).unwrap_err(),
            Error::InvalidInterval
        );
    }
}
