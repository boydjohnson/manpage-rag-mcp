//! `manpage-mcp-server`: the local manual over MCP, on stdio.
//!
//! Nothing may write to stdout but protocol frames (DESIGN.md §1), so
//! tracing goes to stderr and there is no `println!` anywhere in this
//! binary. A stray line on stdout corrupts the stream for the rest of the
//! session, and the failure looks like a client bug rather than ours.

use std::path::PathBuf;

use manpage_mcp_server::{Index, ManServer};
use rmcp::ServiceExt;
use rmcp::transport::stdio;

const USAGE: &str = "\
usage: manpage-mcp-server [--index <dir>] [--read-only]

  --index <dir>   where the index lives. Defaults to $MANPAGE_RAG_INDEX, then
                  to <data dir>/man-rag.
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
    let home = std::env::var_os("HOME").ok_or_else(|| {
        anyhow::anyhow!("no --index, no MANPAGE_RAG_INDEX, and no HOME to fall back on")
    })?;
    Ok(PathBuf::from(home)
        .join("Library/Application Support")
        .join("man-rag"))
}

/// `MANPAGE_RAG_INDEX`, or the old `MAN_RAG_INDEX` with a line on stderr.
///
/// The project was `manpage-rag` until §56 renamed it. Reading only the new name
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
