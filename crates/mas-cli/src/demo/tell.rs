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
    /// What was put out last.
    last: Cell<Last>,
}

#[derive(Clone, Copy, PartialEq)]
enum Last {
    /// Nothing, or an empty line.
    Gap,
    Title,
    Text,
}

impl Teller {
    pub(super) fn new(verbose: bool) -> Self {
        Teller {
            begun: Instant::now(),
            steps: 0,
            verbose,
            last: Cell::new(Last::Gap),
        }
    }

    pub(super) fn seconds(&self) -> f64 {
        self.begun.elapsed().as_secs_f64()
    }

    fn put(&self, text: &str, what: Last) -> Told {
        let is_apart = text.ends_with('\n');
        self.last.set(if is_apart { Last::Gap } else { what });
        let mut out = std::io::stdout().lock();
        let put = writeln!(out, "{}", block(text)).and_then(|()| out.flush());
        Ok(put.map_err(|e| Error::new(format!("standard output: {e}")))?)
    }

    /// A line break, unless there is an empty line already.
    fn gap(&self) -> &'static str {
        match self.last.get() {
            Last::Gap => "",
            Last::Title | Last::Text => "\n",
        }
    }

    /// With long commit ids and digests cut, unless everything is to be told.
    pub(super) fn short(&self, text: &str) -> String {
        if self.verbose {
            text.into()
        } else {
            abbreviate(text)
        }
    }

    /// The title of the next step.
    pub(super) fn step(&mut self, title: &str) -> Told {
        self.steps += 1;
        let title = format!(
            "{}{}. {title}  [{:.0} s]",
            self.gap(),
            self.steps,
            self.seconds()
        );
        self.put(&title, Last::Title)
    }

    pub(super) fn title(&self, title: &str) -> Told {
        self.put(title, Last::Title)
    }

    pub(super) fn paragraph(&self, text: &str) -> Told {
        let gap = match self.last.get() {
            Last::Text => "\n",
            Last::Gap | Last::Title => "",
        };
        let text = wrap(&self.short(text), WIDTH, INDENT);
        self.put(&format!("{gap}{text}"), Last::Text)
    }

    /// A text with line breaks of its own, below a line that says what it is.
    pub(super) fn block(&self, caption: &str, text: &str) -> Told {
        let lines = text.trim_end().lines();
        let lines: Vec<_> = lines
            .map(|l| format!("{INDENT}  {l}").trim_end().to_owned())
            .collect();
        let caption = wrap(caption, WIDTH, INDENT);
        let gap = self.gap();
        self.put(
            &format!("{gap}{caption}\n\n{}\n", lines.join("\n")),
            Last::Text,
        )
    }

    pub(super) fn table<const N: usize>(&self, caption: &str, rows: &[[String; N]]) -> Told {
        let short = |cells: &[String; N]| cells.iter().map(|c| self.short(c)).collect();
        let rows: Vec<Vec<String>> = rows.iter().map(short).collect();
        self.block(caption, &table(&rows))
    }
}
