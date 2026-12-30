//! Build script: gives the binary the commit it was built from, as
//! `CRACKTUNES_GIT_SHA`, for `/version`.
//!
//! This lives here and not in crack-core on purpose: it reruns on every commit,
//! and a rerun in crack-core would recompile the slowest crate in the workspace.
use std::{env, process::Command};

const SHORT_SHA_LEN: usize = 8;

fn main() {
    // The image build has no `.git` (.dockerignore), so docker.yml passes the commit.
    println!("cargo::rerun-if-env-changed=GIT_SHA");
    let sha = env::var("GIT_SHA")
        .ok()
        .filter(|sha| !sha.is_empty())
        .or_else(head_sha);
    if let Some(short) = sha.as_deref().and_then(|sha| sha.get(..SHORT_SHA_LEN)) {
        println!("cargo::rustc-env=CRACKTUNES_GIT_SHA={short}");
    }
}

/// HEAD's commit, or `None` outside a git checkout (a source tarball).
fn head_sha() -> Option<String> {
    // The reflog gains a line whenever HEAD moves. `--git-path` finds it in a worktree too.
    if let Some(reflog) = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "logs/HEAD",
    ]) {
        println!("cargo::rerun-if-changed={reflog}");
    }
    git(&["rev-parse", "HEAD"])
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let stdout = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| stdout.trim().to_owned())
}
