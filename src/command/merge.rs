use super::args::MergeArgs;
use crate::config::MergeStrategy;
use crate::multiplexer::{create_backend, detect_backend};
use crate::workflow::WorkflowContext;
use crate::{config, workflow};
use anyhow::{Context, Result, bail};

pub fn run(args: MergeArgs) -> Result<()> {
    if crate::remote::node::operation::in_session() {
        return crate::remote::node::operation::submit(
            args.name.as_slice(),
            crate::remote::node::operation::Operation::Merge {
                into: args.into,
                rebase: args.rebase,
                squash: args.squash,
                ignore_uncommitted: args.ignore_uncommitted,
                keep: args.keep,
                cleanup: args.cleanup,
                no_verify: args.no_verify,
                no_hooks: args.no_hooks,
                notification: args.notification,
            },
        );
    }
    if args.keep && args.cleanup {
        bail!("--keep and --cleanup cannot be used together");
    }

    // Inside a sandbox guest, route through RPC to the host supervisor
    if crate::sandbox::guest::is_sandbox_guest() {
        let name = super::resolve_name(args.name.as_deref())?;
        return run_via_rpc(name, args);
    }

    let MergeArgs {
        name,
        into,
        ignore_uncommitted,
        mut rebase,
        mut squash,
        keep,
        cleanup,
        no_verify,
        no_hooks,
        notification,
    } = args;
    let into_branch = into.as_deref();

    let config = config::Config::load(None)?;
    let effective_keep = if cleanup {
        false
    } else {
        keep || config.merge_keep.unwrap_or(false)
    };

    // Apply default strategy from config if no CLI flags are provided
    if !rebase
        && !squash
        && let Some(strategy) = config.merge_strategy
    {
        match strategy {
            MergeStrategy::Rebase => rebase = true,
            MergeStrategy::Squash => squash = true,
            MergeStrategy::Merge => {}
        }
    }

    // Resolve name from argument or current directory
    // Note: Must be done BEFORE creating WorkflowContext (which may change CWD)
    let name_to_merge = super::resolve_name(name.as_deref())?;

    let mux = create_backend(detect_backend());
    let remote = crate::remote::cache::find_here(&name_to_merge);
    let context = WorkflowContext::new(config, mux, None)?;

    let skip_hooks = no_verify || no_hooks;
    // A merged remote workspace only has its remote cleanup left, which runs
    // no local hooks.
    let merged = remote
        .as_ref()
        .is_some_and(|record| record.cleanup_pending());

    // Announce pre-merge hooks if any (unless hooks are skipped)
    if !skip_hooks && !merged {
        super::announce_hooks(&context.config, None, super::HookPhase::PreMerge);
    }

    // Only announce pre-remove hooks if we're actually going to run cleanup
    if !effective_keep && !no_hooks && !merged {
        super::announce_hooks(&context.config, None, super::HookPhase::PreRemove);
    }

    if let Some(record) = remote {
        return crate::remote::homecoming::merge(
            &context,
            record,
            crate::remote::homecoming::MergeOptions {
                into: into_branch,
                ignore_uncommitted,
                rebase,
                squash,
                keep: effective_keep,
                no_verify,
                no_hooks,
                notification,
                noninteractive: false,
                progress: None,
            },
        );
    }

    let result = workflow::merge(
        &name_to_merge,
        into_branch,
        ignore_uncommitted,
        rebase,
        squash,
        effective_keep,
        no_verify,
        no_hooks,
        notification,
        &context,
    )
    .context("Failed to merge worktree")?;

    if result.had_staged_changes {
        println!("✓ Committed staged changes");
    }

    println!(
        "Merging '{}' into '{}'...",
        result.branch_merged, result.main_branch
    );
    println!("✓ Merged '{}'", result.branch_merged);

    if let Some(error) = result.cleanup_error {
        return Err(anyhow::anyhow!(
            "Merge completed, but cleanup failed: {error:#}"
        ));
    }

    if effective_keep {
        println!("Worktree, window, and branch kept");
    } else if result.cleanup_scheduled {
        println!(
            "✓ Successfully merged '{}'; cleanup scheduled",
            result.branch_merged
        );
    } else {
        println!(
            "✓ Successfully merged and cleaned up '{}'",
            result.branch_merged
        );
    }

    Ok(())
}

/// Run merge via RPC when inside a sandbox guest.
fn run_via_rpc(name: String, args: MergeArgs) -> Result<()> {
    use crate::sandbox::rpc::{RpcClient, RpcRequest, RpcResponse};
    use std::io::Write;

    let mut client = RpcClient::from_env()?;
    client.send(&RpcRequest::Merge {
        name,
        into: args.into,
        rebase: args.rebase,
        squash: args.squash,
        ignore_uncommitted: args.ignore_uncommitted,
        keep: args.keep,
        cleanup: args.cleanup,
        no_verify: args.no_verify,
        no_hooks: args.no_hooks,
        notification: args.notification,
    })?;

    // Read streaming responses until we get a terminal Ok or Error
    loop {
        let response = client.recv()?;
        match response {
            RpcResponse::Output { message } => {
                print!("{}", message);
                std::io::stdout().flush().ok();
            }
            RpcResponse::Ok => return Ok(()),
            RpcResponse::Error { message } => {
                anyhow::bail!("{}", message);
            }
            _ => {}
        }
    }
}
