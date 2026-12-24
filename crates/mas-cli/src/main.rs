//! `mas`: hub, actors, owners' moves and inspection of a tuple space, in one program.

use std::process::ExitCode;

use clap::Parser;
use mas_cli::cli::{self, args::Cli};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("mas: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(cli::run(cli)) {
        Ok(end) => ExitCode::from(end.code()),
        Err(e) => {
            eprintln!("mas: {}", mas_cli::text::block(&e.to_string()));
            if e.is_refused() {
                eprintln!(
                    "The token in your profile is not the newest one, or the hub has to be \
                     started again with the newest hub/server.toml, which has its hash."
                );
            }
            ExitCode::FAILURE
        }
    }
}
