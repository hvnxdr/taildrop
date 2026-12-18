//! `taildrop completions`: generate shell completion scripts.

use clap::CommandFactory;
use clap_complete::Shell;

use crate::cli::Cli;
use crate::exit::CliResult;

pub fn run(shell: Shell) -> CliResult<()> {
    let mut command = Cli::command();
    clap_complete::generate(shell, &mut command, "taildrop", &mut std::io::stdout());
    Ok(())
}
