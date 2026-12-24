//! Who worked for whom, and on whose account.

use std::collections::BTreeMap;

use mas_core::Space;
use mas_vocab::kinds::Usage;
use mas_vocab::{scan_pages, Kind};
use serde::Serialize;

use crate::text::{table, wrap};
use crate::Result;

/// Tuples read at once.
const PAGE: usize = 10_000;

/// Printed with every ledger.
pub const CAVEAT: &str = "These numbers are reported by the workers themselves; nothing here \
                          proves them. On a subscription the cost is an estimate at list \
                          prices, not a charge.";

/// The sum over all runs of the same person, realm, provider and billing path.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Entry {
    /// Who paid.
    pub person: String,
    /// The realm worked in, which need not be the person's own.
    pub realm: String,
    /// Model provider.
    pub provider: String,
    /// `subscription`, `api` or `mock`.
    pub billing_path: String,
    /// Runs of an agent.
    pub runs: u64,
    /// Input tokens, cached ones included.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Time the agents ran, in milliseconds.
    pub wall_ms: u64,
    /// The sum of the costs that are known, or `None` if none is.
    pub cost_usd: Option<f64>,
    /// Runs without a known cost.
    pub runs_without_cost: u64,
}

/// Adds up all `usage` tuples. Those that do not follow the vocabulary are counted in the
/// second part of the result.
pub async fn ledger(space: &(impl Space + ?Sized), name: &str) -> Result<(Vec<Entry>, usize)> {
    let found = scan_pages(space, &Usage::template_in(name), PAGE).await?;
    let mut entries = BTreeMap::<_, Entry>::new();
    for usage in found.items {
        let u = usage.item;
        let key = (
            u.person.clone(),
            u.realm.clone(),
            u.provider.clone(),
            u.billing_path.clone(),
        );
        let e = entries.entry(key).or_insert_with(|| Entry {
            person: u.person,
            realm: u.realm,
            provider: u.provider,
            billing_path: u.billing_path,
            ..Entry::default()
        });
        e.runs += 1;
        e.input_tokens = e.input_tokens.saturating_add(u.input_tokens);
        e.output_tokens = e.output_tokens.saturating_add(u.output_tokens);
        e.wall_ms = e.wall_ms.saturating_add(u.wall_ms);
        match u.cost_usd {
            Some(cost) => e.cost_usd = Some(e.cost_usd.unwrap_or(0.0) + cost),
            None => e.runs_without_cost += 1,
        }
    }
    Ok((entries.into_values().collect(), found.malformed.len()))
}

/// The ledger as a table, with [`CAVEAT`] below it.
pub fn render(entries: &[Entry]) -> String {
    let heading = [
        "person", "realm", "provider", "billing", "runs", "input", "output", "time", "cost",
    ];
    let mut rows = vec![heading.map(String::from).to_vec()];
    for e in entries {
        let cost = match (e.cost_usd, e.runs_without_cost) {
            (None, _) => "unknown".into(),
            (Some(cost), 0) => format!("${cost:.2}"),
            (Some(cost), n) => format!("${cost:.2} + {n} unknown"),
        };
        rows.push(vec![
            e.person.clone(),
            e.realm.clone(),
            e.provider.clone(),
            e.billing_path.clone(),
            e.runs.to_string(),
            e.input_tokens.to_string(),
            e.output_tokens.to_string(),
            format!("{}.{}s", e.wall_ms / 1000, e.wall_ms % 1000 / 100),
            cost,
        ]);
    }
    let caveat = wrap(CAVEAT, 80, "");
    format!("{}\n{caveat}", table(&rows))
}
