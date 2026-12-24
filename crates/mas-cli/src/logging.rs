//! Log lines on standard error.

use std::fmt;
use std::io::IsTerminal;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

use crate::text::{abbreviate, one_line};

/// `HH:MM:SS message field=value`, in UTC, with the level if it is not `INFO`.
struct Line {
    verbose: bool,
}

impl<S, N> FormatEvent<S, N> for Line
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let level = *event.metadata().level();
        let own = event.metadata().target().starts_with("mas_");
        if !own && level > Level::WARN {
            return Ok(());
        }
        let mut text = String::new();
        ctx.format_fields(Writer::new(&mut text), event)?;
        // Reasons and summaries come from others, among them agents.
        let text = one_line(&text.replace('\n', "; "));
        let text = if self.verbose {
            text
        } else {
            abbreviate(&text)
        };
        let time = chrono::Utc::now().format("%H:%M:%S");
        if level == Level::INFO {
            writeln!(writer, "{time} {text}")
        } else {
            writeln!(writer, "{time} {level} {text}")
        }
    }
}

/// Sends the log to standard error. `verbose` adds debug output and shows digests in full.
/// Does nothing if there is a log already.
pub fn init(verbose: bool) {
    let level = if verbose { Level::DEBUG } else { Level::INFO };
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_max_level(level)
        .event_format(Line { verbose })
        .try_init();
}
