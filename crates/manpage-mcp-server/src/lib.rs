//! An MCP server over the local manual (DESIGN.md §1, §6, §7).
//!
//! Tools in [`tools`], resources and completions here, the index and its
//! threading rule in [`index`].

pub mod index;
pub mod resources;
pub mod tools;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{
    CompleteRequestParams, CompleteResult, CompletionInfo, Implementation,
    ListResourceTemplatesResult, ListResourcesResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool_handler};

pub use index::Index;

/// How many completions to offer for a page name or a heading.
///
/// A completion request is a keystroke's worth of help, not a search. One
/// more than this is asked of the index, so a full list is evidence of more
/// rather than a coincidence, and that is what `hasMore` reports.
///
/// The protocol's `total` is the count of *every* option, not of the ones in
/// this response, so this server can only state it when the list is
/// exhaustive — see [`ManServer::complete`].
const COMPLETION_LIMIT: usize = 50;

/// `40_000` as `40,000`, for the prose that states a bound it reads from a
/// constant.
///
/// DESIGN.md §40.6. The alternative was letting the derived sentences say
/// `40000`, which is what the schema publishes and not what this project's
/// prose has ever said; the published text is worth keeping byte-identical
/// to the hand-written text it replaces, because that is the only way to
/// tell a fold from a rewrite.
pub(crate) fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// The tools that write, withheld by [`ManServer::read_only`].
///
/// Named here rather than at the call site so that the listing, the
/// instructions and the test that checks both read one list.
pub const MUTATING_TOOLS: [&str; 3] = [
    "register_environment",
    "forget_environment",
    "reindex_man_pages",
];

#[derive(Clone)]
pub struct ManServer {
    index: Index,
    tool_router: ToolRouter<Self>,
    read_only: bool,
}

impl ManServer {
    pub fn new(index: Index) -> Self {
        Self {
            index,
            tool_router: Self::tool_router(),
            read_only: false,
        }
    }

    /// A server that publishes only the tools that read.
    ///
    /// [`MUTATING_TOOLS`] are removed from the router outright rather than
    /// disabled in it. `rmcp` offers both: `disable_route` keeps the route in
    /// the map, hidden from `list_all` and refused by `call`, while
    /// `remove_route` takes it out. Removal is the honest one, because a
    /// caller that names a withheld tool is then told there is no such tool,
    /// which is true of this server, rather than being accepted by a router
    /// that refuses it afterwards.
    pub fn read_only(index: Index) -> Self {
        let mut tool_router = Self::tool_router();
        for name in MUTATING_TOOLS {
            tool_router.remove_route(name);
        }
        Self {
            index,
            tool_router,
            read_only: true,
        }
    }

    pub fn index(&self) -> &Index {
        &self.index
    }
}

/// The commit this server was built from — see `build.rs` and DESIGN.md §20.
pub const BUILD: &str = env!("MANPAGE_RAG_BUILD");

/// The version a client is told over the protocol: `<crate version>+<commit>`.
///
/// One definition, because §61 found three. `serverInfo.version` was its own
/// `concat!` of these two environment variables, `BUILD` was a second
/// spelling of half of it, and the release gate grepped for a third — and the
/// one a client actually reads was the one nothing asserted. The gate was
/// checking a string that no code path produces.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("MANPAGE_RAG_BUILD"));

/// The same id, pinned into the binary as one contiguous run of bytes.
///
/// `verify-archive.sh` greps a release binary for this. Until §61 it grepped
/// for the `concat!` in `get_info` below, on the stated grounds that `concat!`
/// makes the id "one contiguous literal". That is not a property of `concat!`;
/// it is a thing the optimiser happened to do. On `v0.1.1` it did it for
/// `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu` and not for
/// `x86_64-apple-darwin`, where the eighteen bytes were materialised from
/// three immediate operands — `0.1.1+35`, `97d0b1ba`, `6a` — and were never
/// adjacent anywhere in the file. The id was correct and the gate rejected
/// the release.
///
/// A `&'static str` held by a `#[used]` static cannot be built that way:
/// something owns its address, so the bytes must exist, contiguously, at one
/// fixed place. Nothing reads this at runtime; the binary carrying it *is* the
/// point, which is why it needs `#[used]` to survive.
///
/// The `manpage-rag-build-id=` prefix is not decoration either. The old needle
/// was a bare `0.1.1+…`, and a scan of the same binary also turns up
/// `0.1.13/src/lib.rs` and `0.1.12/src/decompose.rs` from vendored crates, so
/// the needle was one dependency bump away from matching the wrong thing.
#[used]
static BUILD_STAMP: &str = concat!(
    "manpage-rag-build-id=",
    env!("CARGO_PKG_VERSION"),
    "+",
    env!("MANPAGE_RAG_BUILD"),
);

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ManServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_completions()
                .build(),
        )
        .with_server_info(Implementation::new(
            env!("CARGO_PKG_NAME"),
            // Semver build metadata, so the commit travels with the
            // version rather than beside it. §20: a caller that cannot
            // name the build it is holding cannot be contradicted, and
            // `serverInfo` reaches the client rather than the model, so
            // this is the protocol-correct copy and not the useful one.
            VERSION,
        ))
        .with_instructions(instructions(self.read_only))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(resources::fixed_list())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(resources::templates())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        resources::read(&self.index, &request.uri).await
    }

    /// Complete a page name, a section, a heading or an environment.
    ///
    /// Only for the arguments where the index knows the answer and a model
    /// would otherwise guess: page names and headings are the two it gets
    /// wrong, because both look guessable and neither is.
    ///
    /// Dispatch is on the argument's name and not on the reference it
    /// belongs to. The reference can only be one of the two URI templates
    /// (this server publishes no prompts), and the names those templates
    /// bind — `section`, `name`, `heading` — are the same names the tools
    /// take, so the reference adds nothing to decide with. An argument this
    /// server has nothing to say about gets an empty list either way.
    async fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        let argument = request.argument.name.as_str();
        let typed = request.argument.value.clone();
        // A heading's candidates depend on which page is being asked about,
        // which the protocol carries as the already-resolved arguments.
        let resolved = request
            .context
            .as_ref()
            .and_then(|context| context.arguments.as_ref());
        let page = resolved
            .and_then(|arguments| arguments.get("name"))
            .cloned();
        // Completions are per environment for the same reason searches are:
        // `node(1)` means a different page in each toolchain, and offering
        // every environment's names at once would be a list nothing can act
        // on.
        let environment = resolved
            .and_then(|arguments| arguments.get("environment"))
            .cloned();
        let values = match argument {
            "name" => self.complete_page_names(typed, environment).await?,
            "heading" | "headings" => self.complete_headings(page, typed, environment).await?,
            "flag" => self.complete_flags(page, typed, environment).await?,
            "environment" => self.complete_environments(typed).await?,
            "section" | "sections" => self.complete_sections(typed).await?,
            // An argument this server has nothing to say about gets an
            // empty list rather than an error: the protocol's answer to
            // "no suggestions" is no suggestions.
            _ => Vec::new(),
        };
        // One more than the limit is asked for below, so a full list is
        // evidence of more rather than a coincidence.
        let has_more = values.len() > COMPLETION_LIMIT;
        let offered: Vec<String> = values.into_iter().take(COMPLETION_LIMIT).collect();
        // `total` is sent only when this list is the whole of what matched,
        // which is the only case the server knows it.
        //
        // It used to be `offered.len()` unconditionally, so it was always
        // the length of the list beside it: §26.10 measured `name: ""`
        // returning `values: 50, total: 50, hasMore: true`, from which a
        // caller concludes there are fifty page names in a 16,292-page
        // manual. The retrievers are asked for `COMPLETION_LIMIT + 1` and
        // never learn the size of what they did not return, so there is no
        // honest number to put there — and absent is better than a wrong
        // one, because the protocol defines an omitted `total` as unknown
        // and a present one as the count of every option. `hasMore` carried
        // the whole signal before this and still does; what is new is that
        // a `total` that *is* present now means something.
        let total = (!has_more).then_some(offered.len() as u32);
        let completion = CompletionInfo::with_pagination(offered, total, has_more)
            .map_err(|error| ErrorData::internal_error(error, None))?;
        Ok(CompleteResult::new(completion))
    }
}

impl ManServer {
    async fn complete_page_names(
        &self,
        typed: String,
        environment: Option<String>,
    ) -> Result<Vec<String>, ErrorData> {
        self.index
            .with(move |index| {
                index.complete_page_names(&typed, COMPLETION_LIMIT + 1, environment.as_deref())
            })
            .await
    }

    async fn complete_headings(
        &self,
        page: Option<String>,
        typed: String,
        environment: Option<String>,
    ) -> Result<Vec<String>, ErrorData> {
        let Some(page) = page else {
            // Headings are only meaningful for a named page, and offering
            // every heading in the manual would be noise: `DESCRIPTION`
            // appears on sixteen thousand pages.
            return Ok(Vec::new());
        };
        self.index
            .with(move |index| {
                index.complete_headings(&page, &typed, COMPLETION_LIMIT + 1, environment.as_deref())
            })
            .await
    }

    async fn complete_flags(
        &self,
        page: Option<String>,
        typed: String,
        environment: Option<String>,
    ) -> Result<Vec<String>, ErrorData> {
        let Some(page) = page else {
            return Ok(Vec::new());
        };
        self.index
            .with(move |index| {
                index.complete_flags(&page, &typed, COMPLETION_LIMIT + 1, environment.as_deref())
            })
            .await
    }

    async fn complete_environments(&self, typed: String) -> Result<Vec<String>, ErrorData> {
        let found = self.index.with(move |index| index.environments()).await?;
        let typed = typed.to_lowercase();
        Ok(found
            .into_iter()
            .map(|env| env.name)
            .filter(|name| name.to_lowercase().starts_with(&typed))
            .collect())
    }

    async fn complete_sections(&self, typed: String) -> Result<Vec<String>, ErrorData> {
        let stats = self.index.with(move |index| index.stats()).await?;
        Ok(stats
            .per_section
            .into_iter()
            .map(|(section, _)| section)
            .filter(|section| section.starts_with(&typed))
            .collect())
    }
}

/// What the server tells a client about itself at initialize time.
///
/// Written for a model rather than for a reader: it says which tool to reach
/// for first and what the environments are, because those are the two things
/// a caller gets wrong without being told. Everything else it can discover
/// from the tool descriptions.
///
/// Built rather than declared, because three of the numbers in it are the
/// section budget's and belong to [`tools::SECTION_CHARS_MIN`] and its two
/// neighbours. It was a `const &str` with those numbers typed into the
/// prose until §40.6 counted how many places were saying them.
///
/// `read_only` chooses between three pairs of paragraphs rather than
/// trimming one text, because a paragraph that names a withheld tool is
/// worse than no paragraph: the caller tries anyway. §46.3 is why each pair
/// is a pair and not a condition inside one sentence.
fn instructions(read_only: bool) -> String {
    let floor = thousands(tools::SECTION_CHARS_MIN);
    let ceiling = thousands(tools::SECTION_CHARS_MAX);
    let default = thousands(tools::SECTION_CHARS_DEFAULT);
    let cold = if read_only {
        COLD_INDEX_READ_ONLY
    } else {
        COLD_INDEX
    };
    let environments = if read_only {
        ENVIRONMENTS_READ_ONLY
    } else {
        ENVIRONMENTS
    };
    let mutating = if read_only { "" } else { MUTATING_TAIL };
    format!(
        "\
These tools answer questions from the manual pages installed on this \
machine, not from memory. Prefer them over recalling flags: the pages here \
are the versions actually installed, which is the point.

{cold}

Start with `search_man` when you do not know which page answers the \
question, then `get_man_section` for the heading it points at. When you know \
the page and the flag, `lookup_flag` is the exact answer and usually the \
small one — though a flag family such as `-XX` matches entries by the \
hundred, so it takes the same `max_chars` budget `get_man_section` does and \
reports `omitted_matches` when it spent it. `get_see_also` follows a page's \
cross references and says which of them this machine actually has.

A search hit carries a `chunk_uri` when the search named no environment. \
Reading it as a resource returns that exact section, and the URI is worth \
keeping in your notes because it stays valid. A URI names no environment, \
so a search confined to one gets no URI at all rather than one that would \
read this host's page instead; reach those pages through the tools, which \
take the name. A read is bounded the way `get_man_section` is, in both \
halves: {default} characters of body by default, and a second budget of \
the same size over the heading and cross-reference lists beside it. The \
budget is a URI parameter — `man://1/tar/OPTIONS?max_chars=20000`, clamped \
to {floor}..={ceiling}. A read that was cut short says so in its `_meta`: \
`manpage-rag/truncated` for either half, `manpage-rag/omitted_chars` for the body, \
and `manpage-rag/omitted_headings`, `manpage-rag/omitted_other_sections` and \
`manpage-rag/omitted_see_also` for the lists, as well as in the prose it \
appends. Both, because the fields ride on `contents[0]` and a client is \
free to hand you the text without them: where `_meta` does not reach you, \
the appended line is the only thing saying anything was cut, so read it \
rather than taking a missing `_meta` for a complete section. Use the URI \
when the exact section is what you want, and the tool when you want \
several headings in one call.

{environments}

Responses are bounded and say when a bound bit: `truncated`, \
`omitted_chars`, `omitted_matches`, `omitted_headings`, `omitted_see_also` \
and `may_have_more` mean there is more to ask for, not that something went \
wrong. `get_man_section` and `lookup_flag` take `max_chars` and echo the \
value they applied, so a clamp is visible in the response rather than only \
by diffing two.

An empty answer usually says whether your filter or your words were the \
reason. A `sections` or `section` value naming a section no page here is in \
comes back in `sections_not_in_index`, and a `headings` value the page does \
not have comes back in `headings_not_found` — so an empty hit list or \
`page_found: false` with both of those empty means the query is the thing \
to change, not the filter. Two cases this does not cover, so do not read \
them as a bad query: a `sections` list where one value matches and another \
matches nothing is narrowed silently, and a `headings` value on \
`search_man` that occurs nowhere in the index is not reported at all. \
`get_man_section` does report an unmatched heading. Heading matching folds \
the common synonyms rather than tolerating misspellings: `exit codes` finds \
`EXIT STATUS` and `command line options` finds `OPTIONS`, but `flags` and \
`OPTIONSS` find nothing and come back in `headings_not_found`. When a \
heading matters, take its spelling from `available_headings` or from a \
search hit's `heading`, both of which are exact.

`search_man`, `get_man_section`, `lookup_flag` and `get_see_also` each \
carry `build`, the commit this server was built from, and `environment`, \
the manual you asked for echoed back. This process keeps the build it was \
started with for your whole session, so if you are recording results to \
compare against later, record `build` with them — otherwise the numbers \
cannot be attributed to any version of the code, and two manuals hold \
different prose for the same page, so record `environment` with them too. \
`man://index/stats` carries the build as `server_build` alongside the \
corpus counts.

`search_man` also carries `retrieval`: `hybrid` when both the lexical and \
the semantic half answered, `lexical` when only the lexical one could, with \
`retrieval_reason` naming the cause when it is not both — this build has no \
embedding model, or this index holds no vectors yet. Prose questions are \
measurably weaker against a `lexical` server, so record it with `build` for \
the same reason: results from the two are not comparable. \
`man://index/stats` carries the same two fields from the same derivation, \
and adds `retrieval: \"none\"` for an index with nothing in it, which is \
the one state a search cannot report because it fails first.{mutating}"
    )
}

/// What a cold index tells a caller, which depends on whether this server
/// can do anything about it.
///
/// §42.3 made every tool fail the same way on an empty index, with text
/// asking for a reindex. A server that withholds [`MUTATING_TOOLS`] cannot
/// offer that, and a caller told to call a tool it cannot see tries anyway.
const COLD_INDEX: &str = "\
If nothing has been indexed yet, every tool here says so the same way: the \
call comes back as a failed tool call whose text asks you to run \
`reindex_man_pages`, which with no arguments walks this host's own manual \
path and takes a few minutes. It is not an argument error and there is \
nothing to fix in your call. `man://index/stats` answers on such a server \
and says `pages: 0`; this has to happen once per machine.";

/// [`COLD_INDEX`] for a server that withholds [`MUTATING_TOOLS`].
const COLD_INDEX_READ_ONLY: &str = "\
If nothing has been indexed yet, every tool here says so the same way: the \
call comes back as a failed tool call saying the index is empty. It is not \
an argument error and there is nothing to fix in your call, and nothing you \
can call here will fix it either — this server is read-only and the tool \
that builds the index is not published. Say so and stop rather than \
retrying. `man://index/stats` answers on such a server and says `pages: 0`.";

/// Which tools take an `environment`, named rather than quantified over.
///
/// §38.13 found "Every tool takes an optional `environment`" false and §39.5
/// replaced it with the five that do and the three that do not. A server
/// that withholds [`MUTATING_TOOLS`] publishes five tools, four of which
/// take one, so the true sentence is a different sentence — not the same
/// sentence with three names a caller cannot use.
const ENVIRONMENTS: &str = "\
The five tools that answer from a manual — `search_man`, \
`get_man_section`, `lookup_flag`, `get_see_also` and `reindex_man_pages` — \
each take an optional `environment`. Omitted, it means this host's own \
manual, which is almost always what you want. The three that are *about* \
the environments do not take one: `list_environments` takes no arguments at \
all and returns every manual, `register_environment` takes `name` and \
`roots`, `forget_environment` takes `name`. `list_environments` shows the \
others: each toolchain on the PATH has its own, and a manual tree copied \
from another machine can be registered as one, so `node(1)` from a \
container is never confused with `node(1)` here.";

/// [`ENVIRONMENTS`] for a server that withholds [`MUTATING_TOOLS`].
const ENVIRONMENTS_READ_ONLY: &str = "\
The four tools that answer from a manual — `search_man`, \
`get_man_section`, `lookup_flag` and `get_see_also` — each take an optional \
`environment`. Omitted, it means this host's own manual, which is almost \
always what you want. `list_environments` takes no arguments at all and \
returns every manual, and it is how you find the others: each toolchain on \
the PATH has its own, and a manual tree copied from another machine can be \
one of them, so `node(1)` from a container is never confused with `node(1)` \
here.";

/// The paragraph that goes with [`MUTATING_TOOLS`], appended when they are
/// published.
///
/// Kept apart rather than written as a condition inside the bounded-response
/// paragraph, where the `reports` clause used to live: a read-only server
/// should not spend its initialize response describing three tools that are
/// not in its listing.
const MUTATING_TAIL: &str = "\
\n\n\
`reindex_man_pages` rebuilds the index and takes `reports`, which it echoes \
the way `get_man_section` echoes `max_chars`. A reindex is three phases \
costing very different amounts — parsing pages, embedding passages, \
building the vector index — so each of its progress notifications names the \
phase it belongs to and counts in that phase's own unit, and `reports` is \
per phase. `register_environment` and `forget_environment` add and drop \
manual trees. None of the three is needed to ask a question.";

#[cfg(test)]
mod stamp {
    /// `concat!` takes literals, so the stamp cannot be built out of
    /// [`VERSION`](super::VERSION) and has to repeat its two `env!`s. That
    /// repetition is the thing §61 is about, so it gets the one assertion
    /// that makes it safe: the bytes the release gate greps for are exactly
    /// the version the handshake reports, with a known prefix.
    #[test]
    fn the_stamp_carries_exactly_the_reported_version() {
        assert_eq!(
            super::BUILD_STAMP,
            format!("manpage-rag-build-id={}", super::VERSION),
            "the release gate would be grepping for a string the protocol \
             never serves"
        );
    }
}
