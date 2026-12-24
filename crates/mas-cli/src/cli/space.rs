//! Operations on the space by hand.

use std::time::Duration;

use mas_core::{OutOpts, Space, Step, Stored};
use mas_vocab::BlobStore;
use serde_json::json;

use super::args::{Blob, Command, Out};
use super::{write_output, End, Output};
use crate::{describe, known, spec, watch, Error, Participant, Result, Span};

fn ms(span: Span) -> u64 {
    u64::try_from(Duration::from(span).as_millis()).unwrap_or(u64::MAX)
}

/// The tuple with its payload, for people.
fn full(stored: &Stored) -> String {
    let mut text = describe::stored(stored);
    if let Ok(payload) = serde_json::to_string_pretty(&stored.tuple.payload) {
        if !stored.tuple.payload.is_null() && payload != "{}" {
            text.push('\n');
            text.push_str(&payload);
        }
    }
    text
}

pub(super) async fn run(p: &Participant, command: Command, out: &Output) -> Result<End> {
    let (space, name) = (p.space(), p.profile.space.as_str());
    match command {
        Command::Out(args) => put(p, args, out).await?,
        Command::Rd { template, wait } => {
            let template = spec::template(name, &template.kind, &template.fields)?;
            let Some(found) = space.rd(&template, wait.into()).await? else {
                return Ok(End::Nothing);
            };
            out.show(&found, || full(&found))?;
        }
        Command::Scan { template, limit } => {
            let template = spec::template(name, &template.kind, &template.fields)?;
            let found = space.scan(&template, limit).await?;
            if out.json {
                out.show(&found, String::new)?;
            } else {
                for tuple in &found.tuples {
                    out.show(tuple, || describe::stored(tuple))?;
                }
                let more = if found.truncated {
                    ", and there are more"
                } else {
                    ""
                };
                tracing::info!(
                    "number of tuples at revision {}: {}{more}",
                    found.rev,
                    found.tuples.len()
                );
            }
        }
        Command::Claim {
            template,
            lease,
            wait,
        } => {
            let template = spec::template(name, &template.kind, &template.fields)?;
            let claimed = space.claim(&template, lease.into(), wait.into()).await?;
            let Some(claimed) = claimed else {
                return Ok(End::Nothing);
            };
            out.show(&claimed, || {
                format!(
                    "claimed tuple {} with fence {}\n{}",
                    claimed.id(),
                    claimed.fence,
                    full(&claimed.tuple)
                )
            })?;
        }
        Command::Renew { claim, lease } => {
            let lease = space.renew(claim.id, claim.fence, lease.into()).await?;
            out.show(&lease, || {
                format!("claimed until {}", describe::time(lease.expires_at))
            })?;
        }
        Command::Release { claim, reason } => {
            space.release(claim.id, claim.fence, &reason).await?;
            out.show(&json!({ "released": claim.id }), || {
                format!("gave back tuple {}", claim.id)
            })?;
        }
        Command::Fail { claim, reason } => {
            space.fail(claim.id, claim.fence, &reason).await?;
            out.show(&json!({ "failed": claim.id }), || {
                format!("gave back tuple {} as failed", claim.id)
            })?;
        }
        Command::Step { file, wait } => {
            let step: Step = spec::read_json(&file)?;
            let Some(commit) = space.step(&step, wait.into()).await? else {
                return Ok(End::Nothing);
            };
            out.show(&commit, || {
                let mut text = format!("revision {}", commit.rev);
                for tuple in &commit.taken {
                    text.push_str(&format!("\n  consumed {}", describe::tuple(tuple)));
                }
                for new in &commit.outs {
                    let what = if new.created { "put out" } else { "there was" };
                    text.push_str(&format!("\n  {what} {}", describe::tuple(&new.tuple)));
                }
                text
            })?;
        }
        Command::Watch { kind, fields, from } => {
            let kinds = kind.map_or_else(watch::interesting_kinds, |kind| vec![kind]);
            let templates = kinds
                .iter()
                .map(|kind| spec::template(name, kind, &fields))
                .collect::<Result<Vec<_>>>()?;
            let cancel = crate::stop_token(false)?;
            // A reader that has gone away is a normal end.
            let show = |event: &mas_core::Event| out.show(event, || describe::event(event)).is_ok();
            watch::watch(space, templates, from, &cancel, show).await?;
        }
        Command::Info => {
            let info = p.confirm().await?;
            let json = json!({
                "space_id": info.space_id, "rev": info.rev, "principal": info.principal,
                "url": p.profile.url,
            });
            out.show(&json, || {
                let who = &info.principal;
                let owner = who.owner.as_deref();
                let owner = owner.map_or_else(String::new, |o| format!(", acting for {o}"));
                format!(
                    "{} ({}{owner}) in space {} at {}, revision {}",
                    who.name, who.role, info.space_id, p.profile.url, info.rev
                )
            })?;
        }
        Command::Log { from, limit } => {
            for record in space.log(from, limit).await? {
                out.show(&record, || {
                    let events: Vec<_> = record.events().collect();
                    if events.is_empty() {
                        let who = record.principal.as_deref().unwrap_or("the hub");
                        let at = describe::time(record.at);
                        return format!("{:>6} {at} {who}: {:?}", record.rev, record.op);
                    }
                    let lines: Vec<_> = events.iter().map(describe::event).collect();
                    lines.join("\n")
                })?;
            }
        }
        Command::Blob(Blob::Put { file }) => {
            let digest = p.blobs().put(&spec::read_input(&file)?).await?;
            // In full, whatever the settings: it is what one needs to get the blob back.
            out.line(&if out.json {
                json!({ "digest": digest }).to_string()
            } else {
                digest.to_string()
            })?;
        }
        Command::Blob(Blob::Get { digest, output }) => {
            let digest = digest
                .parse()
                .map_err(|e| Error::new(format!("{digest:?}: {e}")))?;
            write_output(&output, &p.blobs().get(&digest).await?)?;
        }
        _ => return Err(Error::new("not an operation on the space")),
    }
    Ok(End::Done)
}

async fn put(p: &Participant, args: Out, out: &Output) -> Result<()> {
    let mut tuple = spec::tuple(&p.profile.space, &args.kind, &args.fields)?;
    if let Some(payload) = &args.payload {
        tuple.payload = match payload.strip_prefix('@') {
            Some(file) => spec::read_json(file)?,
            None => serde_json::from_str(payload)
                .map_err(|e| Error::new(format!("the payload is not JSON: {e}")))?,
        };
    }
    let own_key = if args.unchecked {
        None
    } else {
        known::check(&tuple)?
    };
    let opts = OutOpts {
        dedup: args.dedup.or(own_key),
        ttl_ms: args.ttl.map(ms),
        max_attempts: args.max_attempts,
        ..OutOpts::new()
    };
    let done = p.space().out(tuple, opts).await?;
    out.show(&done, || {
        let what = if done.created {
            "put out"
        } else {
            "there was one with the same key already:"
        };
        format!("{what} {}", describe::tuple(&done.tuple))
    })
}
