mod branch;
mod cache;
mod config_lock;
mod merge;
mod remote;
mod repo;
mod security;
mod status;
mod status_cache;
mod types;
mod worktree;

use std::path::Path;

use crate::cmd::Cmd;

pub use branch::*;
pub use cache::*;
pub use config_lock::*;
pub use merge::*;
pub use remote::*;
pub use repo::*;
pub use security::*;
pub use status::*;
pub use status_cache::GitStatusCache;
pub use types::*;
pub use worktree::*;

/// Start a git command in `workdir`, or in the current directory when `None`.
fn git_in<'a>(workdir: Option<&'a Path>) -> Cmd<'a> {
    let cmd = Cmd::new("git");
    match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    }
}
