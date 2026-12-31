use fulling_renewals::{summarize, Account, Contract, Currency};
use std::collections::BTreeSet;
fn main() {
    let accounts = ["1", "2", "3", "4", "4"].map(|customer_key| Account {
        customer_key,
        region: "East",
    });
    let contracts = [
        ("1", 100_000, Currency::Cny),
        ("2", 200_000, Currency::Cny),
        ("3", 50_000, Currency::Usd),
        ("4", 80_000, Currency::Cny),
    ]
    .map(|(id, amount, currency)| Contract {
        id,
        customer_key: id,
        expires_day: 45,
        cents: amount * 100,
        currency,
    });
    let report =
        summarize(&contracts, &accounts, &BTreeSet::from(["East"]), 0, 90).expect("valid demo");
    for ((region, currency), bucket) in report.groups {
        println!(
            "{region} {currency:?} {}.{:02} from {:?}",
            bucket.cents / 100,
            bucket.cents % 100,
            bucket.contracts
        );
    }
    println!("Review {:?}", report.review);
}
