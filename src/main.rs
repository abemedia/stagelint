mod cli;
mod config;
mod hook;
mod report;
mod runner;
mod status;
mod workflow;

use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
use tokio_util::sync::CancellationToken;

use cli::{Cli, Commands, Opts, StashScope};
use report::{Level, Reporter, Status};
use status::Source;

// musl's mallocng returns pages to the kernel eagerly; mimalloc keeps them, saving ~20%.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let cli = Cli::parse();

    let level = match (cli.opts.quiet, cli.opts.verbose) {
        (true, _) => Level::Quiet,
        (_, true) => Level::Verbose,
        _ => Level::Normal,
    };
    let root = Reporter::new(level);

    // Cancelling rather than dying settles the tree, restores the cursor and protects the stash.
    let cancel = CancellationToken::new();
    let result = ctrlc::set_handler({
        let c = cancel.clone();
        move || c.cancel()
    })
    .map_err(anyhow::Error::from)
    .and_then(|()| match cli.command {
        Some(Commands::Init { force, flags }) => {
            if cancel.is_cancelled() {
                return Err(runner::Error::Cancelled.into());
            }
            hook::install(force, &flags, &root)
        }
        None => run(&cli.opts, &root, &cancel),
    });

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // Skip errors that were already printed.
            let shown = matches!(
                err.downcast_ref::<runner::Error>(),
                Some(runner::Error::Failed | runner::Error::Cancelled)
            ) || matches!(
                err.downcast_ref::<workflow::Error>(),
                Some(workflow::Error::Restore)
            );
            if !shown {
                root.add(format!("Error: {err:#}")).status(Status::Failed);
            }
            ExitCode::FAILURE
        }
    }
}

fn run(opts: &Opts, root: &Reporter, cancel: &CancellationToken) -> Result<()> {
    let cwd = std::env::current_dir()?;
    run_in(&cwd, opts, root, cancel)
}

fn run_in(cwd: &Path, opts: &Opts, root: &Reporter, cancel: &CancellationToken) -> Result<()> {
    let repo = gix::discover(cwd)?;
    let workdir = repo
        .workdir()
        .ok_or_else(|| anyhow!("bare repository"))?
        .to_path_buf();

    let stash_tracked = matches!(opts.stash, StashScope::Tracked | StashScope::Untracked);
    let stash_untracked = matches!(opts.stash, StashScope::Untracked);
    let source = if let Some(spec) = opts.diff.as_deref() {
        Source::Diff(spec)
    } else if opts.unstaged {
        Source::Unstaged
    } else if !opts.files.is_empty() {
        Source::Files(&opts.files)
    } else if opts.all {
        Source::All
    } else {
        Source::Staged
    };
    let noun = match source {
        Source::Staged => "staged",
        Source::Diff(_) => "changed",
        Source::Unstaged => "unstaged",
        Source::Files(_) => "given",
        Source::All => "working tree",
    };

    let status = status::collect(&repo, &workdir, stash_untracked, source)?;
    if cancel.is_cancelled() {
        return Err(runner::Error::Cancelled.into());
    }
    if status.scope.is_empty() {
        root.add(format!("Could not find any {noun} files"))
            .status(Status::Warn);
        return Ok(());
    }

    // Git paths are bytes; everything downstream of here works in filesystem paths.
    let mut paths = Vec::with_capacity(status.scope.len());
    for path in &status.scope {
        paths.push(
            gix::path::from_byte_slice(path.as_slice())
                .with_context(|| format!("cannot represent {path} as a filesystem path"))?,
        );
    }

    let configs = config::resolve(paths, &workdir)?;
    if cancel.is_cancelled() {
        return Err(runner::Error::Cancelled.into());
    }
    if configs.is_empty() {
        root.add(format!(
            "Could not find any {noun} files matching configured tasks"
        ))
        .status(Status::Warn);
        return Ok(());
    }

    if cancel.is_cancelled() {
        return Err(runner::Error::Cancelled.into());
    }
    let mut workflow = if matches!(source, Source::Staged) {
        Some(workflow::Workflow::new(
            &repo,
            &workdir,
            status,
            stash_tracked,
            root,
        )?)
    } else {
        None
    };

    let tasks = root
        .add(format!("Running tasks for {noun} files"))
        .status(Status::Running);
    let result = runner::run(
        &tasks,
        configs,
        &workdir,
        opts.continue_on_error,
        opts.concurrent,
        opts.max_arg_length,
        cancel,
    );
    tasks.status(match &result {
        Ok(()) => Status::Done,
        Err(runner::Error::Cancelled) => Status::Cancelled,
        Err(_) => Status::Failed,
    });
    result?;

    if let Some(workflow) = &mut workflow {
        workflow.finish()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use clap::Parser;

    use super::*;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn run_returns_cancelled_after_collect_when_token_is_cancelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);

        let cancel = CancellationToken::new();
        cancel.cancel();

        let opts = Cli::parse_from(["stagelint"]).opts;
        let root = Reporter::new(Level::Quiet);
        let err = run_in(dir.path(), &opts, &root, &cancel)
            .expect_err("pre-cancelled token must return Cancelled error");
        assert!(
            matches!(
                err.downcast_ref::<runner::Error>(),
                Some(runner::Error::Cancelled)
            ),
            "expected runner::Error::Cancelled, got: {err:#}"
        );
    }

    #[test]
    fn run_skips_workflow_and_tasks_when_token_is_cancelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "test@example.com"]);
        git(dir.path(), &["config", "user.name", "Test"]);

        let marker = dir.path().join("ran.txt");
        std::fs::write(
            dir.path().join(".stagelint.json"),
            format!(r#"{{"*.txt": "touch {}"}}"#, marker.display()),
        )
        .expect("write config");
        std::fs::write(dir.path().join("a.txt"), "hello\n").expect("write file");
        git(dir.path(), &["add", "a.txt"]);

        let cancel = CancellationToken::new();
        cancel.cancel();

        let opts = Cli::parse_from(["stagelint"]).opts;
        let root = Reporter::new(Level::Quiet);
        let err = run_in(dir.path(), &opts, &root, &cancel)
            .expect_err("pre-cancelled token must return Cancelled error");
        assert!(
            matches!(
                err.downcast_ref::<runner::Error>(),
                Some(runner::Error::Cancelled)
            ),
            "expected runner::Error::Cancelled, got: {err:#}"
        );
        assert!(
            !marker.exists(),
            "task must not run when cancelled before workflow"
        );
    }
}
