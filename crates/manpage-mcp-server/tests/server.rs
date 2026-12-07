//! The server as a client sees it.
//!
//! An in-process client over a duplex pipe, speaking the real protocol to the
//! real handler over a real index built from real man pages on disk. Nothing
//! here reaches into the server's own types: a test that called
//! `ManServer::search_man` directly would pass while the schema it publishes,
//! the JSON it serialises and the errors it reports were all wrong, and those
//! are the only things a caller ever sees.
//!
//! The index is lexical-only. The embedding model is a 130 MB download that a
//! checkout need not have (`crates/manpage-embed/models/README.md`), so a test
//! that required it would pass on this machine and fail on a clean one. What
//! the semantic half changes is the ranking, which `manpage-index` measures
//! against a labelled set; what it cannot change is any contract below.

use std::collections::HashMap;

use manpage_index::ManIndex;
use manpage_index::query::ReindexRequest;
use manpage_mcp_server::{Index, ManServer};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ReadResourceRequestParams};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};

const TAR: &str = r#".Dd April 23, 2024
.Dt TAR 1
.Os
.Sh NAME
.Nm tar
.Nd manipulate tape archives
.Sh SYNOPSIS
.Nm
.Op Fl cx
.Ar file
.Sh DESCRIPTION
The
.Nm
utility creates and manipulates streaming archive files.
.Sh OPTIONS
.Bl -tag -width indent
.It Fl Fl strip-components Ar count
Remove the specified number of leading path elements when extracting.
.It Fl C Ar directory
Change to the given directory before processing.
.It Fl z
Compress the resulting archive with gzip.
.El
.Sh EXIT STATUS
.Ex -std
.Sh SEE ALSO
.Xr gzip 1 ,
.Xr nowhere 9
"#;

/// A `tar(1)` that is not this host's, for the environment tests.
///
/// Its `DESCRIPTION` holds a string that appears in no other fixture, so a
/// hit on it is unambiguously the container's rather than the host's. The
/// preamble is not decoration: without `.Dd` and `.Os` the parser does not
/// take the page, which cost one failing run to learn.
const CONTAINER_TAR: &str = r#".Dd April 23, 2024
.Dt TAR 1
.Os
.Sh NAME
.Nm tar
.Nd FOREIGN tar from a container
.Sh SYNOPSIS
.Nm
.Ar file
.Sh DESCRIPTION
CONTAINERONLYMARKER lives only in this tree.
"#;

const GZIP: &str = r#".Dd January 1, 2024
.Dt GZIP 1
.Os
.Sh NAME
.Nm gzip
.Nd compression utility
.Sh DESCRIPTION
The
.Nm
utility compresses files, reducing their size on disk.
.Sh OPTIONS
.Bl -tag -width indent
.It Fl d
Decompress rather than compress.
.El
"#;

/// A served index, and the manual tree it was built from.
struct Served {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    client: RunningService<RoleClient, ()>,
}

impl Served {
    async fn new() -> anyhow::Result<Self> {
        Self::serving(false).await
    }

    /// The same fixture, served by a `--read-only` server.
    async fn read_only() -> anyhow::Result<Self> {
        Self::serving(true).await
    }

    async fn serving(read_only: bool) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("man");
        std::fs::create_dir_all(root.join("man1"))?;
        std::fs::write(root.join("man1/tar.1"), TAR)?;
        std::fs::write(root.join("man1/gzip.1"), GZIP)?;

        let mut index = ManIndex::open(temp.path().join("index"))?;
        let request = ReindexRequest::new().over(vec![root.clone()]);
        index.reindex(
            &request,
            &mut |_| {},
            &manpage_index::cancel::Cancel::none(),
        )?;

        // No semantic store: see the note at the top of this file.
        let index = Index::new(index, temp.path().to_path_buf(), None);

        // 64 KiB each way. A page section can be larger than the default
        // 8 KiB duplex buffer, and a transport that deadlocks mid-frame
        // looks exactly like a server that hung.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        // The server is spawned rather than awaited here. `serve` completes
        // the initialize handshake, so a server awaited before its client
        // exists waits for a request that nothing will ever send — the two
        // halves have to be in flight at once.
        tokio::spawn(async move {
            let server = if read_only {
                ManServer::read_only(index)
            } else {
                ManServer::new(index)
            };
            match server.serve(server_io).await {
                Ok(server) => {
                    let _ = server.waiting().await;
                }
                Err(error) => eprintln!("the server did not start: {error}"),
            }
        });
        let client = ().serve(client_io).await?;
        Ok(Self {
            _temp: temp,
            root,
            client,
        })
    }

    /// A server whose index exists and holds nothing.
    ///
    /// §38.2's state, which no test had: `Served::new` reindexes, and the
    /// first call a model makes on a machine where nobody has reindexed yet
    /// is the one call this suite never made. The pages are written to disk
    /// so that the fixture differs from the built one only in whether the
    /// walk ran.
    async fn cold() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("man");
        std::fs::create_dir_all(root.join("man1"))?;
        std::fs::write(root.join("man1/tar.1"), TAR)?;

        let index = ManIndex::open(temp.path().join("index"))?;
        let index = Index::new(index, temp.path().to_path_buf(), None);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            match ManServer::new(index).serve(server_io).await {
                Ok(server) => {
                    let _ = server.waiting().await;
                }
                Err(error) => eprintln!("the server did not start: {error}"),
            }
        });
        let client = ().serve(client_io).await?;
        Ok(Self {
            _temp: temp,
            root,
            client,
        })
    }

    async fn call(&self, tool: &'static str, arguments: Value) -> anyhow::Result<CallToolResult> {
        let arguments = arguments
            .as_object()
            .expect("tool arguments are an object")
            .clone();
        Ok(self
            .client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
            .await?)
    }

    /// Call a tool and take its structured result, failing the test if the
    /// tool reported an error.
    async fn ok(&self, tool: &'static str, arguments: Value) -> anyhow::Result<Value> {
        let result = self.call(tool, arguments).await?;
        assert_ne!(
            result.is_error,
            Some(true),
            "{tool} failed: {:?}",
            result.content
        );
        Ok(result
            .structured_content
            .unwrap_or_else(|| panic!("{tool} returned no structured content")))
    }

    /// Call a tool whose arguments cannot be deserialized, and give back
    /// what it said.
    ///
    /// Distinct from [`Self::refused`] because the two arrive by different
    /// routes: a tool's own `Err(ErrorData)` becomes a JSON-RPC error, while
    /// `rmcp` reports a parameter it could not deserialize as a normal
    /// result with `is_error` set. Both are refusals to a caller; keeping
    /// separate helpers means a test says which layer did the refusing.
    async fn rejected(&self, tool: &'static str, arguments: Value) -> anyhow::Result<String> {
        let result = self.call(tool, arguments).await?;
        assert_eq!(
            result.is_error,
            Some(true),
            "{tool} was expected to reject its arguments"
        );
        Ok(result
            .content
            .iter()
            .filter_map(|part| part.as_text().map(|text| text.text.clone()))
            .collect::<Vec<_>>()
            .join(" "))
    }

    /// Call a tool that is meant to be refused, and give back what it said.
    ///
    /// `rmcp` turns a tool's `Err(ErrorData)` into a JSON-RPC error rather
    /// than a result with `isError` set, so a refusal arrives here as a
    /// transport-level `Err`. That is the right shape for an argument the
    /// caller got wrong, which is all this server refuses.
    async fn refused(&self, tool: &'static str, arguments: Value) -> String {
        let arguments = arguments
            .as_object()
            .expect("tool arguments are an object")
            .clone();
        let sent = CallToolRequestParams::new(tool).with_arguments(arguments);
        match self.client.call_tool(sent).await {
            Err(error) => error.to_string(),
            Ok(result) => panic!("{tool} was expected to refuse, and returned {result:?}"),
        }
    }

    async fn read(&self, uri: &str) -> Result<String, rmcp::service::ServiceError> {
        let result = self
            .client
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

    /// Read a resource and keep the two things [`Self::read`] drops: the
    /// mime type it arrived as, and its `_meta`.
    ///
    /// Separate rather than folded into `read` because every other test
    /// wants the body alone, and a tuple at each of those call sites would
    /// be noise. `_meta` comes back as `{}` when absent, so a test asserting
    /// on a key says what it means either way.
    async fn read_parts(
        &self,
        uri: &str,
    ) -> Result<(String, Option<String>, Value), rmcp::service::ServiceError> {
        let result = self
            .client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await?;
        let content = result
            .contents
            .into_iter()
            .next()
            .expect("a read returned no contents");
        match content {
            rmcp::model::ResourceContents::TextResourceContents {
                text,
                mime_type,
                meta,
                ..
            } => Ok((
                text,
                mime_type,
                meta.map(|meta| Value::Object(meta.0)).unwrap_or(json!({})),
            )),
            other => panic!("a manual resource came back as a blob: {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_server_announces_what_it_can_do() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let info = served.client.peer_info().expect("the server sent its info");

    assert!(
        info.capabilities.tools.is_some(),
        "tools are not advertised"
    );
    assert!(
        info.capabilities.resources.is_some(),
        "resources are not advertised"
    );
    assert!(
        info.capabilities.completions.is_some(),
        "completions are not advertised"
    );
    // The instructions are what tells a model to prefer these tools over its
    // own memory of a flag, which is the whole reason the server exists.
    let instructions = info.instructions.as_deref().unwrap_or_default();
    assert!(
        instructions.contains("search_man"),
        "the instructions do not name the tool to start with: {instructions:?}"
    );
    Ok(())
}

/// The version a client is actually told, which until §61 nothing asserted.
///
/// `the_server_announces_what_it_can_do` above checks the capabilities and the
/// instructions out of the same handshake and stops there. So the one string
/// in `serverInfo` that identifies the code answering — the string two
/// sessions needed in §20 and a release gate greps a binary for — reached a
/// client unchecked, while the gate verified a `concat!` that no code path
/// serves.
#[tokio::test]
async fn the_handshake_names_the_build_that_is_answering() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let info = served.client.peer_info().expect("the server sent its info");
    let server_info = info
        .server_info
        .as_ref()
        .expect("the handshake carried no serverInfo at all");
    let reported = server_info.version.as_str();

    assert_eq!(
        reported,
        manpage_mcp_server::VERSION,
        "serverInfo.version is not the crate's VERSION"
    );
    // The crate version and the commit, joined — not one or the other. A
    // `0.1.1` with no build metadata reads as a release and names no tree.
    let (version, build) = reported
        .split_once('+')
        .unwrap_or_else(|| panic!("serverInfo.version carries no build metadata: {reported:?}"));
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert_eq!(build, manpage_mcp_server::BUILD);
    // And the same id the tools put in every response, so a caller comparing
    // a measurement against a handshake is comparing like with like.
    assert!(
        !build.is_empty() && build != "unknown",
        "the handshake names no commit: {reported:?}"
    );
    Ok(())
}

#[tokio::test]
async fn every_tool_is_listed_with_a_schema_a_model_can_read() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let tools = served.client.list_all_tools().await?;

    let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "forget_environment",
            "get_man_section",
            "get_see_also",
            "list_environments",
            "lookup_flag",
            "register_environment",
            "reindex_man_pages",
            "search_man",
        ]
    );

    for tool in &tools {
        let described = tool.description.as_deref().unwrap_or_default();
        assert!(
            described.len() > 40,
            "{} has no usable description",
            tool.name
        );
        assert_eq!(
            tool.input_schema.get("type").and_then(Value::as_str),
            Some("object"),
            "{}'s input schema is not an object",
            tool.name
        );
        // The output schema is what lets a client validate the structured
        // content instead of parsing prose out of a text block.
        assert!(
            tool.output_schema.is_some(),
            "{} publishes no output schema",
            tool.name
        );
    }

    let search = tools
        .iter()
        .find(|tool| tool.name == "search_man")
        .expect("search_man is listed");
    let required = search
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .expect("search_man has required arguments");
    assert_eq!(
        required
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>(),
        ["query"],
        "search_man should require the query and nothing else"
    );
    Ok(())
}

#[tokio::test]
async fn a_flag_query_publishes_the_flag_the_hit_matched_on() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let found = served
        .ok("search_man", json!({ "query": "--strip-components" }))
        .await?;

    let hits = found["hits"].as_array().expect("hits is an array");
    let first = hits.first().expect("a hit");
    assert_eq!(first["heading"], json!("OPTIONS"), "{found}");
    // The chunk is the hit and the flag is why. Without this a caller could
    // only tell from the snippet, which is cut from the whole section.
    assert_eq!(
        first["matched_flag"]["flags"],
        json!(["--strip-components"]),
        "{found}"
    );
    assert!(
        first["matched_flag"]["term"]
            .as_str()
            .is_some_and(|term| term.contains("strip-components")),
        "{found}"
    );

    // And a prose hit says nothing, rather than naming the flag nearest to
    // whatever matched.
    let prose = served
        .ok("search_man", json!({ "query": "streaming archive files" }))
        .await?;
    let description = prose["hits"]
        .as_array()
        .expect("hits is an array")
        .iter()
        .find(|hit| hit["heading"] == json!("DESCRIPTION"))
        .expect("a DESCRIPTION hit");
    assert_eq!(description["matched_flag"], json!(null), "{prose}");
    Ok(())
}

#[tokio::test]
async fn a_search_hands_back_hits_and_a_uri_for_each() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let found = served
        .ok("search_man", json!({ "query": "compress a file" }))
        .await?;

    let hits = found["hits"].as_array().expect("hits is an array");
    assert!(!hits.is_empty(), "nothing matched: {found}");
    assert!(
        hits.iter()
            .any(|hit| hit["page_name"] == "gzip" || hit["page_name"] == "tar"),
        "neither page matched a query about compression: {found}"
    );
    // The index here has no embedding model, and the server says so rather
    // than leaving a caller to wonder why prose queries are weaker. §42
    // replaced `semantic: false` with the mode and its reason, because
    // §38.6 measured `semantic: true` beside zero vectors and a caller
    // cannot tell the two apart from a boolean.
    assert_eq!(found["retrieval"], json!("lexical"), "{found}");
    assert_eq!(
        found["retrieval_reason"],
        json!("this build has no embedding model"),
        "{found}"
    );
    assert!(
        found.get("semantic").is_none(),
        "the replaced field is still published: {found}"
    );

    let first = &hits[0];
    let uri = first["chunk_uri"].as_str().expect("a hit carries a URI");
    assert!(
        uri.starts_with("man://"),
        "a hit's URI is not a manual URI: {uri}"
    );
    assert!(
        !first["snippet"].as_str().unwrap_or_default().is_empty(),
        "a hit came back with no snippet: {first}"
    );

    // The loop that makes the URI worth carrying: every hit's URI reads as
    // a resource, with no second lookup to work out what to ask for. The
    // two halves agree by construction — `manpage-index` builds the URI and
    // `resources::read` parses it — and nothing but a test keeps them
    // agreeing.
    for hit in hits {
        let uri = hit["chunk_uri"].as_str().expect("a hit carries a URI");
        let read = served
            .read(uri)
            .await
            .unwrap_or_else(|error| panic!("a hit's own URI did not read: {uri}: {error}"));
        let heading = hit["heading"].as_str().unwrap_or_default();
        assert!(
            read.contains(heading),
            "{uri} did not return the heading it names: {read}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_search_limit_is_clamped_rather_than_refused() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // Far past the cap. A caller that asks for a thousand chunks has
    // misunderstood the budget, and an error teaches it nothing it can act
    // on; the bound it actually got comes back in the response.
    let huge = served
        .ok("search_man", json!({ "query": "archive", "limit": 1000 }))
        .await?;
    assert_eq!(huge["limit"], json!(20));

    let none = served
        .ok("search_man", json!({ "query": "archive", "limit": 0 }))
        .await?;
    assert_eq!(none["limit"], json!(1));

    let one = served
        .ok("search_man", json!({ "query": "archive", "limit": 1 }))
        .await?;
    assert_eq!(one["hits"].as_array().map(Vec::len), Some(1));
    // A full page of hits is reported as possibly-not-the-end, so a caller
    // knows asking for more is worth a call.
    assert_eq!(one["may_have_more"], json!(true));
    Ok(())
}

/// Every search response names the build that answered it.
///
/// DESIGN.md §20. A stdio server keeps the build it was spawned with for
/// the client's whole session, so a caller can record a page of
/// measurements from a process that is hours stale. It happened. The only
/// defence is that each response says which code produced it.
#[tokio::test]
async fn a_search_response_names_the_build_that_answered() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let out = served
        .ok("search_man", json!({ "query": "archive" }))
        .await?;
    let build = out["build"].as_str().expect("a search names its build");
    assert!(!build.is_empty(), "an empty build id is worse than none");
    assert_eq!(build, manpage_mcp_server::BUILD);

    // And the same id is on the resource a caller reads when it writes the
    // corpus size into a baseline, which is where it gets recorded by
    // habit rather than by remembering to.
    let stats: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(stats["server_build"].as_str(), Some(build));
    Ok(())
}

/// A misspelled filter name is refused rather than dropped.
///
/// DESIGN.md §19. `sections` and `headings` default to empty, so before
/// `deny_unknown_fields` a caller that wrote `section` for `sections` got a
/// successful response over the whole corpus — byte-identical to sending no
/// filter — and nothing anywhere said the filter had been discarded. That is
/// the §12.4 failure arriving through the front door: the answer silently
/// widens past what the caller asked for.
///
/// A rejected call is a bug the caller can see and fix. An accepted one is a
/// wrong answer it cannot.
#[tokio::test]
async fn a_misspelled_filter_is_refused_rather_than_ignored() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // The correct spellings still work, so this test fails if the denial is
    // overzealous rather than only if it is absent.
    served
        .ok(
            "search_man",
            json!({ "query": "archive", "sections": ["1"], "headings": ["OPTIONS"] }),
        )
        .await?;

    for wrong in [
        json!({ "query": "archive", "section": ["1"] }),
        json!({ "query": "archive", "Sections": ["1"] }),
        json!({ "query": "archive", "heading": ["OPTIONS"] }),
        json!({ "query": "archive", "headers": ["OPTIONS"] }),
    ] {
        let said = served.rejected("search_man", wrong.clone()).await?;
        assert!(
            said.contains("unknown field"),
            "{wrong} should name the field it did not know, and said {said:?}"
        );
        // And it names the spellings it does know, so one round trip is
        // enough for a caller to correct itself.
        assert!(said.contains("sections"), "{said:?}");
    }

    // A wrong *type* was always rejected; asserted here so the two failure
    // modes stay distinguishable in one place.
    let typed = served
        .rejected("search_man", json!({ "query": "archive", "sections": [1] }))
        .await?;
    assert!(typed.contains("invalid type"), "{typed:?}");
    Ok(())
}

#[tokio::test]
async fn a_section_comes_back_with_the_headings_it_did_not_send() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let page = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "headings": ["EXIT STATUS"] }),
        )
        .await?;

    assert_eq!(page["page_name"], json!("tar"));
    assert_eq!(page["section"], json!("1"));
    let sections = page["sections"].as_array().expect("sections is an array");
    assert_eq!(sections.len(), 1, "asked for one heading, got {sections:?}");
    assert_eq!(sections[0]["heading"], json!("EXIT STATUS"));

    // The headings it did not ask for are the cheapest thing the response
    // can carry: they are the next call, already written out.
    let available: Vec<&str> = page["available_headings"]
        .as_array()
        .expect("available_headings is an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        available.contains(&"OPTIONS") && available.contains(&"DESCRIPTION"),
        "the other headings are missing: {available:?}"
    );

    let refs = page["see_also"].as_array().expect("see_also is an array");
    assert!(!refs.is_empty(), "tar(1) points at gzip(1) and nowhere(9)");
    Ok(())
}

#[tokio::test]
async fn a_section_body_is_bounded_and_says_so() -> anyhow::Result<()> {
    let served = Served::new().await?;
    // Asked for less than the floor. `manpage-index` will not clip below 200
    // characters and the server says so rather than pretending to, so what
    // comes back is 200 characters' worth and not 40.
    let page = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "headings": ["OPTIONS"], "max_chars": 40 }),
        )
        .await?;

    let section = &page["sections"][0];
    assert_eq!(section["truncated"], json!(true));
    assert_eq!(page["truncated"], json!(true), "the page does not say so");
    assert!(
        section["omitted_chars"].as_u64().unwrap_or(0) > 0,
        "truncated with nothing omitted: {section}"
    );
    let body = section["body"].as_str().unwrap_or_default();
    assert!(
        body.chars().count() <= 200,
        "the floor was exceeded, not just the request: {section}"
    );
    // The cut is at a word, not mid-token: a body ending in half a flag
    // name is worse than one ending early.
    assert!(
        !body.ends_with(|last: char| last.is_alphanumeric()) || body.split_whitespace().count() > 1,
        "the body was cut mid-word: {body:?}"
    );

    // And the whole response shares the budget, so five headings do not buy
    // five times the text.
    let five = served
        .ok(
            "get_man_section",
            json!({
                "name": "tar",
                "headings": ["NAME", "SYNOPSIS", "DESCRIPTION", "OPTIONS", "EXIT STATUS"],
                "max_chars": 200,
            }),
        )
        .await?;
    let total: usize = five["sections"]
        .as_array()
        .expect("sections is an array")
        .iter()
        .map(|section| section["body"].as_str().unwrap_or_default().chars().count())
        .sum();
    assert!(
        total <= 200,
        "five headings were handed five budgets: {total} characters"
    );
    Ok(())
}

#[tokio::test]
async fn a_page_that_is_not_installed_is_not_an_error() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // There is no such page, which is an answer. Reporting it as a failure
    // would invite a caller to retry it, and the other two page tools
    // already say it this way.
    for tool in ["get_man_section", "get_see_also"] {
        let missing = served.ok(tool, json!({ "name": "no-such-page" })).await?;
        assert_eq!(
            missing["page_found"],
            json!(false),
            "{tool} on a page that is not installed: {missing}"
        );
    }
    let flag = served
        .ok(
            "lookup_flag",
            json!({ "name": "no-such-page", "flag": "-x" }),
        )
        .await?;
    assert_eq!(flag["page_found"], json!(false));
    Ok(())
}

#[tokio::test]
async fn a_flag_lookup_is_exact_and_offers_the_near_misses() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let exact = served
        .ok(
            "lookup_flag",
            json!({ "name": "tar", "flag": "--strip-components" }),
        )
        .await?;
    assert_eq!(exact["page_found"], json!(true));
    let matches = exact["exact"].as_array().expect("exact is an array");
    assert_eq!(matches.len(), 1, "one entry defines it: {matches:?}");
    assert!(
        matches[0]["body"]
            .as_str()
            .unwrap_or_default()
            .contains("leading path elements"),
        "the match does not carry the flag's own prose: {}",
        matches[0]
    );

    // A flag the page does not have. The near misses are the point: a model
    // that guessed the name gets the real one back instead of nothing.
    let typo = served
        .ok(
            "lookup_flag",
            json!({ "name": "tar", "flag": "--strip-component" }),
        )
        .await?;
    assert_eq!(typo["page_found"], json!(true));
    assert!(
        typo["exact"].as_array().map(Vec::is_empty) == Some(true),
        "a flag that does not exist matched exactly: {typo}"
    );
    let near: Vec<String> = typo["near"]
        .as_array()
        .expect("near is an array")
        .iter()
        .flat_map(|hit| hit["flags"].as_array().cloned().unwrap_or_default())
        .filter_map(|flag| flag.as_str().map(str::to_owned))
        .collect();
    assert!(
        near.iter().any(|flag| flag == "--strip-components"),
        "the flag it meant is not among the near misses: {near:?}"
    );
    Ok(())
}

#[tokio::test]
async fn see_also_says_which_neighbours_this_machine_has() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let found = served.ok("get_see_also", json!({ "name": "tar" })).await?;

    assert_eq!(found["page_found"], json!(true));
    let refs = found["refs"].as_array().expect("refs is an array");
    let by_name: HashMap<&str, &Value> = refs
        .iter()
        .filter_map(|reference| {
            reference["target_name"]
                .as_str()
                .map(|name| (name, reference))
        })
        .collect();

    let gzip = by_name.get("gzip").expect("gzip(1) is referenced");
    assert_eq!(gzip["exists_locally"], json!(true));
    assert!(
        gzip["one_line_summary"]
            .as_str()
            .unwrap_or_default()
            .contains("compression"),
        "an installed neighbour came back without its summary: {gzip}"
    );

    // The reference that goes nowhere is the one worth being told about: it
    // stops a caller spending a call on a page this machine does not have.
    let nowhere = by_name.get("nowhere").expect("nowhere(9) is referenced");
    assert_eq!(nowhere["exists_locally"], json!(false));
    Ok(())
}

#[tokio::test]
async fn a_page_and_one_of_its_sections_are_readable_resources() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let templates = served.client.list_resource_templates(None).await?;
    let patterns: Vec<&str> = templates
        .resource_templates
        .iter()
        .map(|template| template.uri_template.as_str())
        .collect();
    assert!(
        patterns.contains(&"man://{section}/{name}")
            && patterns.contains(&"man://{section}/{name}/{heading}"),
        "the URI templates are not published: {patterns:?}"
    );

    let page = served.read("man://1/tar").await?;
    assert!(page.contains("# tar(1)"), "the page has no title: {page}");
    assert!(
        page.contains("man://1/tar/EXIT_STATUS"),
        "the page does not say how to read its sections: {page}"
    );

    // A heading arrives with underscores for spaces, because a URI segment
    // cannot hold a space and an escaped one would be unreadable in the
    // place these are most often read.
    let section = served.read("man://1/tar/EXIT_STATUS").await?;
    assert!(
        section.contains("## EXIT STATUS"),
        "the section was not rendered: {section}"
    );
    assert!(
        !section.contains("## OPTIONS"),
        "a URI naming one heading returned others: {section}"
    );
    Ok(())
}

#[tokio::test]
async fn a_uri_that_names_nothing_is_a_protocol_error() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // Resources are not tools: a URI that does not resolve is the protocol's
    // own not-found, not a result with a flag set in it.
    for uri in [
        "man://1/no-such-page",
        "man://1/tar/NO_SUCH_HEADING",
        "man://nonsense",
        "http://example.invalid/tar",
    ] {
        let read = served.read(uri).await;
        assert!(read.is_err(), "{uri} resolved to {read:?}");
    }
    Ok(())
}

#[tokio::test]
async fn the_index_reports_its_own_health_as_a_resource() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let listed = served.client.list_all_resources().await?;
    assert!(
        listed
            .iter()
            .any(|resource| resource.uri == "man://index/stats"),
        "the stats resource is not listed: {listed:?}"
    );

    let stats: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(stats["pages"], json!(2), "two pages were indexed: {stats}");
    assert!(
        stats["chunks"].as_u64().unwrap_or(0) >= 2,
        "the chunk count is missing: {stats}"
    );
    Ok(())
}

/// A body long enough that the default budget cannot hold it, and the
/// ceiling can.
fn verbose_page() -> String {
    use std::fmt::Write;
    let mut page = String::from(
        ".Dd January 1, 2024\n.Dt VERBOSE 1\n.Os\n.Sh NAME\n.Nm verbose\n\
         .Nd a page with more body than one budget and less than another\n\
         .Sh DESCRIPTION\n",
    );
    for n in 0..200 {
        let _ = writeln!(
            page,
            "Sentence {n} exists so that this section is longer than the \
             default budget and shorter than the ceiling."
        );
    }
    page
}

#[tokio::test]
async fn a_read_delivers_the_mime_type_it_was_listed_with() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // The defect this guards is not a wrong type, it is two types: the list
    // said `application/json` and `text/markdown` while every read went out
    // as `text/plain`, because `ResourceContents::text` fills that in and
    // nothing overrode it. A caller that believed the catalogue parsed
    // markdown as JSON or gave up on it.
    let listed = served.client.list_all_resources().await?;
    for resource in &listed {
        let declared = resource.mime_type.as_deref();
        let (_, delivered, _) = served.read_parts(&resource.uri).await?;
        assert_eq!(
            delivered.as_deref(),
            declared,
            "{} is listed as {declared:?} and read as {delivered:?}",
            resource.uri
        );
    }

    // And the templates, which `resources/list` does not carry, so the loop
    // above cannot see them.
    let templates = served.client.list_resource_templates(None).await?;
    for template in &templates.resource_templates {
        let declared = template.mime_type.as_deref();
        assert_eq!(
            declared,
            Some("text/markdown"),
            "{} is not declared as markdown",
            template.uri_template
        );
    }
    for uri in ["man://1/tar", "man://1/tar/OPTIONS"] {
        let (_, delivered, _) = served.read_parts(uri).await?;
        assert_eq!(
            delivered.as_deref(),
            Some("text/markdown"),
            "{uri} was delivered as {delivered:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_read_takes_a_budget_and_says_which_one_it_applied() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/verbose.1"), verbose_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    // The default is the tool's default, not the 20,000 this path used to
    // stop at: one body reached through two doors had two budgets, and a
    // caller learned the difference by diffing two responses.
    let (text, _, meta) = served.read_parts("man://1/verbose/DESCRIPTION").await?;
    assert_eq!(meta["manpage-rag/max_chars"], json!(8_000), "{meta}");
    assert_eq!(meta["manpage-rag/truncated"], json!(true), "{meta}");
    assert!(
        meta["manpage-rag/omitted_chars"].as_u64().unwrap_or(0) > 0,
        "a truncated read omitted nothing: {meta}"
    );
    // The prose note stays. It is legible exactly where the text stops, and
    // §18.5 asked for a field as well as it, not instead of it.
    assert!(
        text.contains("truncated"),
        "the body does not say it was cut: {text}"
    );

    // Asked for the ceiling, the same URI returns the whole thing.
    let (_, _, meta) = served
        .read_parts("man://1/verbose/DESCRIPTION?max_chars=40000")
        .await?;
    assert_eq!(meta["manpage-rag/max_chars"], json!(40_000), "{meta}");
    assert_eq!(meta["manpage-rag/truncated"], json!(false), "{meta}");
    assert_eq!(meta["manpage-rag/omitted_chars"], json!(0), "{meta}");

    // And the bounds are the tool's bounds, applied rather than advertised
    // (§11.2): a budget outside them is clamped into them and the response
    // says what was actually used.
    let (_, _, meta) = served
        .read_parts("man://1/verbose/DESCRIPTION?max_chars=1")
        .await?;
    assert_eq!(meta["manpage-rag/max_chars"], json!(200), "{meta}");
    let (_, _, meta) = served
        .read_parts("man://1/verbose/DESCRIPTION?max_chars=999999")
        .await?;
    assert_eq!(meta["manpage-rag/max_chars"], json!(40_000), "{meta}");
    Ok(())
}

#[tokio::test]
async fn a_parameter_the_read_path_does_not_take_is_refused() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // §19 arrived through the front door once already: a misspelled filter
    // was accepted and discarded, and the search silently widened past what
    // the caller asked for. The URI grammar is the same hazard with a
    // different spelling, so it gets the same answer — refused, by name.
    for uri in [
        "man://1/tar/OPTIONS?maxchars=200",
        "man://1/tar/OPTIONS?max_char=200",
        "man://1/tar/OPTIONS?max_chars=plenty",
        "man://1/tar/OPTIONS?max_chars",
        "man://1/tar/OPTIONS?environment=container",
        "man://index/stats?max_chars=200",
    ] {
        let read = served.read_parts(uri).await;
        assert!(read.is_err(), "{uri} was accepted: {read:?}");
    }

    // A URI with no query is untouched by any of that.
    let (text, _, _) = served.read_parts("man://1/tar/OPTIONS").await?;
    assert!(text.contains("## OPTIONS"), "{text}");
    Ok(())
}

#[tokio::test]
async fn completions_come_from_the_index_rather_than_a_guess() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let names = served
        .client
        .complete_resource_simple("man://{section}/{name}", "name", "t")
        .await?;
    assert_eq!(
        names,
        vec!["tar".to_string()],
        "a page name prefix did not complete"
    );

    // A heading only means something for a named page: `DESCRIPTION` is on
    // every page in the manual, so the page has to come first.
    let headings = served
        .client
        .complete_resource_argument(
            "man://{section}/{name}/{heading}",
            "heading",
            "O",
            Some(rmcp::model::CompletionContext::with_arguments(
                [("name".to_string(), "tar".to_string())]
                    .into_iter()
                    .collect(),
            )),
        )
        .await?;
    assert_eq!(
        headings.values,
        vec!["OPTIONS".to_string()],
        "a heading prefix did not complete for a named page"
    );

    let unanchored = served
        .client
        .complete_resource_simple("man://{section}/{name}/{heading}", "heading", "O")
        .await?;
    assert!(
        unanchored.is_empty(),
        "headings completed without a page: {unanchored:?}"
    );

    let nothing = served
        .client
        .complete_resource_simple("man://{section}/{name}", "whatever", "x")
        .await?;
    assert!(
        nothing.is_empty(),
        "an argument this server knows nothing about got suggestions: {nothing:?}"
    );
    Ok(())
}

#[tokio::test]
async fn an_environment_can_be_registered_listed_and_forgotten() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();

    let registered = served
        .ok(
            "register_environment",
            json!({ "name": "container", "roots": [root] }),
        )
        .await?;
    assert_eq!(registered["name"], json!("container"));
    // A registered tree is not one of this host's own, and the distinction
    // is load-bearing: an untrusted tree's `.so` includes may not leave it.
    assert_eq!(registered["trusted"], json!(false));

    let listed = served.ok("list_environments", json!({})).await?;
    let names: Vec<&str> = listed["environments"]
        .as_array()
        .expect("list_environments returns an object holding an array")
        .iter()
        .filter_map(|env| env["name"].as_str())
        .collect();
    assert!(
        names.contains(&"container"),
        "the registered tree is not listed: {names:?}"
    );

    let forgotten = served
        .ok("forget_environment", json!({ "name": "container" }))
        .await?;
    assert_eq!(forgotten["forgotten"], json!(true));

    // Forgetting what is already forgotten is the state the caller asked
    // for, so it is reported rather than refused.
    let again = served
        .ok("forget_environment", json!({ "name": "container" }))
        .await?;
    assert_eq!(again["forgotten"], json!(false));
    Ok(())
}

/// A hit from a named environment offers no `chunk_uri`, and says which
/// manual it is from.
///
/// §26.2: the two promises in the server's own instructions contradicted
/// each other. "Reading it as a resource returns that exact section, and the
/// URI is worth keeping in your notes because it stays valid" met "`node(1)`
/// from a container is never confused with `node(1)` here" — and a URI
/// carries no environment, so a hit from a registered tree handed back a URI
/// that read the host's page. No error, a plausible body, the wrong
/// machine's manual.
///
/// The test keeps the first promise by withdrawing it where it cannot be
/// kept, and checks the default path still keeps it in full, including the
/// round trip — because a fix that quietly stopped offering URIs at all
/// would also pass the first half of this.
#[tokio::test]
async fn a_hit_from_a_named_environment_offers_no_uri_to_read() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // A second tree, with a page whose body appears nowhere else, so a hit
    // on it is unambiguously the container's rather than the host's.
    let temp = served
        .root
        .parent()
        .expect("the fixture root has a parent")
        .to_path_buf();
    let container = temp.join("container");
    std::fs::create_dir_all(container.join("man1"))?;
    std::fs::write(container.join("man1/tar.1"), CONTAINER_TAR)?;
    let container = container.to_string_lossy().into_owned();

    served
        .ok(
            "register_environment",
            json!({ "name": "container", "roots": [container.clone()] }),
        )
        .await?;
    // Scoped, which is what the tool's description says the argument is
    // for: refresh a registered tree without walking the host's whole
    // manual.
    served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [container], "environment": "container" }),
        )
        .await?;

    let confined = served
        .ok(
            "search_man",
            json!({ "query": "CONTAINERONLYMARKER", "environment": "container" }),
        )
        .await?;
    let hits = confined["hits"].as_array().expect("hits is an array");
    assert!(
        !hits.is_empty(),
        "the container's own page was not found in its own environment: {confined}"
    );
    assert_eq!(
        confined["environment"],
        json!("container"),
        "the response does not say which manual answered: {confined}"
    );
    for hit in hits {
        assert_eq!(
            hit["chunk_uri"],
            Value::Null,
            "a confined hit still offered a URI that reads the host's page: {hit}"
        );
    }

    // The default path is untouched, and the promise it makes is kept: the
    // URI it hands back reads the thing it names.
    let open = served
        .ok("search_man", json!({ "query": "compress a file" }))
        .await?;
    assert_eq!(
        open["environment"],
        Value::Null,
        "an unconfined search claimed an environment: {open}"
    );
    let uri = open["hits"][0]["chunk_uri"]
        .as_str()
        .unwrap_or_else(|| panic!("an unconfined hit carries a URI: {open}"))
        .to_string();
    let body = served.read(&uri).await?;
    assert!(
        !body.trim().is_empty(),
        "the URI an unconfined hit handed back read back empty: {uri}"
    );
    Ok(())
}

/// Forgetting one of the host's own manuals is refused, and the corpus it
/// would have taken with it is still there.
///
/// `register_environment` has carried a guard against writing a discovered
/// environment since §3.3; `forget_environment` took the same name with no
/// guard at all, which is worse, because the name then resolves nowhere.
/// The second half of this test is the part worth having: it asserts the
/// *consequence* is absent rather than only that the refusal happened.
/// Requests that name no environment are the ones §26.1 measured failing.
#[tokio::test]
async fn a_discovered_manual_cannot_be_forgotten() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();

    let discovered = served.ok("list_environments", json!({})).await?["environments"]
        .as_array()
        .expect("an array")
        .iter()
        .find(|env| env["trusted"] == json!(true))
        .map(|env| env["name"].as_str().unwrap_or_default().to_string())
        .expect("the fixture's own manual was discovered");

    let refused = served
        .refused("forget_environment", json!({ "name": discovered }))
        .await;
    assert!(
        refused.contains("cannot be forgotten"),
        "a discovered manual was forgettable: {refused}"
    );
    assert!(
        refused.contains("-32602"),
        "the refusal is not the caller's fault: {refused}"
    );

    // What the missing guard cost, asserted as still not costing it. None of
    // these requests names an environment, which is why forgetting the
    // default one took the whole surface down with it.
    let found = served
        .ok("search_man", json!({ "query": "compress a file" }))
        .await?;
    assert!(
        !found["hits"]
            .as_array()
            .expect("hits is an array")
            .is_empty(),
        "search stopped answering after a refused forget: {found}"
    );
    let section = served
        .ok("get_man_section", json!({ "name": "gzip" }))
        .await?;
    assert_eq!(
        section["page_found"],
        json!(true),
        "the page stopped resolving after a refused forget: {section}"
    );
    let flag = served
        .ok("lookup_flag", json!({ "name": "gzip", "flag": "-d" }))
        .await?;
    assert_eq!(
        flag["page_found"],
        json!(true),
        "flag lookup stopped resolving after a refused forget: {flag}"
    );

    // The capability the guard narrows is still there: a registered tree can
    // be forgotten, which is what the tool's description promises.
    served
        .ok(
            "register_environment",
            json!({ "name": "container", "roots": [root] }),
        )
        .await?;
    let forgotten = served
        .ok("forget_environment", json!({ "name": "container" }))
        .await?;
    assert_eq!(
        forgotten["forgotten"],
        json!(true),
        "a registered tree could not be forgotten: {forgotten}"
    );
    Ok(())
}

/// A reindex path that is not a directory is refused, not obeyed.
///
/// `reindex_man_pages` validated its `paths` not at all, and a path that is
/// not there is read as "everything previously claimed here is gone": the
/// walk answered `dropped: 1, removed: 1, failed: 0` with no error and the
/// index was empty afterwards. `register_environment` already validates the
/// same kind of argument; this is that validation, and the assertion that
/// matters is the page count after the refusal.
#[tokio::test]
async fn a_reindex_path_that_is_not_there_is_refused_not_obeyed() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();

    let before: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(before["pages"], json!(2), "the fixture has two pages");

    let refused = served
        .refused(
            "reindex_man_pages",
            json!({ "paths": ["/no/such/directory"] }),
        )
        .await;
    assert!(
        refused.contains("is not a directory"),
        "a path that is not there was accepted: {refused}"
    );
    assert!(
        refused.contains("-32602"),
        "the refusal is not the caller's fault: {refused}"
    );

    let after: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(
        after["pages"], before["pages"],
        "a refused reindex still dropped pages: {after}"
    );
    let found = served
        .ok("search_man", json!({ "query": "compress a file" }))
        .await?;
    assert!(
        !found["hits"]
            .as_array()
            .expect("hits is an array")
            .is_empty(),
        "the corpus was emptied by a refused reindex: {found}"
    );

    // A real path still walks, so the validation refuses the typo and not
    // the tool.
    let walked = served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;
    assert!(
        walked.get("skipped").is_some() || walked.get("indexed").is_some(),
        "a valid path did not produce a walk: {walked}"
    );
    Ok(())
}

#[tokio::test]
async fn a_registered_tree_can_be_corrected_but_a_discovered_one_cannot_be_replaced()
-> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();
    let other = served.root.join("man1").to_string_lossy().into_owned();

    served
        .ok(
            "register_environment",
            json!({ "name": "container", "roots": [root.clone()] }),
        )
        .await?;

    // Registering the same name again corrects its roots, which is the only
    // way to fix a tree registered with the wrong ones.
    let corrected = served
        .ok(
            "register_environment",
            json!({ "name": "container", "roots": [other.clone()] }),
        )
        .await?;
    assert_eq!(
        corrected["roots"],
        json!([other]),
        "a registered tree's roots were not corrected"
    );

    // One of the host's own is a different matter. The underlying call is an
    // upsert, so without a guard this would silently replace the manual's
    // roots and flip `trusted` to false, which is what decides whether a
    // `.so` include may leave the tree.
    let discovered = served.ok("list_environments", json!({})).await?["environments"]
        .as_array()
        .expect("an array")
        .iter()
        .find(|env| env["trusted"] == json!(true))
        .map(|env| env["name"].as_str().unwrap_or_default().to_string())
        .expect("the fixture's own manual was discovered");

    let refused = served
        .refused(
            "register_environment",
            json!({ "name": discovered, "roots": [root] }),
        )
        .await;
    assert!(
        refused.contains("cannot be replaced"),
        "a discovered environment was replaceable: {refused}"
    );
    assert!(
        refused.contains("-32602"),
        "the refusal is not the caller's fault: {refused}"
    );

    // And it is untouched: still trusted, still its own roots.
    let after = served.ok("list_environments", json!({})).await?;
    let still = after["environments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|env| env["name"].as_str() == Some(discovered.as_str()))
        .expect("the host's own manual is still listed");
    assert_eq!(still["trusted"], json!(true), "{still}");
    assert_eq!(still["origin"], json!("Discovered"), "{still}");
    Ok(())
}

#[tokio::test]
async fn a_root_that_is_not_there_is_the_callers_fault() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let missing = served
        .refused(
            "register_environment",
            json!({ "name": "nowhere", "roots": ["/no/such/manual/tree"] }),
        )
        .await;
    assert!(
        missing.contains("/no/such/manual/tree"),
        "the refusal does not name the root: {missing}"
    );

    let empty = served
        .refused(
            "register_environment",
            json!({ "name": "empty", "roots": [] }),
        )
        .await;
    assert!(
        empty.contains("at least one root"),
        "an environment with no roots: {empty}"
    );

    // Nothing was registered by either.
    let listed = served.ok("list_environments", json!({})).await?;
    let names: Vec<&str> = listed["environments"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|env| env["name"].as_str())
        .collect();
    assert!(
        !names.contains(&"nowhere") && !names.contains(&"empty"),
        "a rejected environment was registered anyway: {names:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_name_for_an_environment_nobody_registered_is_reported_as_such() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // The caller can fix this by sending a different name, which is what
    // makes it an invalid parameter rather than a server fault.
    let said = served
        .refused(
            "search_man",
            json!({ "query": "archive", "environment": "not-a-thing" }),
        )
        .await;
    assert!(
        said.contains("not-a-thing"),
        "the error does not name the environment: {said}"
    );
    assert!(
        said.contains("-32602"),
        "an argument the caller can fix was not reported as one: {said}"
    );

    // An empty query is the other thing the caller can fix.
    let empty = served
        .refused("search_man", json!({ "query": "   " }))
        .await;
    assert!(
        empty.contains("-32602"),
        "an unsearchable query was not the caller's fault: {empty}"
    );
    Ok(())
}

#[tokio::test]
async fn a_reindex_reports_progress_to_a_caller_that_asked_for_it() -> anyhow::Result<()> {
    use std::sync::{Arc, Mutex};

    use rmcp::model::{ProgressNotificationParam, RequestParamsMeta};

    /// `(progress, total, message)` from one notification.
    type Tick = (f64, Option<f64>, Option<String>);

    /// A client that keeps the progress notifications it is sent.
    #[derive(Clone, Default)]
    struct Watcher(Arc<Mutex<Vec<Tick>>>);

    impl rmcp::ClientHandler for Watcher {
        async fn on_progress(
            &self,
            notification: ProgressNotificationParam,
            _context: rmcp::service::NotificationContext<rmcp::RoleClient>,
        ) {
            self.0.lock().unwrap().push((
                notification.progress,
                notification.total,
                notification.message,
            ));
        }
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("man");
    std::fs::create_dir_all(root.join("man1"))?;
    std::fs::write(root.join("man1/tar.1"), TAR)?;
    std::fs::write(root.join("man1/gzip.1"), GZIP)?;
    let index = ManIndex::open(temp.path().join("index"))?;
    let index = Index::new(index, temp.path().to_path_buf(), None);

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        if let Ok(server) = ManServer::new(index).serve(server_io).await {
            let _ = server.waiting().await;
        }
    });
    let watcher = Watcher::default();
    let client = watcher.clone().serve(client_io).await?;

    // The token is what asks for progress. Without one the server sends
    // none, which is what the protocol requires rather than a shortcut.
    let mut arguments = serde_json::Map::new();
    arguments.insert(
        "paths".to_string(),
        json!([root.to_string_lossy().into_owned()]),
    );
    let mut sent = CallToolRequestParams::new("reindex_man_pages").with_arguments(arguments);
    sent.set_progress_token(rmcp::model::ProgressToken(
        rmcp::model::NumberOrString::String("walk".into()),
    ));
    let result = client.call_tool(sent).await?;
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);

    let seen = watcher.0.lock().unwrap().clone();
    assert!(
        !seen.is_empty(),
        "a caller that asked for progress was told nothing"
    );
    // The last tick is the real total, whatever the throttle let through
    // before it: a caller's final reading has to be the finished one.
    let (progress, total, _) = seen.last().expect("at least one tick").clone();
    assert_eq!(
        Some(progress),
        total,
        "the last tick is not the total: {seen:?}"
    );
    assert!(
        seen.windows(2).all(|pair| pair[0].0 <= pair[1].0),
        "progress went backwards: {seen:?}"
    );

    // A pass is several phases costing wildly different amounts, and the
    // one number the protocol allows cannot say which is running. The
    // message can, and that is the difference between "slow" and "hung".
    let messages: Vec<String> = seen.iter().filter_map(|tick| tick.2.clone()).collect();
    assert_eq!(
        messages.len(),
        seen.len(),
        "a progress notification arrived with no message: {seen:?}"
    );
    assert!(
        messages.iter().any(|message| message.contains("parsing")),
        "no notification named the parse phase: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.contains("building the vector index")),
        "the longest step of a first index was never named: {messages:?}"
    );
    Ok(())
}

#[tokio::test]
async fn the_progress_granularity_is_the_callers_to_set_and_is_echoed() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();

    // Unasked, it is the server's default, and saying which is the point:
    // a caller cannot otherwise tell what granularity it got.
    let default = served
        .ok("reindex_man_pages", json!({ "paths": [root.clone()] }))
        .await?;
    assert_eq!(
        default["reports"],
        json!(manpage_index::progress::DEFAULT_REPORTS),
        "{default}"
    );

    // Asked for, it is honoured.
    let asked = served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [root.clone()], "reports": 7 }),
        )
        .await?;
    assert_eq!(asked["reports"], json!(7), "{asked}");

    // Clamped at both ends rather than refused, and the clamp is in the
    // response. A caller that asked for a notification per page of a large
    // manual learns here that it will not get one.
    let high = served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [root.clone()], "reports": 100_000 }),
        )
        .await?;
    assert_eq!(high["reports"], json!(1_000), "{high}");
    let low = served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [root], "reports": 0 }),
        )
        .await?;
    assert_eq!(
        low["reports"],
        json!(1),
        "zero reports would be a pass nobody can watch: {low}"
    );
    Ok(())
}

#[tokio::test]
async fn reindexing_through_the_tool_reports_what_it_did() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();

    // Nothing has changed since the fixture built the index, so both pages
    // are skipped on their fingerprint.
    let again = served
        .ok("reindex_man_pages", json!({ "paths": [root.clone()] }))
        .await?;
    assert_eq!(again["indexed"], json!(0));
    assert_eq!(again["skipped"], json!(2), "{again}");
    assert_eq!(again["failed"], json!(0));

    // A page that changed on disk is picked up, and only that page.
    std::fs::write(
        served.root.join("man1/gzip.1"),
        GZIP.replace("reducing their size on disk", "shrinking them considerably"),
    )?;
    let changed = served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;
    assert_eq!(changed["updated"], json!(1), "{changed}");
    assert_eq!(changed["skipped"], json!(1), "{changed}");

    let found = served
        .ok(
            "search_man",
            json!({ "query": "shrinking them considerably" }),
        )
        .await?;
    assert!(
        found["hits"]
            .as_array()
            .map(|hits| hits.iter().any(|hit| hit["page_name"] == "gzip"))
            == Some(true),
        "the rewritten page is not searchable: {found}"
    );
    Ok(())
}

/// A fixture page under a given name, for the tests that need many of them.
///
/// `.Dd` and `.Os` are not decoration: without them the parser does not take
/// the page, which the `CONTAINER_TAR` comment above records costing a
/// failing run to learn.
fn fixture_page(name: &str) -> String {
    format!(
        ".Dd January 1, 2024\n.Dt {upper} 1\n.Os\n.Sh NAME\n.Nm {name}\n\
         .Nd a fixture page\n.Sh DESCRIPTION\nNothing to see here.\n",
        upper = name.to_uppercase(),
    )
}

#[tokio::test]
async fn a_completion_list_that_was_cut_short_states_no_total() -> anyhow::Result<()> {
    let served = Served::new().await?;
    // Sixty page names sharing a prefix, so one keystroke's worth of help
    // has more candidates than a completion response may carry. Fifty is
    // the server's limit and it asks the index for fifty-one, so sixty is
    // comfortably past the edge rather than on it.
    for n in 0..60 {
        let name = format!("widget{n:02}");
        std::fs::write(
            served.root.join(format!("man1/{name}.1")),
            fixture_page(&name),
        )?;
    }
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    let cut = served
        .client
        .complete_resource_argument("man://{section}/{name}", "name", "widget", None)
        .await?;
    assert_eq!(cut.values.len(), 50, "the limit was not applied: {cut:?}");
    assert_eq!(cut.has_more, Some(true), "{cut:?}");
    // The protocol's `total` is the count of every option, not of the ones
    // in this response. The server does not know it here — it asked for
    // fifty-one and got fifty-one — so it must not state one. It used to
    // state `offered.len()`, which told a caller there were exactly fifty
    // pages beginning with `widget` when there are sixty (DESIGN.md §26.10).
    assert_eq!(
        cut.total, None,
        "a truncated list claimed a total of {:?}",
        cut.total
    );

    // And where the list *is* exhaustive the count is known, so it is sent:
    // an absent `total` has to mean "unknown" for a present one to mean
    // anything.
    let whole = served
        .client
        .complete_resource_argument("man://{section}/{name}", "name", "ta", None)
        .await?;
    assert_eq!(whole.values, vec!["tar".to_string()], "{whole:?}");
    assert_eq!(whole.has_more, Some(false), "{whole:?}");
    assert_eq!(whole.total, Some(1), "{whole:?}");
    Ok(())
}

/// The three page tools say which manual and which build answered.
///
/// §20 put `build` on `SearchOut` while looking at search; §24.5 recorded
/// that the other three were left out and that a caller recording their
/// output could not attribute it to a commit; §27 did search's half of the
/// environment echo and left these. The assertion worth having is the
/// second half: a response from a registered tree and one from the host are
/// otherwise identical in every content-free field, so without the echo a
/// recorded answer cannot be told from the wrong machine's.
#[tokio::test]
async fn every_page_tool_names_the_manual_and_the_build_that_answered() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // Unconfined first: `environment` is null rather than a guess at which
    // of the host's own trees answered, which is not something the
    // retrievers report.
    for (tool, arguments) in [
        ("get_man_section", json!({ "name": "tar" })),
        ("lookup_flag", json!({ "name": "tar", "flag": "-z" })),
        ("get_see_also", json!({ "name": "tar" })),
    ] {
        let answered = served.ok(tool, arguments).await?;
        // Present and null, not absent: indexing a `Value` gives `Null` for
        // a key that is not there, so a test that only compared against
        // `Null` would pass on a response with no such field at all.
        assert!(
            answered
                .as_object()
                .is_some_and(|fields| fields.contains_key("environment")),
            "{tool} has no environment field: {answered}"
        );
        assert_eq!(
            answered["environment"],
            Value::Null,
            "{tool} claimed an environment nobody asked for: {answered}"
        );
        let build = answered["build"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool} does not say which build answered: {answered}"));
        assert!(!build.is_empty(), "{tool} reported an empty build");
    }

    // Which page an unconfined call answers from, asserted here rather than
    // after the registration below, because here the index holds exactly one
    // `tar(1)` and the answer is therefore the host's by construction.
    let host = served
        .ok("get_man_section", json!({ "name": "tar" }))
        .await?;
    assert_eq!(
        host["summary"],
        json!("manipulate tape archives"),
        "the host's own page did not answer: {host}"
    );

    // And a tree registered under a name of its own, whose `tar(1)` is a
    // different page from the host's.
    let temp = served
        .root
        .parent()
        .expect("the fixture root has a parent")
        .to_path_buf();
    let container = temp.join("attribution");
    std::fs::create_dir_all(container.join("man1"))?;
    std::fs::write(container.join("man1/tar.1"), CONTAINER_TAR)?;
    let container = container.to_string_lossy().into_owned();
    served
        .ok(
            "register_environment",
            json!({ "name": "elsewhere", "roots": [container.clone()] }),
        )
        .await?;
    served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [container], "environment": "elsewhere" }),
        )
        .await?;

    let foreign = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "environment": "elsewhere" }),
        )
        .await?;
    assert_eq!(foreign["environment"], json!("elsewhere"), "{foreign}");
    assert_eq!(
        foreign["summary"],
        json!("FOREIGN tar from a container"),
        "the registered tree's own page did not answer: {foreign}"
    );
    // The unconfined call still claims no environment, which is the whole of
    // what this test is for. Which of the two `tar(1)` pages it answers from
    // is deliberately not asserted: a pass confined to `paths` and scoped to
    // a registered environment re-puts every *discovered* environment over
    // those paths, so `host`'s roots become the container's and `host` ends
    // up claiming both pages. `find_page` orders by section group and these
    // two tie, leaving the winner to sqlite's row order — this assertion
    // held here and failed on CI. See §30.9.
    let unconfined = served
        .ok("get_man_section", json!({ "name": "tar" }))
        .await?;
    assert_eq!(unconfined["environment"], Value::Null, "{unconfined}");
    assert_eq!(unconfined["page_found"], json!(true), "{unconfined}");

    // A page the named manual does not have is still attributed. §26.8
    // measured this case answering `page_found: false` for a page that is
    // in the tree but unwalked, so it is the answer most in need of saying
    // which manual it is an answer from.
    let absent = served
        .ok(
            "get_man_section",
            json!({ "name": "gzip", "environment": "elsewhere" }),
        )
        .await?;
    assert_eq!(absent["page_found"], json!(false), "{absent}");
    assert_eq!(absent["environment"], json!("elsewhere"), "{absent}");
    assert!(absent["build"].is_string(), "{absent}");

    for tool in ["lookup_flag", "get_see_also"] {
        let mut arguments = json!({ "name": "tar", "environment": "elsewhere" });
        if tool == "lookup_flag" {
            arguments["flag"] = json!("-z");
        }
        let answered = served.ok(tool, arguments).await?;
        assert_eq!(
            answered["environment"],
            json!("elsewhere"),
            "{tool} does not say which manual answered: {answered}"
        );
        assert!(answered["build"].is_string(), "{tool}: {answered}");
    }
    Ok(())
}

/// A page documenting one flag forty times over, each with a paragraph of
/// body.
///
/// This is `java -XX` in miniature: §26.3 measured 186 entries and 72,408
/// characters for that one call, because the index stores one flag string
/// per entry and a flag family has an entry each. Forty entries of about
/// 420 characters is enough to spend the 8,000-character default twice over
/// while staying a fixture rather than a corpus.
fn many_entries_page() -> String {
    let mut page = String::from(
        ".Dd January 1, 2024\n.Dt WIDGETCTL 1\n.Os\n.Sh NAME\n.Nm widgetctl\n\
         .Nd control widgets\n.Sh SYNOPSIS\n.Nm\n.Op Fl z\n.Sh OPTIONS\n\
         .Bl -tag -width indent\n",
    );
    for n in 0..40 {
        page.push_str(".It Fl z\n");
        page.push_str(&format!(
            "Variant {n:02} of the compression behaviour. {}\n",
            "This sentence is here to give the entry a body long enough to \
             matter against a character budget, and it is repeated so the \
             entry is not a one-liner. "
                .repeat(2),
        ));
    }
    page.push_str(".El\n");
    page
}

#[tokio::test]
async fn a_flag_lookup_is_bounded_and_says_what_it_left_out() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/widgetctl.1"), many_entries_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    /// Entries returned, characters of body across all of them.
    fn weigh(answered: &Value) -> (usize, usize) {
        let entries = answered["exact"].as_array().expect("exact is an array");
        let chars = entries
            .iter()
            .map(|entry| entry["body"].as_str().unwrap_or_default().chars().count())
            .sum();
        (entries.len(), chars)
    }

    // The call a caller that says nothing makes, first and deliberately:
    // it is the one the unbounded server also answers, so this assertion
    // is the one that reports the defect as a number rather than as a
    // refused parameter.
    let defaulted = served
        .ok("lookup_flag", json!({ "name": "widgetctl", "flag": "-z" }))
        .await?;
    let (_, default_chars) = weigh(&defaulted);
    assert!(
        default_chars <= 8_000,
        "the default budget was exceeded: {default_chars} chars of body in one \
         flag lookup"
    );
    assert_eq!(defaulted["max_chars"], json!(8_000), "{defaulted}");
    assert_eq!(defaulted["truncated"], json!(true), "{defaulted}");
    assert!(
        defaulted["omitted_matches"].as_u64().unwrap_or(0) > 0,
        "entries were dropped and not counted: {defaulted}"
    );

    // The ceiling, to establish there was something here to bound.
    let whole = served
        .ok(
            "lookup_flag",
            json!({ "name": "widgetctl", "flag": "-z", "max_chars": 40_000 }),
        )
        .await?;
    let (all_entries, all_chars) = weigh(&whole);
    assert!(
        all_entries >= 20 && all_chars > 8_000,
        "the fixture does not exceed the default budget: {all_entries} entries, {all_chars} chars"
    );
    assert_eq!(whole["omitted_matches"], json!(0), "{whole}");
    assert_eq!(whole["truncated"], json!(false), "{whole}");
    assert_eq!(whole["max_chars"], json!(40_000), "{whole}");

    // Asked for less than the floor. The clamp applies and is reported, so
    // a caller can tell its own budget from the server's (§26.5).
    let floored = served
        .ok(
            "lookup_flag",
            json!({ "name": "widgetctl", "flag": "-z", "max_chars": 1 }),
        )
        .await?;
    assert_eq!(floored["max_chars"], json!(200), "{floored}");
    let (floored_entries, floored_chars) = weigh(&floored);
    assert!(
        floored_chars <= 200,
        "the floor was exceeded: {floored_chars} chars"
    );
    // And the one entry it had room for is still there. An empty `exact`
    // beside `page_found: true` is how this tool says there is no such
    // flag, and no budget may be able to say that.
    assert_eq!(floored["page_found"], json!(true), "{floored}");
    assert_eq!(
        floored_entries, 1,
        "the floor returned {floored_entries} entries: {floored}"
    );
    assert_eq!(floored["exact"][0]["truncated"], json!(true), "{floored}");
    assert!(
        floored["exact"][0]["omitted_chars"].as_u64().unwrap_or(0) > 0,
        "an entry was cut with nothing omitted: {floored}"
    );
    assert_eq!(
        floored["omitted_matches"],
        json!(all_entries - 1),
        "{floored}"
    );

    // An ordinary one-entry lookup is untouched by any of this: whole body,
    // nothing omitted, nothing claiming to have been cut.
    let ordinary = served
        .ok("lookup_flag", json!({ "name": "tar", "flag": "-C" }))
        .await?;
    assert_eq!(ordinary["truncated"], json!(false), "{ordinary}");
    assert_eq!(ordinary["omitted_matches"], json!(0), "{ordinary}");
    assert_eq!(
        ordinary["exact"][0]["truncated"],
        json!(false),
        "{ordinary}"
    );
    assert!(
        ordinary["exact"][0]["body"]
            .as_str()
            .unwrap_or_default()
            .contains("Change to the given directory"),
        "{ordinary}"
    );
    Ok(())
}

/// A page with more headings and cross references than a small budget can
/// carry.
///
/// `zshall(1)` in miniature: §26.4 measured it returning 170 headings and
/// 60 cross references — 10,525 characters — whatever `max_chars` was set
/// to, and reporting `truncated: false`.
fn many_headings_page() -> String {
    let mut page = String::from(
        ".Dd January 1, 2024\n.Dt SPRAWL 1\n.Os\n.Sh NAME\n.Nm sprawl\n\
         .Nd a page with a great many headings\n.Sh SYNOPSIS\n.Nm\n",
    );
    for n in 0..40 {
        page.push_str(&format!(
            ".Sh SECTION NUMBER {n:02} OF THIS SPRAWLING PAGE\nA paragraph.\n"
        ));
    }
    page.push_str(".Sh SEE ALSO\n");
    for n in 0..40 {
        page.push_str(&format!(".Xr neighbour{n:02} 1 ,\n"));
    }
    page.push_str(".Xr gzip 1\n");
    page
}

#[tokio::test]
async fn a_section_budget_reaches_the_lists_beside_the_bodies() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/sprawl.1"), many_headings_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    // A caller that asked for 200 characters. §26.4's measurement is that
    // it used to get the whole heading list and the whole see-also list
    // regardless, and `truncated: false` with it. The assertion is on the
    // size of the response, because that is the thing the knob claims to
    // govern and the thing a caller pays for.
    let small = served
        .ok(
            "get_man_section",
            json!({ "name": "sprawl", "max_chars": 200 }),
        )
        .await?;
    let whole_response = serde_json::to_string(&small)?.chars().count();
    // 800 characters as measured, against 6,193 from the unbounded server
    // on the same fixture. The threshold has headroom because the point is
    // that the knob reaches the response at all, not that it lands on one
    // number.
    assert!(
        whole_response < 1_500,
        "a 200-character budget produced a {whole_response}-character response: {small}"
    );
    assert_eq!(small["max_chars"], json!(200), "{small}");
    assert_eq!(
        small["truncated"],
        json!(true),
        "a response that dropped headings and references says it is whole: {small}"
    );
    assert!(
        small["omitted_headings"].as_u64().unwrap_or(0) > 0,
        "headings were dropped and not counted: {small}"
    );
    assert!(
        small["omitted_see_also"].as_u64().unwrap_or(0) > 0,
        "cross references were dropped and not counted: {small}"
    );
    // The lists share one budget of the same size as the bodies', so the
    // response's text is bounded at twice what was asked for. Counted the
    // way the server counts it.
    let list_chars: usize = small["available_headings"]
        .as_array()
        .expect("available_headings is an array")
        .iter()
        .map(|heading| heading.as_str().unwrap_or_default().len())
        .sum::<usize>()
        + small["see_also"]
            .as_array()
            .expect("see_also is an array")
            .iter()
            .map(|reference| {
                reference["target_name"].as_str().unwrap_or_default().len()
                    + reference["target_section"]
                        .as_str()
                        .unwrap_or_default()
                        .len()
                    + reference["one_line_summary"]
                        .as_str()
                        .unwrap_or_default()
                        .len()
            })
            .sum::<usize>()
        + small["other_sections"]
            .as_array()
            .expect("other_sections is an array")
            .iter()
            .map(|section| section.as_str().unwrap_or_default().len())
            .sum::<usize>();
    assert!(
        list_chars <= 200,
        "the lists spent {list_chars} characters against a 200-character budget: {small}"
    );

    // At the ceiling the whole page comes back and nothing claims to have
    // been left out, so the counts are not reporting a bound that bit
    // every time.
    let large = served
        .ok(
            "get_man_section",
            json!({ "name": "sprawl", "max_chars": 40_000 }),
        )
        .await?;
    assert_eq!(large["omitted_headings"], json!(0), "{large}");
    assert_eq!(large["omitted_see_also"], json!(0), "{large}");
    assert_eq!(large["omitted_other_sections"], json!(0), "{large}");
    assert_eq!(large["truncated"], json!(false), "{large}");
    assert!(
        large["available_headings"].as_array().map(Vec::len) == Some(43),
        "the page's headings did not all come back: {}",
        large["available_headings"]
    );

    // Both ends of the clamp are now visible in one response rather than
    // only by diffing two (§26.5).
    for (asked, applied) in [(1_u64, 200_u64), (1_000_000_000, 40_000)] {
        let clamped = served
            .ok(
                "get_man_section",
                json!({ "name": "tar", "max_chars": asked }),
            )
            .await?;
        assert_eq!(
            clamped["max_chars"],
            json!(applied),
            "max_chars {asked} was applied as {} and not {applied}",
            clamped["max_chars"]
        );
    }
    Ok(())
}

/// The same `max_chars` bounds the same page through both doors.
///
/// §30.5 gave the lists a budget and put it in `get_man_section`. §38.3
/// measured the other door onto the same text: `man://1/zshall?max_chars=200`
/// returned 9,881 characters of which 34 were body — 0.34%, which is §26.4's
/// own figure for the defect §30.5 was fixing. `?max_chars=50` and
/// `?max_chars=999999` returned byte-identical text, because the only thing
/// the budget reached was a body that was already small.
///
/// So this asserts the property rather than either door's number: one page,
/// one budget, two doors, comparable sizes. §38.16 names it as one of two
/// tests that would have caught two of that section's three
/// one-of-two-things findings, and it is the whole of the first.
#[tokio::test]
async fn one_budget_bounds_a_page_through_both_doors() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/sprawl.1"), many_headings_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    // The budget has to bite on the lists for this to be measuring anything,
    // which the sprawl fixture's 43 headings and 41 cross references ensure
    // at 200 characters.
    let tool = served
        .ok(
            "get_man_section",
            json!({ "name": "sprawl", "max_chars": 200 }),
        )
        .await?;
    assert_eq!(tool["truncated"], json!(true), "{tool}");

    let (small, _, meta) = served.read_parts("man://1/sprawl?max_chars=200").await?;
    let (large, _, _) = served.read_parts("man://1/sprawl?max_chars=40000").await?;

    // The two doors need not agree character for character — one is JSON and
    // one is markdown with URIs in it — but a read that spends a 200-character
    // budget cannot come back the same size as one that spends 40,000.
    assert!(
        small.chars().count() * 2 < large.chars().count(),
        "a 200-character read ({} chars) is not meaningfully smaller than a \
         40,000-character one ({} chars): the budget reaches one of them",
        small.chars().count(),
        large.chars().count()
    );

    // And it says so, in the place §24.3 put for saying so.
    assert_eq!(meta["manpage-rag/truncated"], json!(true), "{meta}");
    assert!(
        meta["manpage-rag/omitted_headings"].as_u64().unwrap_or(0) > 0,
        "the read dropped headings and counted none: {meta}"
    );
    assert!(
        meta["manpage-rag/omitted_see_also"].as_u64().unwrap_or(0) > 0,
        "the read dropped cross references and counted none: {meta}"
    );
    assert_eq!(meta["manpage-rag/max_chars"], json!(200), "{meta}");
    // The sixth key, asserted for being there and for being zero rather
    // than for a cut. `other_sections` is spent first of the three and a
    // section name costs one to three characters, so no real page reaches
    // the ~70 sections it would take to drop one — which is why this key
    // had no assertion anywhere until §57. The prefix has since been
    // renamed from `man-rag/`, and that pass did carry all six keys; this
    // assertion is what makes the next one fail instead of succeeding
    // quietly on five. A missing key indexes to `null` here, so it catches
    // an absent key as well as a wrong count.
    assert_eq!(
        meta["manpage-rag/omitted_other_sections"],
        json!(0),
        "{meta}"
    );

    // The tool door and the resource door drop the same entries, because
    // they spend one budget through one function in one order. This is the
    // assertion that fails if either grows its own copy.
    let kept = small.matches("- `man://1/sprawl/").count();
    let listed = tool["available_headings"]
        .as_array()
        .map(Vec::len)
        .unwrap_or_default();
    assert_eq!(
        kept, listed,
        "the two doors kept different numbers of headings for one budget: \
         {kept} in the read, {listed} in the tool"
    );

    // At the ceiling neither door claims a cut.
    let (_, _, whole) = served.read_parts("man://1/sprawl?max_chars=40000").await?;
    assert_eq!(whole["manpage-rag/truncated"], json!(false), "{whole}");
    assert_eq!(whole["manpage-rag/omitted_headings"], json!(0), "{whole}");
    assert_eq!(whole["manpage-rag/omitted_see_also"], json!(0), "{whole}");
    assert_eq!(
        whole["manpage-rag/omitted_other_sections"],
        json!(0),
        "{whole}"
    );
    Ok(())
}

/// Every `man://` URI in a published description is one this index can read.
///
/// §38.12: the heading template's worked example was
/// `man://8/mount/EXIT_STATUS`, copied into DESIGN §7 as well, and on macOS
/// `mount(8)` documents its exit status inside `DESCRIPTION` — so the one
/// example a caller has to go on answered `-32002`. An example in a
/// published description is a claim about this index, and nothing checked it.
///
/// The limit is worth stating: this runs against the fixture, so it can only
/// hold examples whose page the fixture has. The percent-escaping example is
/// a real `3pm` page and is skipped here by that rule rather than by name,
/// and `assert!(checked >= 2)` keeps the skip from swallowing the test.
#[tokio::test]
async fn published_examples_are_readable() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let templates = served.client.list_resource_templates(None).await?;

    let mut checked = 0;
    for template in &templates.resource_templates {
        let description = template.description.clone().unwrap_or_default();
        for word in description.split_whitespace() {
            let candidate = word.trim_matches(|c: char| "`.,;:()".contains(c));
            if !candidate.starts_with("man://") || candidate.contains('{') {
                continue;
            }
            // Does this index hold the page at all? Two segments after the
            // scheme name it; a fixture that lacks the page is not evidence
            // about the example.
            let segments: Vec<&str> = candidate
                .trim_start_matches("man://")
                .splitn(3, '/')
                .collect();
            let page = format!("man://{}/{}", segments[0], segments[1]);
            if served.read(&page).await.is_err() {
                continue;
            }
            checked += 1;
            assert!(
                served.read(candidate).await.is_ok(),
                "the published example {candidate} is not readable from this index, \
                 which is what a caller following it would discover"
            );
        }
    }
    assert!(
        checked >= 2,
        "only {checked} published example URIs were checked; the templates carry \
         a page and a heading example this fixture holds"
    );
    Ok(())
}

/// One derivation answers both doors, so they cannot contradict each other.
///
/// §38.6 measured the contradiction in both directions: a fully embedded
/// index served by a build with no weights reported a 93.9% recall it could
/// not reproduce, and a corpus with zero vectors served by a build that had
/// them reported `semantic: true`. §41.4 asked for one function behind two
/// doors, which is what §39.2 did for the list budget, and this is the
/// assertion that the two doors read it.
///
/// The fixture is lexical-only — `Index::new(.., None)` — so the mode is
/// `lexical` and the reason is the build. That is the case a test can make
/// without the weights; the other two rows of §41.5's table need a model on
/// disk and are measured by hand (§42.5).
#[tokio::test]
async fn one_derivation_answers_both_doors() -> anyhow::Result<()> {
    let served = Served::new().await?;

    let found = served
        .ok("search_man", json!({ "query": "compress a file" }))
        .await?;
    let stats: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;

    assert_eq!(found["retrieval"], json!("lexical"), "{found}");
    assert_eq!(
        found["retrieval_reason"],
        json!("this build has no embedding model"),
        "{found}"
    );
    // The point of the test: not the value, but that one fact reaches both.
    assert_eq!(
        found["retrieval"], stats["retrieval"],
        "the two doors disagree about what retrieves: search said {}, stats said {}",
        found["retrieval"], stats["retrieval"]
    );
    assert_eq!(
        found["retrieval_reason"], stats["retrieval_reason"],
        "the two doors disagree about why: {stats}"
    );
    // And the field it replaced is gone from both, rather than left beside
    // its replacement saying the same thing differently.
    assert!(found.get("semantic").is_none(), "{found}");
    assert!(stats.get("semantic").is_none(), "{stats}");
    Ok(())
}

/// A cold index is a tool that ran and failed, not an argument that was wrong.
///
/// §38.2: five of the seven doors a model has answered `-32602 no
/// environment named host` — naming an argument none of those calls sent —
/// and it is the only finding in that section that costs a caller the whole
/// server. §38.16 weighed three error codes; §38.10, one subsection later,
/// had already established that 2025-11-25 reserves `isError: true` for a
/// tool that ran and failed. §41.6 chose that channel and §42.3 is the
/// implementation.
///
/// What this asserts is the channel and the text, not a code: that the four
/// tools come back as results rather than transport errors, that each names
/// the call that fixes it, and that none of them says `environment` — which
/// is the word that sent §38.2's model off trying other arguments.
#[tokio::test]
async fn a_cold_index_fails_as_a_tool_and_names_the_recovery() -> anyhow::Result<()> {
    let served = Served::cold().await?;

    for (tool, arguments) in [
        ("search_man", json!({ "query": "compress a file" })),
        ("get_man_section", json!({ "name": "tar" })),
        ("lookup_flag", json!({ "name": "tar", "flag": "-x" })),
        ("get_see_also", json!({ "name": "tar" })),
    ] {
        // `call` rather than `refused`: arriving here at all is half the
        // assertion, since a protocol error would come back as a transport
        // `Err` and never reach this line.
        let result = served.call(tool, arguments).await?;
        assert_eq!(
            result.is_error,
            Some(true),
            "{tool} on a cold index did not report a tool-level failure: {result:?}"
        );
        let text = result
            .content
            .iter()
            .filter_map(|part| part.as_text().map(|text| text.text.clone()))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("reindex_man_pages"),
            "{tool} failed without naming the call that fixes it: {text}"
        );
        assert!(
            !text.contains("environment"),
            "{tool} still blames an argument the caller did not send: {text}"
        );
    }

    // The resource door cannot name an environment at all, so its cold case
    // is unambiguous and keeps the code §11.2 gave it.
    let refused = served
        .client
        .read_resource(ReadResourceRequestParams::new("man://1/tar"))
        .await
        .expect_err("a read against a cold index is not an answer");
    let said = refused.to_string();
    assert!(
        said.contains("reindex_man_pages"),
        "the read failed without naming the recovery: {said}"
    );

    // And the one door that does answer says what state it is in.
    let stats: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(stats["pages"], json!(0), "{stats}");
    assert_eq!(stats["retrieval"], json!("none"), "{stats}");

    // §38.10's row five is a caller's mistake and stays where it was: this
    // is the assertion that §42.3 did not swallow every failure into the
    // tool channel.
    let named = served
        .refused(
            "search_man",
            json!({ "query": "tar", "environment": "nope" }),
        )
        .await;
    assert!(
        named.contains("nope"),
        "naming an environment that does not exist stopped being the caller's mistake: {named}"
    );
    Ok(())
}

/// A flag that differs only in case survives a family too large to offer.
///
/// §43.4. `near_flags` lowercases both sides and the exact lookup does not,
/// so a case-insensitive rescue has always been delivered by the distance-0
/// path: `-W` on `g++-16` has no exact entry — the page documents `-w` — and
/// the near list returned it. §43's prefix rule nearly dropped that on the
/// floor, because `W` is a family of 498 on that page and a family that
/// large is not offered. The measurement is what caught it, and the fix is
/// that a flag which *is* the query but for case is a correction rather
/// than a menu item.
#[tokio::test]
async fn a_case_difference_is_offered_even_from_a_family_too_large_to_list() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/prefixctl.1"), prefix_flags_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    let found = served
        .ok("lookup_flag", json!({ "name": "prefixctl", "flag": "-H" }))
        .await?;
    assert_eq!(
        found["exact"].as_array().map(Vec::len),
        Some(0),
        "the fixture documents --h and not --H: {found}"
    );
    assert_eq!(found["near_by_prefix"], json!(true), "{found}");
    // Twelve begin with `h`, which is past the point where a menu is
    // offered — and one of them is the query in another case.
    assert_eq!(found["near_found"], json!(12), "{found}");
    let near = found["near"].as_array().expect("near is an array");
    assert_eq!(
        near.len(),
        1,
        "the case-insensitive correction was lost with the menu: {found}"
    );
    assert_eq!(near[0]["term"], json!("--h"), "{found}");
    Ok(())
}

/// A flag too short to compare for resemblance gets a rule of its own.
///
/// §38.9 proved — by arithmetic on two constants, not by measurement — that
/// `near` is empty for any flag of two bare characters or fewer with no
/// exact match: the edit budget is `min(n/4, 3)`, which is zero below four
/// characters, and containment needs three characters of agreement. Driven
/// against the host's index, `lookup_flag{name:"g++-16", flag:"-f"}` offered
/// nothing while 828 of that page's 3,740 flag entries begin with `f`.
///
/// §43 leaves both floors where §11.6 measured them and gives the excluded
/// queries a prefix rule. This asserts the rule, the cap, the count that
/// makes the cap legible, and the field that says which rule answered.
#[tokio::test]
async fn a_one_character_flag_is_answered_by_prefix_and_says_so() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/prefixctl.1"), prefix_flags_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    let found = served
        .ok("lookup_flag", json!({ "name": "prefixctl", "flag": "-f" }))
        .await?;
    assert_eq!(found["page_found"], json!(true), "{found}");
    assert_eq!(
        found["exact"].as_array().map(Vec::len),
        Some(0),
        "the fixture documents no bare -f: {found}"
    );
    assert_eq!(found["near_by_prefix"], json!(true), "{found}");

    // Six flags begin with `f`, which is a menu, so all six are offered.
    assert_eq!(found["near_found"], json!(6), "{found}");
    let near = found["near"].as_array().expect("near is an array");
    assert_eq!(
        near.len(),
        6,
        "a complete prefix family was not offered: {found}"
    );

    // Shortest first: the shortest flag beginning with `f` is the likeliest
    // thing a caller typing `-f` meant.
    assert_eq!(
        near[0]["term"],
        json!("--fy"),
        "the prefix list is not shortest-first: {found}"
    );

    // Twelve begin with `g`, which is not a menu. §43.3: a sample of a
    // large prefix family is noise, and the count is the answer — which is
    // the assertion that an empty `near` here is not §38.9 again.
    let many = served
        .ok("lookup_flag", json!({ "name": "prefixctl", "flag": "-g" }))
        .await?;
    assert_eq!(many["near_by_prefix"], json!(true), "{many}");
    assert_eq!(many["near_found"], json!(12), "{many}");
    assert_eq!(
        many["near"].as_array().map(Vec::len),
        Some(0),
        "a prefix family too large to be a menu was sampled anyway: {many}"
    );

    // A short flag that nothing begins with still answers honestly, and the
    // count is what separates this from the two cases above.
    let nothing = served
        .ok("lookup_flag", json!({ "name": "prefixctl", "flag": "-q" }))
        .await?;
    assert_eq!(nothing["near_by_prefix"], json!(true), "{nothing}");
    assert_eq!(nothing["near_found"], json!(0), "{nothing}");
    assert_eq!(
        nothing["near"].as_array().map(Vec::len),
        Some(0),
        "{nothing}"
    );
    Ok(())
}

/// A mistyped long flag still gets resemblance, and says it was resemblance.
///
/// The control for the test above: §43 added a rule for the queries the
/// floors exclude and changed nothing for the queries they admit. §11.6's
/// own case — one character too many on a long flag — is the one that must
/// not have moved.
#[tokio::test]
async fn a_mistyped_long_flag_is_still_answered_by_resemblance() -> anyhow::Result<()> {
    let served = Served::new().await?;
    std::fs::write(served.root.join("man1/prefixctl.1"), prefix_flags_page())?;
    let root = served.root.to_string_lossy().into_owned();
    served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;

    let found = served
        .ok(
            "lookup_flag",
            json!({ "name": "prefixctl", "flag": "--fastst" }),
        )
        .await?;
    assert_eq!(found["near_by_prefix"], json!(false), "{found}");
    let near = found["near"].as_array().expect("near is an array");
    assert!(
        near.iter().any(|entry| entry["term"] == "--fastest"),
        "one character too many stopped finding the flag: {found}"
    );
    assert!(
        found["near_found"].as_u64().unwrap_or(0) >= near.len() as u64,
        "the count is smaller than the list it counts: {found}"
    );

    // And §11.6's original defect, on the fixture that has had it since:
    // --strip-component finds --strip-components by resemblance, not prefix.
    let tar = served
        .ok(
            "lookup_flag",
            json!({ "name": "tar", "flag": "--strip-component" }),
        )
        .await?;
    assert_eq!(tar["near_by_prefix"], json!(false), "{tar}");
    assert_eq!(tar["near_found"], json!(1), "{tar}");
    Ok(())
}

/// A page with three prefix families and no bare `-f` or `-g`.
///
/// Six flags begin with `f`, which is a menu a caller can read, and twelve
/// begin with `g`, which is not. §43.3 is the measurement that made the
/// difference matter. `--fy` is the unique shortest of the `f` family, so
/// the ordering §43 chose is testable. The twelve beginning with `h` include
/// a bare `--h`, which is the family too large to offer that still has one
/// entry worth offering — §43.4.
fn prefix_flags_page() -> String {
    let mut page = String::from(
        ".Dd January 1, 2024\n.Dt PREFIXCTL 1\n.Os\n.Sh NAME\n.Nm prefixctl\n\
         .Nd a page whose flags share a first letter\n.Sh SYNOPSIS\n.Nm\n\
         .Sh OPTIONS\n.Bl -tag -width indent\n",
    );
    for flag in [
        "fy", "fan", "fast", "fawn", "fastest", "faster", "gy", "gan", "gast", "gawn", "geed",
        "gelt", "gern", "gathom", "gatten", "gavour", "gaster", "gastest", "h", "han", "hast",
        "hawn", "heed", "helt", "hern", "hathom", "hatten", "havour", "haster", "hastest",
    ] {
        page.push_str(&format!(
            ".It Fl Fl {flag}\nWhat {flag} does, said at enough length to be an \
             entry rather than a word.\n"
        ));
    }
    page.push_str(".El\n");
    page
}

/// Every clamped parameter publishes its range, found by enumeration.
///
/// This test used to name three pairs — `get_man_section.max_chars`,
/// `lookup_flag.max_chars` and `search_man.limit` — which were the three
/// §26.5 had just fixed. §37 then added `reindex_man_pages.reports` with
/// `{"minimum": 0}` and no maximum against a real range of 1..=1,000, and
/// nothing failed, because the list was hand-written and nobody extended it.
/// §38.4 found it by reading `tools/list` and §26.14 had already named the
/// mechanism: "the defects cluster where the tests are, inversely". A test
/// that enumerates the three parameters it was written for cannot see the
/// fourth.
///
/// So the loop is over the schema now rather than over a literal. The
/// property is the one a validating client depends on: an integer parameter
/// this server clamps must say so in the machine-readable part, because a
/// caller that reads only the prose is the caller §26.5 was about. The named
/// expectations stay underneath, so the numbers are still pinned and a
/// changed ceiling still fails here.
/// Nothing a caller reads carries this file's provenance.
///
/// DESIGN.md §45. The doc comments on these structs are published verbatim
/// as JSON Schema `description`, so a paragraph explaining which section
/// measured a defect and which decision reversed it is payload a caller
/// pays for once a session and cannot decline. §38.11 counted 8,417
/// characters of it, 31.8% of the schema; §26.10 had already named one
/// 705-character instance and the next pass found the proportion unchanged.
///
/// Three markers, and each one is a sentence written for a reader of
/// `DESIGN.md` rather than for a caller:
///
/// * `§` or `DESIGN.md` — a citation only this repository can resolve.
/// * `` [`Type::field`] `` — a rustdoc link, which renders as itself in
///   JSON and which §38.11 found seven of, two of them circular.
///   `get_see_also.build` read, in full: "The commit this server was built
///   from. See [SectionOut::build]."
///
/// The repair was never "write less": §38.11's own words. Every sentence a
/// caller acts on stayed, and where a rustdoc link had stood in for content
/// the content was written out. What left is the history.
///
/// This test is the half that keeps it gone. The provenance has not been
/// deleted — it is in `//` comments beside the fields, which do not reach
/// the wire — so the cost of putting it back is one character, and §26.10
/// to §38.11 is the measured record of that happening over four passes.
#[tokio::test]
async fn no_published_description_carries_this_files_provenance() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // A citation, a `DESIGN.md` reference, or a rustdoc link.
    let provenance = |text: &str| -> Option<String> {
        if let Some(at) = text.find('§') {
            return Some(text[at..].chars().take(60).collect());
        }
        if let Some(at) = text.find("DESIGN.md") {
            return Some(text[at..].chars().take(60).collect());
        }
        // `[`Ident::ident`]`, the form rustdoc resolves and JSON does not.
        let bytes = text.as_bytes();
        for (at, _) in text.char_indices() {
            if !bytes[at..].starts_with(b"[`") {
                continue;
            }
            let rest = &text[at + 2..];
            let Some(end) = rest.find("`]") else { continue };
            let inner = &rest[..end];
            if inner.contains("::") && !inner.contains(' ') {
                return Some(text[at..].chars().take(60).collect());
            }
        }
        None
    };

    // Every `description` in a published schema, at any depth: properties,
    // `$defs`, array items and enum variants all carry one.
    fn descriptions(path: &str, node: &Value, into: &mut Vec<(String, String)>) {
        let Some(object) = node.as_object() else {
            return;
        };
        if let Some(Value::String(described)) = object.get("description") {
            into.push((path.to_string(), described.clone()));
        }
        for key in ["properties", "$defs"] {
            if let Some(Value::Object(children)) = object.get(key) {
                for (name, child) in children {
                    descriptions(&format!("{path}.{name}"), child, into);
                }
            }
        }
        if let Some(items) = object.get("items") {
            descriptions(&format!("{path}[]"), items, into);
        }
        for key in ["oneOf", "anyOf"] {
            if let Some(Value::Array(variants)) = object.get(key) {
                for (which, variant) in variants.iter().enumerate() {
                    descriptions(&format!("{path}|{which}"), variant, into);
                }
            }
        }
    }

    let mut published: Vec<(String, String)> = Vec::new();
    for tool in &served.client.list_all_tools().await? {
        if let Some(described) = &tool.description {
            published.push((
                format!("{} (tool description)", tool.name),
                described.to_string(),
            ));
        }
        descriptions(
            &format!("{}.inputSchema", tool.name),
            &Value::Object((*tool.input_schema).clone()),
            &mut published,
        );
        if let Some(schema) = &tool.output_schema {
            descriptions(
                &format!("{}.outputSchema", tool.name),
                &Value::Object((**schema).clone()),
                &mut published,
            );
        }
    }
    for template in &served.client.list_all_resource_templates().await? {
        if let Some(described) = &template.description {
            published.push((
                format!("{} (resource template)", template.name),
                described.clone(),
            ));
        }
    }
    published.push((
        "INSTRUCTIONS".to_string(),
        served
            .client
            .peer_info()
            .and_then(|info| info.instructions.clone())
            .unwrap_or_default(),
    ));

    // A loop over nothing would pass, which is the §39.3 failure.
    assert!(
        published.len() > 50,
        "only {} published strings were examined; the surface has more",
        published.len()
    );
    let mut offenders = Vec::new();
    for (what, text) in &published {
        if let Some(quoted) = provenance(text) {
            offenders.push(format!("{what}: …{quoted}…"));
        }
    }
    assert!(
        offenders.is_empty(),
        "provenance a caller cannot resolve is published in {} place(s) (§38.11, §45);          move it to a `//` comment beside the field:\n{}",
        offenders.len(),
        offenders.join("\n")
    );
    Ok(())
}

/// `40_000` as `40,000`, independently of the server's own renderer.
///
/// DESIGN.md §40.6. The test states the typography rather than importing it,
/// for §40.3's reason: a test that reads its expected value from the code
/// under test asserts only that the code is self-consistent.
fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The prose doors and the schema state the same three numbers.
///
/// DESIGN.md §40.6. `get_man_section` and `lookup_flag` publish the section
/// budget as `default`, `minimum` and `maximum`; the resource templates and
/// `INSTRUCTIONS` state it in words, because a resource template publishes
/// no schema and prose is the only machine-readable part that door has. Two
/// statements of one budget is §39.2's shape again — one number, two doors —
/// and this is the assertion that they agree.
///
/// It is what §40.5 found missing: the prose used to restate the numbers
/// with nothing comparing it to the schema, and a perturbation of the
/// ceiling left the sentences naming the old one while the suite stayed
/// green.
#[tokio::test]
async fn the_prose_doors_state_the_bounds_the_schema_publishes() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let tools = served.client.list_all_tools().await?;

    // Every integer parameter says what it does when it is omitted, not
    // only what it refuses. `default` is a JSON Schema keyword and the
    // sentences that used to carry the number no longer do (§40.6).
    let mut defaulted = 0;
    for tool in &tools {
        let Some(properties) = tool.input_schema.get("properties") else {
            continue;
        };
        let Some(properties) = properties.as_object() else {
            continue;
        };
        for (argument, declared) in properties {
            let integral = match declared.get("type") {
                Some(Value::String(one)) => one == "integer",
                Some(Value::Array(many)) => many.iter().any(|name| name == "integer"),
                _ => false,
            };
            if !integral {
                continue;
            }
            defaulted += 1;
            assert!(
                declared.get("default").and_then(Value::as_u64).is_some(),
                "{}.{argument} publishes no default, so the value it uses when omitted is                  nowhere a program can read it: {declared}",
                tool.name
            );
        }
    }
    assert!(
        defaulted >= 4,
        "only {defaulted} integer parameters were examined; the surface has four"
    );

    // The section budget, read off the tool that takes it.
    let budget = tools
        .iter()
        .find(|listed| listed.name == "get_man_section")
        .expect("get_man_section is listed")
        .input_schema
        .get("properties")
        .and_then(|properties| properties.get("max_chars"))
        .expect("get_man_section publishes max_chars")
        .clone();
    let number = |key: &str| {
        budget
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("get_man_section.max_chars publishes no {key}: {budget}"))
    };
    let (floor, ceiling, default) = (
        thousands(number("minimum")),
        thousands(number("maximum")),
        thousands(number("default")),
    );
    let range = format!("{floor}..={ceiling}");
    let by_default = format!("{default} by default");

    // Both resource templates, which have no schema to say it in.
    let templates = served.client.list_all_resource_templates().await?;
    assert!(!templates.is_empty(), "no resource templates are published");
    for template in &templates {
        let described = template.description.clone().unwrap_or_default();
        assert!(
            described.contains(&range),
            "the {} template does not state the budget's range as {range}: {described}",
            template.name
        );
        assert!(
            described.contains(&by_default),
            "the {} template does not state the budget's default as {by_default}: {described}",
            template.name
        );
    }

    // And `INSTRUCTIONS`, which says it for the read path in prose.
    let instructions = served
        .client
        .peer_info()
        .and_then(|info| info.instructions.clone())
        .unwrap_or_default();
    assert!(
        instructions.contains(&range),
        "INSTRUCTIONS does not state the budget's range as {range}"
    );
    assert!(
        instructions.contains(&format!("{default} characters of body by default")),
        "INSTRUCTIONS does not state the budget's default as {default}"
    );
    Ok(())
}

/// Every bound the schema publishes is clamped to, not refused.
///
/// DESIGN.md §40. `the_published_schema_states_the_range_a_bound_is_clamped_to`
/// asserts the first half of the property — that the range a clamp applies
/// is in the machine-readable part of the schema. This is the other half:
/// that the numbers it publishes are the numbers a caller actually gets
/// when it asks for something outside them. §30.5 settled that the server
/// clamps rather than refuses, so a published `maximum` is a promise about
/// what comes back and not only about what is accepted.
///
/// Four other tests already assert this behaviour on one parameter each
/// (§40.4 tables them), and every one of them states its expected value as
/// a literal. None of them reads the schema, and the schema pin below does
/// not call a tool, so nothing compared the published bound against the
/// applied one. This does: the bounds are read out of `tools/list` and the
/// expected result is the bound that was read, so no number appears here at
/// all. That is §39.3's move — enumerate the surface, not the instances —
/// applied to a pair of claims rather than to one of them, and it is what
/// lets the constants behind the two sites be named once (§40.1).
///
/// It cannot notice a bound that *moves*: after the fold the two sites agree
/// by construction. The tests that notice that are the ones with numbers in
/// them, including the pin below — §40.3 measured this and argues they must
/// stay.
#[tokio::test]
async fn a_value_outside_a_published_range_is_clamped_to_it_rather_than_refused()
-> anyhow::Result<()> {
    let served = Served::new().await?;
    let root = served.root.to_string_lossy().into_owned();
    let tools = served.client.list_all_tools().await?;

    // The echoed field, per parameter, and arguments that reach a real
    // answer on the fixture so the clamp is observed through a response
    // rather than through a refusal.
    let cases: [(&'static str, &str, &str, Value); 4] = [
        (
            "search_man",
            "limit",
            "limit",
            json!({ "query": "archive" }),
        ),
        (
            "get_man_section",
            "max_chars",
            "max_chars",
            json!({ "name": "tar" }),
        ),
        (
            "lookup_flag",
            "max_chars",
            "max_chars",
            json!({ "name": "tar", "flag": "-z" }),
        ),
        (
            "reindex_man_pages",
            "reports",
            "reports",
            json!({ "paths": [root] }),
        ),
    ];

    for (tool, argument, echoed, base) in cases {
        let declared = tools
            .iter()
            .find(|listed| listed.name == tool)
            .unwrap_or_else(|| panic!("{tool} is listed"))
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get(argument))
            .unwrap_or_else(|| panic!("{tool} publishes no {argument}"))
            .clone();
        let floor = declared
            .get("minimum")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{tool}.{argument} publishes no floor: {declared}"));
        let ceiling = declared
            .get("maximum")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{tool}.{argument} publishes no ceiling: {declared}"));

        // Below the floor. Zero is below every floor on this surface and is
        // what a caller that meant "no opinion" sends instead of omitting
        // the parameter.
        let mut arguments = base.clone();
        arguments[argument] = json!(0);
        let under = served.ok(tool, arguments).await?;
        assert_eq!(
            under[echoed].as_u64(),
            Some(floor),
            "{tool}.{argument}=0 did not come back as the published floor {floor}: {under}"
        );

        // Far above the ceiling, rather than one past it: a caller that has
        // mistaken a budget for a limit is the case §30.5 decided, and the
        // response has to say which number it used.
        let mut arguments = base.clone();
        arguments[argument] = json!(ceiling * 50 + 1);
        let over = served.ok(tool, arguments).await?;
        assert_eq!(
            over[echoed].as_u64(),
            Some(ceiling),
            "{tool}.{argument} past its ceiling did not come back as {ceiling}: {over}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_published_schema_states_the_range_a_bound_is_clamped_to() -> anyhow::Result<()> {
    let served = Served::new().await?;
    let tools = served.client.list_all_tools().await?;

    let integral = |declared: &Value| {
        let kind = declared.get("type");
        let names = match kind {
            Some(Value::String(one)) => vec![one.clone()],
            Some(Value::Array(many)) => many
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        names.iter().any(|name| name == "integer")
    };

    let mut checked = 0;
    for tool in &tools {
        let Some(properties) = tool.input_schema.get("properties") else {
            continue;
        };
        let Some(properties) = properties.as_object() else {
            continue;
        };
        for (argument, declared) in properties {
            if !integral(declared) {
                continue;
            }
            checked += 1;
            assert!(
                declared.get("minimum").and_then(Value::as_f64).is_some(),
                "{}.{argument} is an integer this server clamps and publishes no floor: {declared}",
                tool.name
            );
            assert!(
                declared.get("maximum").and_then(Value::as_f64).is_some(),
                "{}.{argument} is an integer this server clamps and publishes no ceiling: \
                 {declared}",
                tool.name
            );
        }
    }
    // A loop that found nothing would pass, which is the failure this test
    // is replacing.
    assert!(
        checked >= 4,
        "only {checked} integer parameters were examined; the surface has four"
    );

    // The numbers themselves, still named, so a ceiling that moves fails
    // here and not only in a caller.
    for (tool, argument, minimum, maximum) in [
        ("get_man_section", "max_chars", 200.0, 40_000.0),
        ("lookup_flag", "max_chars", 200.0, 40_000.0),
        ("search_man", "limit", 1.0, 20.0),
        ("reindex_man_pages", "reports", 1.0, 1_000.0),
    ] {
        let found = tools
            .iter()
            .find(|listed| listed.name == tool)
            .unwrap_or_else(|| panic!("{tool} is listed"));
        let declared = found
            .input_schema
            .get("properties")
            .and_then(|properties| properties.get(argument))
            .unwrap_or_else(|| panic!("{tool} publishes no {argument}: {:?}", found.input_schema));
        assert_eq!(
            declared.get("minimum").and_then(Value::as_f64),
            Some(minimum),
            "{tool}.{argument} declares the wrong floor: {declared}"
        );
        assert_eq!(
            declared.get("maximum").and_then(Value::as_f64),
            Some(maximum),
            "{tool}.{argument} declares the wrong ceiling: {declared}"
        );
    }
    Ok(())
}

/// §19 closed the parameter *name*; §26.6 found the parameter *value* still
/// going nowhere quietly. Three causes of an empty answer that a caller
/// could not tell apart, two of which are now separated.
#[tokio::test]
async fn a_filter_value_that_matches_nothing_is_not_an_empty_answer() -> anyhow::Result<()> {
    let served = Served::new().await?;

    // A mistyped section used to arrive as `page_found: false`, which this
    // response documents as meaning the page is not installed here — so a
    // caller was told `tar` is absent because it misspelled a section.
    let mistyped = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "section": "banana" }),
        )
        .await?;
    assert_eq!(mistyped["page_found"], json!(false), "{mistyped}");
    assert_eq!(
        mistyped["sections_not_in_index"],
        json!(["banana"]),
        "a section this index has no page in went unreported: {mistyped}"
    );

    // And through search, where it was an empty hit list indistinguishable
    // from a query that matched nothing.
    let through_search = served
        .ok(
            "search_man",
            json!({ "query": "compress a file", "sections": ["banana"] }),
        )
        .await?;
    assert_eq!(
        through_search["hits"].as_array().map(Vec::len),
        Some(0),
        "{through_search}"
    );
    assert_eq!(
        through_search["sections_not_in_index"],
        json!(["banana"]),
        "{through_search}"
    );

    // A query that matched nothing against a filter this index does hold is
    // the other case, and it has to look different: an empty list beside no
    // hits is what tells a caller to change its words rather than its
    // filter.
    let no_words = served
        .ok(
            "search_man",
            json!({ "query": "zzzzqqqxnothingatall", "sections": ["1"] }),
        )
        .await?;
    assert_eq!(
        no_words["hits"].as_array().map(Vec::len),
        Some(0),
        "{no_words}"
    );
    assert_eq!(
        no_words["sections_not_in_index"],
        json!([]),
        "a section this index holds was reported as absent: {no_words}"
    );

    // And a search that found something reports nothing here, so the field
    // is not a standing claim about the filter.
    let found = served
        .ok(
            "search_man",
            json!({ "query": "compress a file", "sections": ["1"] }),
        )
        .await?;
    assert!(found["hits"].as_array().map(Vec::len) > Some(0), "{found}");
    assert_eq!(found["sections_not_in_index"], json!([]), "{found}");

    // A heading the page does not have comes back named. §26.6's case: one
    // real heading and one that goes nowhere, answered with the section and
    // no mention of the second.
    let mixed = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "headings": ["EXIT STATUS", "NOSUCHHEADING"] }),
        )
        .await?;
    assert_eq!(
        mixed["headings_not_found"],
        json!(["NOSUCHHEADING"]),
        "{mixed}"
    );
    assert_eq!(
        mixed["sections"].as_array().map(Vec::len),
        Some(1),
        "the real heading did not come back: {mixed}"
    );

    // Tolerant spelling is not a miss: `exit codes` is how a caller may ask
    // for `EXIT STATUS`, and listing it as not found would make this field
    // a lie in the commonest case it exists to describe.
    let tolerant = served
        .ok(
            "get_man_section",
            json!({ "name": "tar", "headings": ["exit codes"] }),
        )
        .await?;
    assert_eq!(
        tolerant["headings_not_found"],
        json!([]),
        "a tolerated spelling was reported as missing: {tolerant}"
    );
    assert_eq!(
        tolerant["sections"][0]["heading"],
        json!("EXIT STATUS"),
        "{tolerant}"
    );

    // A heading the budget cut short is not a heading that went nowhere.
    // `headings_not_found` is computed against the page's whole heading
    // list and not against the sections returned, so a budget can clip
    // every body in the response without any of them being reported
    // missing — conflating the two would replace one ambiguity with
    // another. (`manpage-index` can also drop a heading entirely, when the
    // budget lands on exactly zero before it; that case is reachable in
    // the code and I did not manage to construct it, which §30 records.)
    let starved = served
        .ok(
            "get_man_section",
            json!({
                "name": "tar",
                "headings": ["OPTIONS", "DESCRIPTION", "EXIT STATUS", "SEE ALSO"],
                "max_chars": 200,
            }),
        )
        .await?;
    assert!(
        starved["sections"]
            .as_array()
            .expect("sections is an array")
            .iter()
            .all(|section| section["truncated"] == json!(true)),
        "the budget did not actually cut anything: {starved}"
    );
    assert_eq!(
        starved["headings_not_found"],
        json!([]),
        "a heading the budget cut short was reported as missing: {starved}"
    );
    assert_eq!(starved["truncated"], json!(true), "{starved}");
    Ok(())
}

/// Forgetting a registered tree makes its pages unreachable at once, and
/// the next reindex is when they leave the index.
///
/// The sentence the tool returns had those two halves the wrong way round
/// and §28 measured it; §26.14 had already noted that `forget_environment`
/// carried two assertions and that §26.1 sat directly behind them. This is
/// the behaviour the corrected sentence claims, asserted rather than
/// spelled: a doc fix nothing checks is the shape of defect §24 is about.
#[tokio::test]
async fn forgetting_a_registered_tree_unreaches_its_pages_before_it_unindexes_them()
-> anyhow::Result<()> {
    let served = Served::new().await?;
    let temp = served
        .root
        .parent()
        .expect("the fixture root has a parent")
        .to_path_buf();
    let guest = temp.join("guest");
    std::fs::create_dir_all(guest.join("man1"))?;
    std::fs::write(guest.join("man1/tar.1"), CONTAINER_TAR)?;
    let guest = guest.to_string_lossy().into_owned();

    served
        .ok(
            "register_environment",
            json!({ "name": "guest", "roots": [guest.clone()] }),
        )
        .await?;
    served
        .ok(
            "reindex_man_pages",
            json!({ "paths": [guest], "environment": "guest" }),
        )
        .await?;

    // Reachable only by naming the environment, which is the fact neither
    // half of the old sentence accounted for: a registered tree `extends`
    // nothing, so the name is the whole of its reachability.
    let before = served
        .ok(
            "search_man",
            json!({ "query": "CONTAINERONLYMARKER", "environment": "guest" }),
        )
        .await?;
    assert!(
        before["hits"].as_array().map(Vec::len) > Some(0),
        "the guest tree's own page was not reachable before the forget: {before}"
    );
    let indexed: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    let pages_before = indexed["pages"].as_u64().expect("a page count");

    let forgotten = served
        .ok("forget_environment", json!({ "name": "guest" }))
        .await?;
    assert_eq!(forgotten["forgotten"], json!(true), "{forgotten}");
    let note = forgotten["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("unreachable"),
        "the note does not say what happened: {note:?}"
    );

    // Unreachable now, not at the next reindex. The same request that
    // returned hits a moment ago is refused.
    let refused = served
        .refused(
            "search_man",
            json!({ "query": "CONTAINERONLYMARKER", "environment": "guest" }),
        )
        .await;
    assert!(
        refused.contains("no environment named"),
        "the forgotten name still resolves: {refused}"
    );

    // And still indexed, which is the half the old sentence had right. No
    // reindex has run, so the page count has not moved.
    let still: Value = serde_json::from_str(&served.read("man://index/stats").await?)?;
    assert_eq!(
        still["pages"].as_u64(),
        Some(pages_before),
        "the forget changed the page count: {still}"
    );
    Ok(())
}

/// A page whose headings collide with the URIs the server builds for them.
///
/// Every heading here is a shape taken from the live index rather than
/// invented (DESIGN.md §29): `EXPORT_OK` and `%EXPORT_TAGS` are real `3pm`
/// headings, `FURTHER QUESTIONS?` is `DBIx::Class::Manual::FAQ(3pm)`'s,
/// `UTS#18 EXTENDED CHARACTER CLASSES` is `pcre2pattern(3)`'s, and 309 live
/// chunks have a `/` in the heading. One page carries all of them because
/// §26.9's defect is that the two ends of the round trip disagreed about
/// exactly these characters and about no others.
///
/// Each section's body opens with a marker that appears nowhere else, so a
/// search for it is unambiguous and the body a URI returns can be checked
/// against the heading it was supposed to name.
const AWKWARD: &str = r#".TH AWKWARD 1 "2024-01-01" "awkward 1.0"
.SH NAME
awkward \- a page whose own headings collide with its own URIs
.SH DESCRIPTION
MARKERDESCRIPTION is the body of the plain section.
.SH EXPORT_OK
MARKEREXPORTOK names the symbols exported by default.
.SH "FURTHER QUESTIONS?"
MARKERQUESTIONS answers what is left over.
.SH "UTS#18 EXTENDED CHARACTER CLASSES"
MARKERUTS describes the extended character classes.
.SH %EXPORT_TAGS
MARKERTAGS lists the tag sets this page defines.
.SH EXAMPLES/USAGE
MARKERUSAGE shows how the thing is used.
.SH "100% COMPLETE"
MARKERPERCENT is a heading carrying a percent sign.
"#;

/// A page whose *name* carries a space, which eleven of this host's do
/// (`Keychain Circle Notification(8)`, nine `MPSCNNConvolutionDataSource
/// -p(3)`). The heading was never the only variable segment.
const SPACED_NAME: &str = r#".TH "Script Menu" 1 "2024-01-01" "scripts 1.0"
.SH NAME
Script Menu \- a page whose name carries a space
.SH DESCRIPTION
MARKERSPACEDNAME lives on a page whose name is not one word.
"#;

/// The awkward page's sections: the heading as the manual spells it, and the
/// marker that is in that section's body and in no other.
///
/// Written out rather than read back from the server, which is the point.
/// §26.9 happened because `manpage-index` built URIs and `manpage-mcp-server` parsed
/// them and the only thing that checked them against each other was that
/// they had been written by the same hand. A test that encoded the heading
/// with the server's own codec would agree with the server however wrong
/// both were.
const AWKWARD_SECTIONS: &[(&str, &str)] = &[
    ("NAME", "awkward"),
    ("DESCRIPTION", "MARKERDESCRIPTION"),
    ("EXPORT_OK", "MARKEREXPORTOK"),
    ("FURTHER QUESTIONS?", "MARKERQUESTIONS"),
    ("UTS#18 EXTENDED CHARACTER CLASSES", "MARKERUTS"),
    ("%EXPORT_TAGS", "MARKERTAGS"),
    ("EXAMPLES/USAGE", "MARKERUSAGE"),
    ("100% COMPLETE", "MARKERPERCENT"),
];

/// Every `man://...` URI inside a backtick span of a rendered resource.
///
/// The page resource prints them as "- `man://1/tar/OPTIONS`", so the
/// backticks are the delimiter and nothing has to guess where a URI ends —
/// which matters here, because a URI that ends in the middle of itself is
/// the class of bug being hunted.
fn uris_printed_in(markdown: &str) -> Vec<String> {
    markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with("man://"))
        .map(str::to_string)
        .collect()
}

/// Add the two awkward pages to the served tree and index them.
async fn with_awkward_pages(served: &Served) -> anyhow::Result<()> {
    std::fs::write(served.root.join("man1/awkward.1"), AWKWARD)?;
    std::fs::write(served.root.join("man1/Script Menu.1"), SPACED_NAME)?;
    let root = served.root.to_string_lossy().into_owned();
    let done = served
        .ok("reindex_man_pages", json!({ "paths": [root] }))
        .await?;
    assert_eq!(
        done["indexed"], 2,
        "the awkward pages were not indexed: {done}"
    );
    Ok(())
}

/// A URI is a URI: it carries no character the grammar spends on something
/// else, and it has the shape the published template says it has.
///
/// Separate from reading it back, because the two fail differently and the
/// server is the wrong judge of the second. A space in an emitted URI reads
/// back perfectly here — the parser splits on `/` and never touches the
/// rest — and is still not a URI, so a client that validates one, or hands
/// it to a URI library, loses it. A heading with a `/` in it is worse: the
/// URI stays legal and acquires a fourth path segment, so it stops matching
/// `man://{section}/{name}/{heading}` and anything that reads it *by
/// segment* gets the wrong page name and the wrong heading. Both were
/// invisible to a round trip through this server and visible to three lines
/// of arithmetic (DESIGN.md §29.4).
fn is_well_formed(uri: &str) -> Result<(), String> {
    if let Some(bad) = uri.chars().find(|ch| matches!(ch, ' ' | '?' | '#')) {
        return Err(format!("{uri} carries a raw {bad:?}"));
    }
    // `man://` spends two, the page template one more, the heading template
    // one after that. A fifth means a segment the grammar has no name for.
    let slashes = uri.matches('/').count();
    if slashes > 4 {
        return Err(format!(
            "{uri} has {slashes} slashes, so more segments than `man://{{section}}/{{name}}/{{heading}}` has"
        ));
    }
    Ok(())
}

/// §26.14's instrument, in the shape it asked for: the round trip the
/// server advertises, tested as a round trip.
///
/// Two halves, both loops rather than instances. Every `chunk_uri` a search
/// hands back is read, and every URI a page resource prints is read. §26.9
/// sat in the gap between them: the server generated a URI, the server
/// consumed a URI, and no test had ever fed the output of the first to the
/// second on a heading that was not `EXIT STATUS`.
#[tokio::test]
async fn every_uri_the_server_emits_reads_back_as_what_it_names() -> anyhow::Result<()> {
    let served = Served::new().await?;
    with_awkward_pages(&served).await?;

    // Half one: a search hit's own URI. One query per section, each on a
    // marker that occurs in that section and nowhere else, so the hit this
    // checks is the hit it means to check.
    for (heading, marker) in AWKWARD_SECTIONS {
        let found = served.ok("search_man", json!({ "query": marker })).await?;
        let hits = found["hits"].as_array().expect("hits is an array");
        let hit = hits
            .iter()
            .find(|hit| hit["heading"] == json!(heading))
            .unwrap_or_else(|| panic!("a search for {marker} did not return {heading:?}: {found}"));
        let uri = hit["chunk_uri"]
            .as_str()
            .unwrap_or_else(|| panic!("the hit for {heading:?} carries no URI: {hit}"));
        is_well_formed(uri).unwrap_or_else(|complaint| panic!("{heading:?}: {complaint}"));

        let read = served.read(uri).await.unwrap_or_else(|error| {
            panic!("the server would not read the URI it built for {heading:?}: {uri}: {error}")
        });
        assert!(
            read.contains(&format!("## {heading}")),
            "{uri} came back as some other section than {heading:?}: {read}"
        );
        assert!(
            read.contains(marker),
            "{uri} came back without {marker}, so it is not that section: {read}"
        );
    }

    // Half two: every URI a page resource prints in its `## Headings` list,
    // which is the other path §26.14 names — the one a caller walks when it
    // has a page and wants to know what to ask for.
    let page = served.read("man://1/awkward").await?;
    let printed = uris_printed_in(&page);
    let headings: Vec<&str> = printed
        .iter()
        .filter(|uri| uri.matches('/').count() == 4)
        .map(String::as_str)
        .collect();
    assert_eq!(
        headings.len(),
        AWKWARD_SECTIONS.len(),
        "the page printed {} heading URIs for {} headings: {page}",
        headings.len(),
        AWKWARD_SECTIONS.len()
    );

    let mut returned = Vec::new();
    for uri in &printed {
        is_well_formed(uri).unwrap_or_else(|complaint| panic!("the page printed it: {complaint}"));
        let read = served.read(uri).await.unwrap_or_else(|error| {
            panic!("the page printed a URI the server will not read: {uri}: {error}")
        });
        for line in read.lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                returned.push(heading.to_string());
            }
        }
    }
    for (heading, _) in AWKWARD_SECTIONS {
        assert!(
            returned.iter().any(|seen| seen == heading),
            "nothing the page's own URIs returned was {heading:?}: {returned:?}"
        );
    }

    // And the page whose *name* is the awkward segment, reached by the URI
    // its own sections carry rather than one spelled here.
    let spaced = served
        .ok("search_man", json!({ "query": "MARKERSPACEDNAME" }))
        .await?;
    let hit = spaced["hits"]
        .as_array()
        .and_then(|hits| hits.iter().find(|hit| hit["page_name"] == "Script Menu"))
        .unwrap_or_else(|| panic!("the spaced-name page did not come back: {spaced}"));
    let uri = hit["chunk_uri"].as_str().expect("a hit carries a URI");
    is_well_formed(uri).unwrap_or_else(|complaint| panic!("a spaced page name: {complaint}"));
    let read = served.read(uri).await?;
    assert!(
        read.contains("MARKERSPACEDNAME"),
        "{uri} did not return the spaced-name page's section: {read}"
    );
    Ok(())
}

/// A URI written down under the old encoding fails, and the failure says
/// what to write instead.
///
/// This is the cost of the fix and the reason the error message changed.
/// `man://1/awkward/EXPORT_OK` is a URI the server used to emit; it now
/// decodes to the heading `EXPORT OK`, which no page has. Resolving that by
/// falling back to the raw segment when the decoded one misses was rejected:
/// it would make a written-down URI mean one thing or another depending on
/// what the index happens to hold when it is read, which is the single
/// property §7 refused to give up and §27.3 refused a better fix to keep.
///
/// So the URI fails, and what it owes the caller is the spelling that works.
#[tokio::test]
async fn a_uri_from_the_old_encoding_fails_with_the_new_spelling() -> anyhow::Result<()> {
    let served = Served::new().await?;
    with_awkward_pages(&served).await?;

    let complaint = served
        .read("man://1/awkward/EXPORT_OK")
        .await
        .expect_err("the old spelling resolved to something")
        .to_string();
    assert!(
        complaint.contains("EXPORT%5FOK"),
        "the error does not say how to spell the heading: {complaint}"
    );
    assert!(
        complaint.contains("awkward(1)"),
        "the error does not name the page it did find: {complaint}"
    );

    // And the two not-founds are told apart, which §26.9 asked for: a page
    // this host does not carry is a different thing from a section a page
    // this host does carry does not have, and an error that says "no such
    // resource" to both sends the caller looking for the wrong one.
    let absent = served
        .read("man://1/no-such-page-at-all/DESCRIPTION")
        .await
        .expect_err("a page that does not exist resolved")
        .to_string();
    assert!(
        absent.contains("no page named"),
        "a missing page and a missing section report the same thing: {absent}"
    );

    // The heading the tools take and the heading the URI takes are now the
    // same string spelled two ways, and both reach the section. §26.9's
    // sharpest complaint was that they disagreed and neither said so.
    let section = served
        .ok(
            "get_man_section",
            json!({ "name": "awkward", "headings": ["EXPORT_OK"] }),
        )
        .await?;
    assert_eq!(
        section["sections"][0]["heading"], "EXPORT_OK",
        "the tool no longer returns the heading it used to: {section}"
    );
    let read = served.read("man://1/awkward/EXPORT%5FOK").await?;
    assert!(
        read.contains("## EXPORT_OK"),
        "the URI for the same heading returned something else: {read}"
    );
    Ok(())
}

/// A published tool is paid for in the context window of every session that
/// connects, whether or not it is ever called, and an agent asking what a
/// flag does calls none of the three that write.
///
/// The assertions are what the flag promises, each one separately: the
/// listing is the five that read, a withheld tool is *absent* rather than
/// merely hidden, the one read among the three administrative tools is kept,
/// and the instructions do not describe what the caller cannot reach. The
/// last of those is the one that has caught a regression twice (§46.3).
#[tokio::test]
async fn a_read_only_server_withholds_the_tools_that_write() -> anyhow::Result<()> {
    let served = Served::read_only().await?;
    let tools = served.client.list_all_tools().await?;

    let mut names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "get_man_section",
            "get_see_also",
            "list_environments",
            "lookup_flag",
            "search_man",
        ],
        "the read-only listing is not the five tools that read"
    );

    // `list_environments` stays. The flag's promise is that nothing is
    // written, and listing the environments writes nothing — withholding a
    // read would make the name a lie, and the instructions point at it.
    assert!(
        names.contains(&"list_environments"),
        "a read was withheld by a flag that only promises not to write"
    );

    // Named, not merely absent from the listing. No arguments that would
    // start work are sent: the point is that the route is gone before any
    // of this tool's own code runs.
    for withheld in manpage_mcp_server::MUTATING_TOOLS {
        let refused = served
            .client
            .call_tool(CallToolRequestParams::new(withheld))
            .await;
        assert!(
            refused.is_err(),
            "{withheld} answered a read-only server: {refused:?}"
        );
    }

    // And the instructions do not describe what the caller cannot reach.
    let info = served.client.peer_info().expect("the server sent its info");
    let instructions = info.instructions.as_deref().unwrap_or_default();
    for withheld in manpage_mcp_server::MUTATING_TOOLS {
        assert!(
            !instructions.contains(withheld),
            "the read-only instructions still name {withheld}: {instructions:?}"
        );
    }
    assert!(
        instructions.contains("search_man"),
        "the read-only instructions lost the tool to start with: {instructions:?}"
    );

    // The default server still publishes all eight and still describes them,
    // so neither half of the pair can be left behind by a later edit.
    let default = Served::new().await?;
    let all = default.client.list_all_tools().await?;
    assert_eq!(all.len(), 8, "the default listing is not eight tools");
    let default_info = default
        .client
        .peer_info()
        .expect("the server sent its info");
    let default_instructions = default_info.instructions.as_deref().unwrap_or_default();
    for named in manpage_mcp_server::MUTATING_TOOLS {
        assert!(
            default_instructions.contains(named),
            "the default instructions do not mention {named}"
        );
    }
    Ok(())
}
