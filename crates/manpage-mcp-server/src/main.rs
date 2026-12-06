//! `manpage-mcp-server`: the local manual over MCP, on stdio.
//!
//! Nothing may write to stdout but protocol frames (DESIGN.md §1), so
//! tracing goes to stderr and there is no `println!` anywhere in this
//! binary. A stray line on stdout corrupts the stream for the rest of the
//! session, and the failure looks like a client bug rather than ours.

use std::path::{Path, PathBuf};

use etcetera::base_strategy::BaseStrategy;
use manpage_mcp_server::{Index, ManServer};
use rmcp::ServiceExt;
use rmcp::transport::stdio;

const USAGE: &str = "\
usage: manpage-mcp-server [--index <dir>] [--read-only]

  --index <dir>   where the index lives. Defaults to $MANPAGE_RAG_INDEX, then
                  to <data dir>/manpage-rag — on macOS
                  ~/Library/Application Support, elsewhere $XDG_DATA_HOME
                  or ~/.local/share.
  --read-only     publish only the tools that read, withholding
                  register_environment, forget_environment and
                  reindex_man_pages. Smaller tool surface for a client that
                  only asks questions; the index is never written either way.

Speaks MCP over stdio. Diagnostics go to stderr; set MANPAGE_RAG_LOG to change
the filter (default: warn).";

/// What the command line asked for.
struct Options {
    index: PathBuf,
    read_only: bool,
}

/// Parse the command line.
///
/// `--read-only` is a flag and not a value, so there is nothing to clamp or
/// echo: what it does is visible in `tools/list`, which is where a caller
/// would look anyway.
fn options(args: &[String]) -> anyhow::Result<Options> {
    let mut given: Option<PathBuf> = None;
    let mut read_only = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--index" => {
                let dir = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--index needs a directory\n\n{USAGE}"))?;
                given = Some(PathBuf::from(dir));
            }
            "--read-only" => read_only = true,
            "-h" | "--help" => {
                // stderr, like everything else: stdout is the protocol's.
                eprintln!("{USAGE}");
                std::process::exit(0);
            }
            other => anyhow::bail!("unexpected argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(Options {
        index: index_dir(given)?,
        read_only,
    })
}

/// Where the index lives: the flag, then the environment variable, then a
/// default under the user's data directory.
fn index_dir(given: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(dir) = given {
        return Ok(dir);
    }
    if let Some(from_env) = index_from_env() {
        return Ok(from_env);
    }
    let data = etcetera::base_strategy::choose_native_strategy()
        .map_err(|e| {
            anyhow::anyhow!(
                "no --index, no MANPAGE_RAG_INDEX, and no home directory to \
                 resolve the default against: {e}"
            )
        })?
        .data_dir();
    match default_index_in(&data) {
        DefaultIndex::Current(dir) => Ok(dir),
        DefaultIndex::Legacy { legacy, current } => {
            // §58.7 called "this fallback will stop being checked" a
            // promise with nothing behind it, and it was right: nothing
            // enforced it. The promise now has a trigger — the first version
            // past 0.1.x — and the test named for it below is what enforces
            // it. The line spells out `mv` rather than saying "rename it"
            // because the macOS default has a space in it, which is the part
            // people get wrong; the quoting assumes a path with no single
            // quote in it, which a home directory holding this index has not
            // got.
            eprintln!(
                "manpage-mcp-server: using the pre-rename index directory {} \
                 because {} does not exist. To adopt the new default: \
                 mv '{}' '{}'. This fallback goes away after 0.1.x.",
                legacy.display(),
                current.display(),
                legacy.display(),
                current.display()
            );
            Ok(legacy)
        }
    }
}

/// Which of the two default directories a run should open.
#[derive(Debug, PartialEq, Eq)]
enum DefaultIndex {
    /// `<data dir>/manpage-rag`, the name since §56.
    Current(PathBuf),
    /// `<data dir>/man-rag`, which exists while the new name does not.
    Legacy { legacy: PathBuf, current: PathBuf },
}

/// The default index directory under `data`, preferring the pre-rename name
/// only when it is the one that exists.
///
/// §56.4 held the directory back from the rename because moving a literal
/// orphans every index already on disk, and an index is not cheap to replace
/// — §32 timed a full pass over this host's 16,292 pages at 5,015 s. Pointing
/// a renamed binary at a new empty directory would start cleanly, answer every
/// query with nothing, and look like a working server that had lost the
/// corpus: the shape §53.4 is about.
///
/// So the new name wins whenever it exists, which keeps the steady state
/// simple, and the old name is used only as evidence that an index is already
/// there. Both existing means the user has migrated and left the old one
/// behind; the new one is correct then, and saying nothing about the leftover
/// is deliberate — this function does not delete anything.
fn default_index_in(data: &Path) -> DefaultIndex {
    let current = data.join("manpage-rag");
    if !current.exists() {
        let legacy = data.join("man-rag");
        if legacy.is_dir() {
            return DefaultIndex::Legacy { legacy, current };
        }
    }
    DefaultIndex::Current(current)
}

/// `MANPAGE_RAG_INDEX`, or the old `MAN_RAG_INDEX` with a line on stderr.
///
/// The project was `man-rag` until §56 renamed it. Reading only the new name
/// would mean an already-configured `MAN_RAG_INDEX` is silently ignored and
/// the server opens a different directory — a start that looks fine and did
/// the wrong thing, which is the shape §53.4 is about. So the old name still
/// works and announces that it is the old name.
///
/// Not `tracing`: this runs before the subscriber is built. stderr directly,
/// which is the only channel a `println!` may not use (DESIGN.md §1).
fn index_from_env() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MANPAGE_RAG_INDEX") {
        return Some(PathBuf::from(dir));
    }
    let old = std::env::var_os("MAN_RAG_INDEX")?;
    eprintln!(
        "manpage-mcp-server: MAN_RAG_INDEX is the old name for MANPAGE_RAG_INDEX \
         and will stop being read; set MANPAGE_RAG_INDEX instead."
    );
    Some(PathBuf::from(old))
}

/// `MANPAGE_RAG_LOG`, the old `MAN_RAG_LOG`, then `warn`.
fn log_filter() -> tracing_subscriber::EnvFilter {
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_env("MANPAGE_RAG_LOG") {
        return filter;
    }
    if std::env::var_os("MAN_RAG_LOG").is_some() {
        eprintln!(
            "manpage-mcp-server: MAN_RAG_LOG is the old name for MANPAGE_RAG_LOG \
             and will stop being read; set MANPAGE_RAG_LOG instead."
        );
        if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_env("MAN_RAG_LOG") {
            return filter;
        }
    }
    tracing_subscriber::EnvFilter::new("warn")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(log_filter())
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Options {
        index: dir,
        read_only,
    } = options(&args)?;

    // Opened before serving, so a broken index is an exit code and a line on
    // stderr rather than a server that accepts `initialize` and then fails
    // every call it is given.
    let index = Index::open(&dir)?;
    let stats = {
        let index = index.clone();
        index.with(|index| index.stats()).await
    };
    match stats {
        Ok(stats) => tracing::info!(
            dir = %dir.display(),
            pages = stats.pages,
            chunks = stats.chunks,
            environments = stats.environments,
            semantic = index.has_semantic(),
            read_only,
            "serving"
        ),
        Err(error) => {
            tracing::warn!(%error, dir = %dir.display(), "serving an index that cannot be read")
        }
    }
    if !index.has_semantic() {
        tracing::warn!(
            "no embedding model in this build: prose search will use the \
             lexical half alone. See crates/manpage-embed/models/README.md"
        );
    }

    let server = if read_only {
        ManServer::read_only(index)
    } else {
        ManServer::new(index)
    };
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use etcetera::base_strategy::BaseStrategy;

    use super::{DefaultIndex, default_index_in};

    /// A fresh machine: neither name is on disk, so the current one is used
    /// and nothing is said about a migration that is not happening.
    #[test]
    fn a_data_dir_with_neither_name_resolves_to_the_current_one() {
        let data = tempfile::tempdir().unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Current(data.path().join("manpage-rag"))
        );
    }

    /// The case the fallback exists for: an index built before §56 under the
    /// old name, and a renamed binary that would otherwise open an empty
    /// directory and answer every query with nothing.
    #[test]
    fn a_pre_rename_directory_is_used_when_the_current_name_is_absent() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("man-rag")).unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Legacy {
                legacy: data.path().join("man-rag"),
                current: data.path().join("manpage-rag"),
            }
        );
    }

    /// Already migrated: the old name is never consulted, so the steady state
    /// costs one `exists` and no decision.
    #[test]
    fn the_current_name_wins_when_it_exists() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("manpage-rag")).unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Current(data.path().join("manpage-rag"))
        );
    }

    /// Migrated but the old directory was left behind. The new one is correct
    /// and the leftover is not mentioned: this resolver opens directories, it
    /// does not delete them.
    #[test]
    fn both_present_prefers_the_current_name_and_says_nothing_of_the_other() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir(data.path().join("man-rag")).unwrap();
        std::fs::create_dir(data.path().join("manpage-rag")).unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Current(data.path().join("manpage-rag"))
        );
    }

    /// The legacy arm tests `is_dir`, not `exists`: a *file* with the old name
    /// is not an index and must not be opened as one.
    #[test]
    fn a_file_with_the_old_name_is_not_mistaken_for_an_index() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("man-rag"), b"not an index").unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Current(data.path().join("manpage-rag"))
        );
    }

    /// The current arm tests `exists`, not `is_dir`, and that asymmetry is
    /// deliberate. A file under the new name means something is wrong that a
    /// silent fall back to the old index would hide; opening it and failing
    /// says so instead.
    #[test]
    fn a_file_under_the_current_name_suppresses_the_fallback() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("manpage-rag"), b"not an index").unwrap();
        std::fs::create_dir(data.path().join("man-rag")).unwrap();
        assert_eq!(
            default_index_in(data.path()),
            DefaultIndex::Current(data.path().join("manpage-rag"))
        );
    }

    /// The legacy arm's expiry, enforced rather than promised.
    ///
    /// §58.7 recorded that the stderr line said the fallback "will stop
    /// being checked" and that nothing made that true — "it will be removed
    /// when someone remembers", which is drift with a nicer name. The
    /// trigger is now a version, and this test is the thing that remembers.
    ///
    /// Why that version: `v0.1.0` is the first release, so no released
    /// version has ever written `man-rag`. For anyone who arrives through
    /// `v0.1.0` or later the legacy arm is unreachable by construction — it
    /// exists for checkouts that predate §56, which is a population of
    /// developer machines, not users. Carrying it through the first release
    /// costs a branch and six tests; carrying it past that is carrying dead
    /// code for a case that cannot arise.
    ///
    /// When this fails, that is the signal, not a bug. Delete the `Legacy`
    /// variant, the `is_dir` branch in `default_index_in`, the `eprintln!`
    /// in `index_dir`, the four tests above that put something at the old
    /// name, and this test.
    #[test]
    fn the_legacy_index_arm_is_due_for_removal_after_0_1_x() {
        let version = env!("CARGO_PKG_VERSION");
        assert!(
            version.starts_with("0.1."),
            "this crate is {version}, past 0.1.x, and the pre-rename index \
             fallback is still here: it was due for removal with the first \
             version after 0.1.x. See this test's doc comment for the list."
        );
    }

    /// What `choose_native_strategy().data_dir()` actually returns, on the
    /// platform running the test.
    ///
    /// §58.7 said nothing in this repository executes the Linux arm because
    /// "CI compiles for Linux and does not run the server". The second half
    /// is true and the first half is beside the point: every CI job runs on
    /// `ubuntu-latest`, and the `test` job's first step is `cargo test
    /// --workspace --lib --bins --tests`, which runs this module. So the
    /// Linux arm was never un-runnable — it was merely unreached, because
    /// the six tests above take a `&Path` and so stop short of `etcetera`
    /// entirely. One test that does not stop short covers it, with no new
    /// job and no new runner.
    ///
    /// The shapes are etcetera 0.11.0's, read off `base_strategy/apple.rs`
    /// and `xdg.rs` rather than from the usage text they are here to check:
    /// `Apple::data_dir` is `$HOME/Library/Application Support/`, and
    /// `Xdg::data_dir` is `$XDG_DATA_HOME` when that is set *and absolute*,
    /// otherwise `$HOME/.local/share/`. A relative `XDG_DATA_HOME` is
    /// discarded, which is why only an absolute one is asserted against.
    ///
    /// Windows stays unexecuted: there is no Windows job for it to run in,
    /// so this asserts only what holds everywhere rather than inventing a
    /// shape it cannot check.
    #[test]
    fn the_native_data_dir_has_the_shape_the_usage_text_claims() {
        let data = etcetera::base_strategy::choose_native_strategy()
            .expect("every platform that runs this test has a home directory")
            .data_dir();
        assert!(data.is_absolute(), "{} is not absolute", data.display());

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        assert!(
            data.ends_with("Library/Application Support"),
            "{} is not the Apple strategy's data dir",
            data.display()
        );

        #[cfg(all(unix, not(any(target_os = "macos", target_os = "ios"))))]
        match std::env::var_os("XDG_DATA_HOME") {
            Some(set) if std::path::Path::new(&set).is_absolute() => {
                assert_eq!(data, std::path::Path::new(&set));
            }
            _ => assert!(
                data.ends_with(".local/share"),
                "{} is neither an absolute $XDG_DATA_HOME nor ~/.local/share",
                data.display()
            ),
        }
    }
}
