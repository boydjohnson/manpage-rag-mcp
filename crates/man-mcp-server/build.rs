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
//! cannot, which is why the commit is what the id leads with. A checkout
//! without git, or a build from a packaged source tree, reports `unknown`
//! rather than guessing.

use std::process::Command;

fn main() {
    // Enough to catch a commit, a branch switch and a staged change.
    for path in ["../../.git/HEAD", "../../.git/index"] {
        if std::path::Path::new(path).exists() {
            println!("cargo::rerun-if-changed={path}");
        }
    }

    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git").args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };

    let build = match git(&["rev-parse", "--short=12", "HEAD"]) {
        Some(commit) if !commit.is_empty() => {
            let dirty = git(&["status", "--porcelain"]).is_some_and(|out| !out.is_empty());
            if dirty {
                format!("{commit}-dirty")
            } else {
                commit
            }
        }
        _ => "unknown".to_string(),
    };
    println!("cargo::rustc-env=MAN_RAG_BUILD={build}");
}
