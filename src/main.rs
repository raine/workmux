mod agent_display;
mod agent_error;
mod agent_identity;
mod agent_owner;
mod agent_setup;
mod agent_staleness;
mod claude;
mod cli;
mod cmd;
mod command;
mod config;
mod creation_time;
mod frozen_config;
mod git;
mod github;
mod gitlab;
mod jj;
mod llm;
mod logger;
mod markdown;
mod multiplexer;
mod naming;
mod nerdfont;
mod notifications;
mod prompt;
mod remote;
mod sandbox;
mod shell;
mod skills;
mod spinner;
mod state;
mod template;
#[cfg(test)]
mod test_support;
mod tips;
mod tmux_style;
mod ui;
mod util;
mod workflow;
mod xdg;

use anyhow::Result;
use tracing::{debug, error};

fn main() -> Result<()> {
    let log_guard = logger::init()?;
    debug!(
        args = ?std::env::args().collect::<Vec<_>>(),
        cwd = ?std::env::current_dir().ok(),
        tmux_pane = ?std::env::var("TMUX_PANE").ok(),
        "workmux start"
    );

    match cli::run() {
        Ok(result) => {
            debug!(
                cwd = ?std::env::current_dir().ok(),
                tmux_pane = ?std::env::var("TMUX_PANE").ok(),
                "workmux finished successfully"
            );
            Ok(result)
        }
        Err(err) => {
            if std::env::args().nth(1).as_deref() != Some("_deferred-cleanup") {
                error!(error = ?err, "workmux failed");
            }
            if let Some(kind) = agent_error::kind_of(&err) {
                eprintln!("Error: {}: {err:#}", kind.name());
                drop(log_guard);
                std::process::exit(kind.exit_code());
            }
            Err(err)
        }
    }
}
