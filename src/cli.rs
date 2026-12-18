//! Command-line interface.
//!
//! Defines the full `tack` command surface and dispatches to the command
//! implementations in [`crate::commands`]:
//!
//! ```text
//! tack init
//! tack update [INPUT]
//! tack fetch [INPUT]
//! tack ls
//! tack ls INPUT[/PATH]
//! tack show OUTPUT
//! tack show --rendered OUTPUT
//! tack validate
//! tack check
//! tack status
//! tack render --out DIR
//! tack sync [--force]
//! ```
//!
//! Only `update` and `fetch` may access the network.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use crate::commands::{self, Options};

/// Parse command-line arguments for the `tack` binary.
#[derive(Debug, Parser)]
#[command(
    name = "tack",
    version,
    about = "Pinned assets, fastened into place: manage pinned inputs reconciled into exact project-relative outputs"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// One `tack` subcommand.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a new `tack` configuration
    Init,
    /// Resolve and lock inputs into `tack.lock`
    Update {
        /// Limit the update to one named input
        input: Option<String>,
    },
    /// Fetch inputs into the local cache without changing state files
    Fetch {
        /// Limit the fetch to one named input
        input: Option<String>,
    },
    /// List configured outputs, or browse a materialized input as INPUT[/PATH]
    Ls {
        /// Input selector of the form INPUT[/PATH]
        target: Option<String>,
    },
    /// Show an output's source bytes or, with --rendered, its patched form
    Show {
        /// Show the patched output instead of the source
        #[arg(long)]
        rendered: bool,
        /// Output name to show
        output: String,
    },
    /// Validate the configuration and state files
    Validate,
    /// Report pending changes without writing anything
    Check,
    /// Summarize lock, manifest, and working tree state
    Status,
    /// Render outputs into a directory without touching the project
    Render {
        /// Destination directory for the rendered tree
        #[arg(long)]
        out: PathBuf,
    },
    /// Apply pending changes to the project
    Sync {
        /// Overwrite hand-edited managed files and remove locally added
        /// files instead of reporting them
        #[arg(long)]
        force: bool,
    },
}

/// Run one command against the current project, returning the exit code.
pub fn run(cli: Cli) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()
        .map_err(|err| anyhow::anyhow!("failed to determine the working directory: {err}"))?;
    let cache_root = crate::input::git::default_cache_root();
    let root = match cli.command {
        Command::Init => cwd.clone(),
        _ => commands::find_root(&cwd)?,
    };
    let options = Options {
        root,
        cache_root,
        palette: crate::ui::Palette::stdout(),
    };
    commands::execute(cli.command, &options)
}
