//! Paragraphs and tables on standard output.

use std::cell::Cell;
use std::io::Write;
use std::time::Instant;

use super::history::Told;
use crate::text::{abbreviate, block, table, wrap};
use crate::Error;

const WIDTH: usize = 96;
const INDENT: &str = "   ";

pub(super) struct Teller {
    begun: Instant,
    steps: usize,
    verbose: bool,
    /// Whether the last line was an empty one.
    apart: Cell<bool>,
}

impl Teller {
    pub(super) fn new(verbose: bool) -> Self {
        Teller {
            begun: Instant::now(),
            steps: 0,
            verbose,
            apart: Cell::new(false),
        }
    }

    pub(super) fn seconds(&self) -> f64 {
        self.begun.elapsed().as_secs_f64()
    }

    fn put(&self, text: &str) -> Told {
        self.apart.set(text.ends_with('\n'));
        let mut out = std::io::stdout().lock();
        let put = writeln!(out, "{}", block(text)).and_then(|()| out.flush());
        Ok(put.map_err(|e| Error::new(format!("standard output: {e}")))?)
    }

    /// A line break, unless there is an empty line already.
    fn gap(&self) -> &'static str {
        if self.apart.get() {
            ""
        } else {
            "\n"
        }
    }

    fn short(&self, text: &str) -> String {
        if self.verbose {
            text.into()
        } else {
            abbreviate(text)
        }
    }

    /// The title of the next step.
    pub(super) fn step(&mut self, title: &str) -> Told {
        self.steps += 1;
        self.put(&format!(
            "{}{}. {title}  [{:.0} s]",
            self.gap(),
            self.steps,
            self.seconds()
        ))
    }

    pub(super) fn title(&self, title: &str) -> Told {
        self.put(title)
    }

    pub(super) fn paragraph(&self, text: &str) -> Told {
        self.put(&wrap(&self.short(text), WIDTH, INDENT))
    }

    /// A text with line breaks of its own, below a line that says what it is.
    pub(super) fn block(&self, caption: &str, text: &str) -> Told {
        let lines = text.trim_end().lines();
        let lines: Vec<_> = lines
            .map(|l| format!("{INDENT}  {l}").trim_end().to_owned())
            .collect();
        let caption = wrap(caption, WIDTH, INDENT);
        let gap = self.gap();
        self.put(&format!("{gap}{caption}\n\n{}\n", lines.join("\n")))
    }

    pub(super) fn table<const N: usize>(&self, caption: &str, rows: &[[String; N]]) -> Told {
        let short = |cells: &[String; N]| cells.iter().map(|c| self.short(c)).collect();
        let rows: Vec<Vec<String>> = rows.iter().map(short).collect();
        self.block(caption, &table(&rows))
    }
}
