//! Stamp the commit this server was built from into the binary.
//!
//! DESIGN.md §20. A stdio MCP server is spawned once and lives for the
//! client's whole session, so a caller can hold a process built hours
//! before the code it is being compared against — and nothing in any
//! response said which. Two sessions spent three rounds on a disagreement
//! that was one stale process, and the measurements that came out of it are
//! attributable to no commit at all.
//!
//! The id is the commit, because that is the thing a number has to be
//! diffed against. `-dirty` is appended when the tree carried uncommitted
//! changes, which makes the commit alone untrustworthy and says so.
//!
//! Imprecision worth knowing: cargo decides when to re-run this script, so
//! the `-dirty` marker can go stale where `HEAD` has not moved. The commit
//! is held in place by the `rerun-if-changed` paths below, which is why the
//! id is built around it. A checkout without git, or a build from a
//! packaged source tree, reports `unknown` rather than guessing.

use std::process::Command;

fn main() {
    // Enough to catch a commit, a branch switch and a staged change.
    //
    // These paths are asked of git rather than spelled `../../.git/HEAD`,
    // because that spelling is only right in a primary checkout. In a
    // linked worktree `.git` is a *file* naming the real directory
    // elsewhere, so both literal paths were missing, the `exists()` guard
    // below skipped them, and this script declared no dependency at all:
    // cargo then had no reason to re-run it and the stamped *commit* could
    // outlive `HEAD` too, which is the one thing §20.2 promised it could
    // not. `--git-path` resolves a worktree, a submodule and `GIT_DIR`
    // alike.
    watch("HEAD");
    // Watching `index` is what catches a staged change, and it has a cost
    // measured here: `git status` and `git diff` rewrite the index when they
    // refresh its stat cache, and this script's own `git status` below is
    // one of them. So the first build after any edit re-runs this script and
    // relinks the crate once; builds after that are fresh in under a second,
    // which was checked rather than assumed. The commit does not depend on
    // this line — `HEAD` and the ref below carry that — so what it buys is
    // freshness for `-dirty`, the half §20.2 already calls unreliable.
    watch("index");

    // A commit on a branch leaves `HEAD` alone — it still reads
    // `ref: refs/heads/…` — and moves the file that ref names, so watch
    // that as well. A ref that has been packed away has no file to watch
    // and is skipped; `index` moves on commit, which is what carries that
    // case.
    //
    // Asked with `git_optional`, because a detached HEAD is not a problem
    // here and every tag build has one: `-q` is git's own flag for "say
    // nothing and exit 1 if HEAD is not symbolic". §60 routed this through
    // `git()`, which complains on any failure, so every leg of the `v0.1.1`
    // release logged
    //
    //     build id: git symbolic-ref -q HEAD failed (exit status: 1):
    //
    // with an empty reason, which is noise in the one place a build-id
    // warning is supposed to mean something.
    if let Some(head_ref) = git_optional(&["symbolic-ref", "-q", "HEAD"]) {
        watch(&head_ref);
    }

    let build = match git(&["rev-parse", "--short=12", "HEAD"]) {
        Some(commit) => {
            let dirty = git(&["status", "--porcelain"]).is_some_and(|out| !out.is_empty());
            if dirty {
                format!("{commit}-dirty")
            } else {
                commit
            }
        }
        None => "unknown".to_string(),
    };
    println!("cargo::rustc-env=MANPAGE_RAG_BUILD={build}");
}

/// Ask cargo to re-run this script when one of git's own files moves.
///
/// Silent where git cannot resolve the path or nothing is there: a missing
/// `rerun-if-changed` path reads to cargo as perpetually changed, which
/// would rebuild the crate on every invocation.
fn watch(path: &str) {
    if let Some(resolved) = git(&["rev-parse", "--git-path", path])
        && std::path::Path::new(&resolved).exists()
    {
        println!("cargo::rerun-if-changed={resolved}");
    }
}

/// Run git and take its stdout, or `None` if there was no git to ask, it
/// failed, or it said nothing. A failure is reported.
fn git(args: &[&str]) -> Option<String> {
    run(args, Noise::Complain)
}

/// As [`git`], for a call whose failure is an ordinary answer rather than
/// something worth a line in the build log.
fn git_optional(args: &[&str]) -> Option<String> {
    run(args, Noise::Quiet)
}

enum Noise {
    Complain,
    Quiet,
}

fn run(args: &[&str], noise: Noise) -> Option<String> {
    let complain = matches!(noise, Noise::Complain);
    let out = match Command::new("git").args(args).output() {
        Ok(out) => out,
        Err(why) => {
            // Not an error: a build from a packaged source tree has no git
            // and is entitled to report `unknown`. Said out loud anyway,
            // because the alternative is what happened in a container --
            // a plausible-looking binary whose id names no tree, found
            // only by handshaking it afterwards.
            if complain {
                say(&format!("git {} could not run: {why}", args.join(" ")));
            }
            return None;
        }
    };
    if !out.status.success() {
        if complain {
            say(&format!(
                "git {} failed ({}): {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        return None;
    }
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!said.is_empty()).then_some(said)
}

/// Put a line where a build log will carry it.
///
/// `cargo::warning` rather than `eprintln!`, because cargo swallows a build
/// script's stderr unless the script fails. A silent `unknown` is the thing
/// worth making noisy: §59.3 was a build id that lied, and this is the same
/// shape -- an id that identifies nothing, produced without complaint.
fn say(what: &str) {
    println!("cargo::warning=manpage-mcp-server build id: {what}");
}
