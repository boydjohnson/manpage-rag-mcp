//! Read back every URI the server emits, over a real manual tree.
//!
//! §26.14 asked for the round trip the server advertises to be tested as a
//! round trip: "take the `chunk_uri` of every hit the labelled-set queries
//! produce and read it; take every URI a page resource prints in its
//! `## Headings` list and read it. That is a property, not three instances."
//!
//! Half of that is a test — `tests/server.rs` runs both loops over a fixture
//! built to carry every collision class, hermetically. This is the other
//! half, the one that needs a corpus, and it is an example for the reason
//! `manpage-embed`'s `eval` is an example: the labelled set is answered by
//! whatever manual the host carries, so a test that required one would pass
//! on this machine and fail on a clean checkout. DESIGN.md §29.4.
//!
//! ```text
//! cargo run --release --example roundtrip -- /usr/share/man
//! ```
//!
//! The probe queries are derived from a `manpage-parser` pass over the same
//! roots rather than from the index, which matters: a round trip checked
//! against the encoder that produced it proves only that two halves agree,
//! which is exactly how §26.9 survived four audits. Everything this reads is
//! a string the *server* wrote — a hit's `chunk_uri`, or a URI a page
//! resource printed — and the page URIs are the hit URIs with the last
//! segment removed, so nothing here spells the encoding at all.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use manpage_index::ManIndex;
use manpage_index::query::ReindexRequest;
use manpage_mcp_server::{Index, ManServer};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ReadResourceRequestParams};
use serde_json::{Value, json};

/// Characters the URI grammar spends on something other than themselves.
/// A heading carrying one is a heading worth probing.
const COLLIDING: [char; 5] = ['_', '%', '?', '#', '/'];

/// The four ways a URI the server emitted can be wrong, counted separately
/// because they are four different defects and a single total hides which
/// one is being fixed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Kind {
    /// Carries a character the grammar spends elsewhere.
    NotAUri,
    /// Legal, but with more path segments than the template has.
    TooManySegments,
    /// The server will not read what the server wrote.
    Unreadable,
    /// It reads, and returns a section other than the one it names.
    WrongSection,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::NotAUri => "not a URI",
            Kind::TooManySegments => "too many segments",
            Kind::Unreadable => "unreadable",
            Kind::WrongSection => "wrong section",
        }
    }
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let roots: Vec<PathBuf> = std::env::args().skip(1).map(PathBuf::from).collect();
    if roots.is_empty() {
        eprintln!("usage: roundtrip <manual-root>...");
        std::process::exit(2);
    }

    // Ground truth, parsed rather than queried. These headings decide what
    // gets probed, and they come from the files.
    let parser = manpage_parser::ManParser::new();
    let mut probes: BTreeSet<String> = BTreeSet::new();
    let mut pages_on_disk = 0usize;
    for file in manpage_parser::discover(&roots) {
        if let Ok(page) = parser.parse(&file) {
            pages_on_disk += 1;
            for heading in &page.headings {
                if heading.contains(COLLIDING) {
                    probes.insert(heading.clone());
                }
            }
        }
    }
    eprintln!(
        "parsed {pages_on_disk} pages; {} headings carry a character the URI \
         grammar spends elsewhere",
        probes.len()
    );

    let temp = tempfile::tempdir()?;
    let mut index = ManIndex::open(temp.path().join("index"))?;
    let report = index.reindex(
        &ReindexRequest::new().over(roots),
        &mut |_| {},
        &manpage_index::cancel::Cancel::none(),
    )?;
    eprintln!(
        "indexed {} pages in {} ms, {} failed",
        report.indexed, report.duration_ms, report.failed
    );

    // The real server over the real protocol, as `tests/server.rs` does it:
    // nothing here reaches into the server's own types, because the JSON it
    // serialises is the only thing a caller sees.
    let index = Index::new(index, temp.path().to_path_buf(), None);
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        match ManServer::new(index).serve(server_io).await {
            Ok(server) => {
                let _ = server.waiting().await;
            }
            Err(error) => eprintln!("the server did not start: {error}"),
        }
    });
    let client = ().serve(client_io).await?;

    let labelled: Vec<String> = manpage_index::eval::cases()
        .into_iter()
        .chain(manpage_index::eval::paraphrases())
        .map(|case| case.intent)
        .collect();

    let mut searches = 0usize;
    let mut hit_uris = 0usize;
    let mut failures: Vec<(Kind, String)> = Vec::new();
    let mut page_uris: BTreeSet<String> = BTreeSet::new();

    // A labelled-set intent asked as written, which is §26.14's first path.
    for intent in &labelled {
        searches += 1;
        let found = call(&client, json!({ "query": intent, "limit": 6 })).await?;
        collect(
            &client,
            &found,
            &mut hit_uris,
            &mut page_uris,
            &mut failures,
        )
        .await;
    }
    // And a heading filter naming a colliding heading, which is the exact
    // shape §26.9 used to reproduce the defect.
    for heading in &probes {
        searches += 1;
        let found = call(
            &client,
            json!({ "query": heading, "headings": [heading], "limit": 6 }),
        )
        .await?;
        collect(
            &client,
            &found,
            &mut hit_uris,
            &mut page_uris,
            &mut failures,
        )
        .await;
    }

    // §26.14's second path: every URI a page resource prints.
    let mut printed_uris = 0usize;
    let mut seen: HashSet<String> = HashSet::new();
    for page in &page_uris {
        let Ok(body) = read(&client, page).await else {
            failures.push((Kind::Unreadable, format!("page resource: {page}")));
            continue;
        };
        for uri in printed_in(&body) {
            if !seen.insert(uri.clone()) {
                continue;
            }
            printed_uris += 1;
            check(&uri, &mut failures);
            if read(&client, &uri).await.is_err() {
                failures.push((Kind::Unreadable, format!("a page printed it: {uri}")));
            }
        }
    }

    eprintln!(
        "{searches} searches, {hit_uris} hit URIs read, {} pages, \
         {printed_uris} printed URIs read",
        page_uris.len()
    );
    if failures.is_empty() {
        eprintln!("every URI the server emitted read back as what it names");
        return Ok(());
    }
    eprintln!("{} failures:", failures.len());
    for kind in [
        Kind::NotAUri,
        Kind::TooManySegments,
        Kind::Unreadable,
        Kind::WrongSection,
    ] {
        let of_kind: Vec<&String> = failures
            .iter()
            .filter(|(seen, _)| *seen == kind)
            .map(|(_, what)| what)
            .collect();
        if of_kind.is_empty() {
            continue;
        }
        eprintln!("  {}: {}", kind.label(), of_kind.len());
        for what in of_kind.iter().take(4) {
            eprintln!("    {what}");
        }
    }
    std::process::exit(1);
}

async fn call(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    arguments: Value,
) -> anyhow::Result<Value> {
    let arguments = arguments.as_object().expect("an object").clone();
    let result = client
        .call_tool(CallToolRequestParams::new("search_man").with_arguments(arguments))
        .await?;
    Ok(result.structured_content.unwrap_or(json!({})))
}

async fn read(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    uri: &str,
) -> Result<String, rmcp::service::ServiceError> {
    let result = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    Ok(result
        .contents
        .into_iter()
        .filter_map(|content| match content {
            rmcp::model::ResourceContents::TextResourceContents { text, .. } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Read every hit's own URI, and note the page it belongs to.
async fn collect(
    client: &rmcp::service::RunningService<rmcp::service::RoleClient, ()>,
    found: &Value,
    hit_uris: &mut usize,
    page_uris: &mut BTreeSet<String>,
    failures: &mut Vec<(Kind, String)>,
) {
    for hit in found["hits"].as_array().into_iter().flatten() {
        let Some(uri) = hit["chunk_uri"].as_str() else {
            continue;
        };
        *hit_uris += 1;
        check(uri, failures);
        if let Some(page) = page_of(uri) {
            page_uris.insert(page.to_string());
        }
        let heading = hit["heading"].as_str().unwrap_or_default();
        match read(client, uri).await {
            Err(_) => failures.push((Kind::Unreadable, format!("a hit's own URI: {uri}"))),
            Ok(body) if !body.contains(&format!("## {heading}")) => {
                failures.push((Kind::WrongSection, format!("{uri} is not {heading:?}")))
            }
            Ok(_) => {}
        }
    }
}

/// A URI is a URI, and it has the shape the published template says. Both
/// are separate from reading it back, because this server is the wrong judge
/// of either: a raw space and a fourth path segment both read back perfectly
/// through the parser that emitted them. DESIGN.md §29.4.
fn check(uri: &str, failures: &mut Vec<(Kind, String)>) {
    if let Some(bad) = uri.chars().find(|ch| matches!(ch, ' ' | '?' | '#')) {
        failures.push((Kind::NotAUri, format!("{uri} carries a raw {bad:?}")));
    }
    // `man://` spends two slashes, the page template one more, the heading
    // template one after that. A fifth is a segment the grammar cannot name.
    let slashes = uri.matches('/').count();
    if slashes > 4 {
        failures.push((
            Kind::TooManySegments,
            format!("{uri} has {slashes} slashes"),
        ));
    }
}

/// `man://{section}/{name}` for a heading URI: everything before the fourth
/// slash, which is the one the heading template adds.
///
/// Not `rsplit_once('/')`, which is what this did first and which is wrong
/// for exactly the heading the example then found — a heading with a `/` in
/// it leaves a truncated heading URI behind, and the failure looks like the
/// server's. Still no encoding spelled here: this slices a string the server
/// wrote.
fn page_of(uri: &str) -> Option<&str> {
    uri.match_indices('/').nth(3).map(|(at, _)| &uri[..at])
}

/// Every `man://…` URI in a backtick span of a rendered resource.
fn printed_in(markdown: &str) -> Vec<String> {
    markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("man://"))
        .map(str::to_string)
        .collect()
}
