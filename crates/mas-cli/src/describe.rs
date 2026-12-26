//! One-line descriptions of tuples and events.

use mas_core::{Event, EventKind, Stored, Timestamp, Value};
use mas_vocab::{kinds, Kind, NONE};

use crate::text::{abbreviate, one_line};

/// Longest piece of free text shown.
const EXCERPT: usize = 160;

/// A point in time in UTC.
pub fn time(t: Timestamp) -> String {
    let time = chrono::DateTime::from_timestamp_millis(t.0);
    time.map_or_else(
        || t.0.to_string(),
        |t| t.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

/// The first line of a text, cut to a bearable length and safe within a line.
pub fn excerpt(text: &str) -> String {
    let line = text.trim().lines().next().unwrap_or_default();
    let mut shown: String = line.chars().take(EXCERPT).collect();
    if shown.len() < text.trim().len() {
        shown.push('…');
    }
    one_line(&shown)
}

/// `kind #id field=value …` on one line, with long digests cut and absent values left out.
pub fn tuple(stored: &Stored) -> String {
    let t = &stored.tuple;
    let mut line = format!("{} #{}", t.kind, stored.id());
    for (name, value) in &t.fields {
        if *value != Value::from(NONE) {
            line.push_str(&format!(" {name}={value}"));
        }
    }
    // Free text that says more than the fields do.
    let text = match t.kind.as_str() {
        kinds::Rejection::KIND => "detail",
        kinds::Question::KIND | kinds::Problem::KIND => "text",
        kinds::Patch::KIND | kinds::Report::KIND => "summary",
        kinds::Ticket::KIND | kinds::Job::KIND | kinds::FollowUp::KIND => "title",
        _ => "",
    };
    if let Some(text) = t.payload.get(text).and_then(|v| v.as_str()) {
        if !text.trim().is_empty() {
            line.push_str(&format!(": {}", excerpt(text)));
        }
    }
    abbreviate(&one_line(&line))
}

/// A tuple with who wrote it and in what state it is.
pub fn stored(s: &Stored) -> String {
    let e = &s.envelope;
    let mut line = format!("{} by {} at {}", tuple(s), e.author, time(e.created_at));
    if let Some(lease) = &e.lease {
        line.push_str(&format!(
            ", claimed by {} until {}",
            lease.holder,
            time(lease.expires_at)
        ));
    }
    if e.attempt > 0 {
        line.push_str(&format!(
            ", {} of {} attempts failed",
            e.attempt, e.max_attempts
        ));
    }
    if e.dead {
        line.push_str(", given up");
    }
    one_line(&line)
}

/// `revision time who did what`.
pub fn event(e: &Event) -> String {
    let who = e.principal.as_deref().unwrap_or("the hub");
    let lease = e.lease.as_ref().map(|l| l.holder.as_str());
    let attempts = e.tuple.envelope.attempt;
    let what = match e.kind {
        EventKind::Out => "put out".to_owned(),
        EventKind::Taken => "consumed".into(),
        EventKind::Claimed => format!("claimed (attempt {})", attempts + 1),
        EventKind::Released => "gave back".into(),
        EventKind::Failed => "failed at".into(),
        EventKind::Expired => format!("ended the lease of {} on", lease.unwrap_or("somebody")),
        EventKind::Dead => "gave up".into(),
        EventKind::Ttl => "removed as outdated".into(),
    };
    let mut line = format!(
        "{:>6} {} {who} {what} {}",
        e.rev,
        time(e.at),
        tuple(&e.tuple)
    );
    if let Some(reason) = &e.reason {
        line.push_str(&format!(" ({})", excerpt(&abbreviate(reason))));
    }
    one_line(&line)
}
