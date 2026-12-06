//! The tool surface (DESIGN.md §6).
//!
//! The inputs and outputs here are declared rather than borrowed from
//! `manpage-index`, even where a storage type has the same fields. The tool
//! contract is what an agent sees and what its prompts come to depend on, so
//! it should change when someone decides to change it and not because a
//! column moved. It also lets the inputs be the shapes a model can actually
//! produce: a section is a string here, not a `SectionFilter`, and parsing
//! it is this layer's job.
//!
//! Every response is bounded, and every bound says when it bit.

use manpage_index::cancel::Cancel;
use manpage_index::query::{
    FlagMatch, FlagRequest, ManRefOut, ReindexRequest, SearchRequest, SectionFilter,
    SectionRequest, SectionResponse,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ProgressNotificationParam;
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::index::{Failure, Index, RetrievalState, derive_retrieval};
use crate::{ManServer, index::Progress};

/// What a tool says when there is no index at all.
///
/// DESIGN.md §38.2 found five of the seven doors a model has answering
/// `-32602 no environment named host` — about an argument none of those
/// calls sent — and called it the worst finding of that section, because "a
/// model told `invalid_params` about an argument it did not send will try
/// other arguments". §42.3 moves it to the channel §38.10 identified, and
/// this is the text that goes with it.
///
/// It names the recovery in the vocabulary of a thing that has *not*
/// happened yet, which §38.2 is also about: `reindex_man_pages`'s own
/// description says "update the index", and a reader with no index to
/// update does not hear an instruction in that.
pub(crate) const COLD_INDEX: &str = "this server has no index yet, so there is no manual here to read: \
     nothing has been indexed. Call `reindex_man_pages` to build it — with no arguments it walks \
     this host's own manual path, which takes a few minutes and has to happen once. No other tool \
     here can answer until it has.";

/// Tell a cold index apart from a caller who named a manual that is not here.
///
/// Both arrive from `manpage_index` as `NoSuchEnvironment`, and the difference is
/// not in the error: it is whether the caller named the environment or the
/// server defaulted to `host`. §38.10's row five — `environment: "nope"` —
/// is a caller's mistake and stays on the JSON-RPC channel as
/// `invalid_params`. §38.2's case is this server having nothing, which is
/// §42.3.
///
/// The index is asked whether it is empty only here, on a path that has
/// already failed, so the happy path pays nothing for the distinction.
async fn diagnose(index: &Index, named_environment: bool, error: ErrorData) -> Failure {
    if named_environment || !index.is_cold().await {
        return Failure::Protocol(error);
    }
    Failure::Ran(COLD_INDEX.to_string())
}

/// Hits a search may return at once, however large a `limit` is asked for.
///
/// DESIGN.md §6 fixes the default and the ceiling; the two lines below are
/// where they are fixed. The ceiling is the point: an agent that asks for
/// two hundred hits has usually mistaken search for enumeration, and twenty
/// chunks of manual is already more context than the question that produced
/// it.
const SEARCH_LIMIT_DEFAULT: usize = 6;
/// The floor, which is only interesting because it is named.
///
/// A `limit` of zero is a caller meaning "no opinion", and one hit is the
/// smallest useful answer, so the number itself has never been in doubt. It
/// is a constant rather than the literal it was because the clamp below and
/// the `#[schemars(range(...))]` on `SearchParams::limit` have to agree, and
/// §40 is the record of them agreeing by construction instead of by someone
/// copying the pair correctly.
const SEARCH_LIMIT_MIN: usize = 1;
const SEARCH_LIMIT_MAX: usize = 20;

/// Characters of page text returned before truncation, by default.
///
/// Shared with the resource path, which reaches the same text through a
/// URI and used to stop at 20,000 instead (DESIGN.md §24). Two defaults
/// for one body is a difference a caller discovers by diffing two
/// responses, which is not a way to learn a bound.
pub(crate) const SECTION_CHARS_DEFAULT: usize = 8_000;
/// And the most a caller may raise that to. A page is not a file to be
/// read whole through this tool; `get_man_section` with explicit headings is
/// how you read more of one, a heading at a time.
pub(crate) const SECTION_CHARS_MAX: usize = 40_000;
/// The least it may be lowered to, which is `manpage-index`'s own floor
/// (`SectionRequest::effective_max_chars`): below a couple of hundred
/// characters a clipped body is not an answer, only evidence that one
/// exists. Stated here because a bound this server does not enforce is a
/// bound it would otherwise advertise and silently fail to apply.
pub(crate) const SECTION_CHARS_MIN: usize = 200;

/// The most progress reports a reindex will send per phase.
///
/// A ceiling on noise rather than a guard against harm. The real floor on
/// how often the slow phase can report is the encoder's own batch — it
/// cannot report inside one forward pass — and the fast phase is collapsed
/// by the time throttle in `crate::index::Progress`. What this stops is a
/// caller asking for a notification per page of a 16,292-page manual and
/// getting a log nobody can read.
const REINDEX_REPORTS_MAX: usize = 1_000;
/// And the fewest, for [`SEARCH_LIMIT_MIN`]'s reason rather than its own.
///
/// `reports: 0` asks for a pass whose progress cannot be followed, which is
/// what omitting the parameter already means; one report per phase is the
/// floor a phase can honestly have. Named so the schema and the clamp read
/// it from the same place (§40).
const REINDEX_REPORTS_MIN: usize = 1;

/// Cut `body` to `budget` characters, on a paragraph break where there is
/// one and a word boundary otherwise.
///
/// `manpage-index` has the same function and does not export it. Copied rather
/// than exported because the alternative is widening that crate's public
/// surface for one caller, and the two can diverge without consequence:
/// this one bounds a flag entry and that one bounds a section body, and
/// neither promises where the cut lands beyond "not mid-token".
fn clip(body: &str, budget: usize) -> (String, bool, usize) {
    let total = body.chars().count();
    if total <= budget {
        return (body.to_string(), false, 0);
    }
    let mut kept: String = body.chars().take(budget).collect();
    if let Some(cut) = kept.rfind("\n\n").filter(|cut| *cut > budget / 2) {
        kept.truncate(cut);
    } else if let Some(cut) = kept
        .rfind(char::is_whitespace)
        .filter(|cut| *cut > budget / 2)
    {
        kept.truncate(cut);
    }
    let omitted = total - kept.chars().count();
    (kept, true, omitted)
}

/// Which of these section filters name a section no page in this index is in.
///
/// `SectionFilter::from_str` never fails, and cannot: `3pm` and `n` are real
/// sections, so the grammar has to take any string. §26.6 measured what that
/// costs. `"banana"` arrives as a well-formed filter, and
/// `get_man_section{name: "tar", section: "banana"}` answers `page_found:
/// false` — which `SectionOut` documents as meaning the page is not
/// installed here, so a caller is told `tar` is absent because it misspelled
/// a section. Through `search_man` the same mistake is an empty hit list,
/// byte-identical to a query that simply matched nothing. §26.6's words:
/// "your filter matched nothing in this index" and "your words matched
/// nothing" are cheaply separable and currently are not separated.
///
/// Reported as a field rather than refused as `invalid_params`, which is a
/// change of mind a test caused and §30 records. §19's argument — a rejected
/// call is a bug report and an ignored one is a wrong answer — reaches the
/// parameter *name*, where the server knows the caller is wrong. Here it
/// does not: the only oracle available is the corpus, and the corpus cannot
/// tell a section that is not a section from a section this index has no
/// pages in. On a two-page fixture `section: "9"` is the latter, and
/// refusing it would tell a caller it got a parameter wrong because the
/// index is small. A field says what was found without claiming whose fault
/// it is, and the caller still gets its answer.
///
/// Asked only where the answer was empty, so an ordinary call pays nothing
/// for the `stats()` query and it lands on the path that was going to
/// disappoint the caller anyway. The consequence is in §30: a `sections`
/// list where one member is bogus and another returns hits is still
/// narrowed silently.
///
/// Index-wide rather than per environment, which is the permissive
/// direction on purpose: it names only a section that exists in no manual
/// this index holds, never one that exists in a manual the caller did not
/// name.
async fn sections_not_in_index(
    index: &crate::Index,
    given: &[String],
    parsed: &[SectionFilter],
) -> Result<Vec<String>, ErrorData> {
    if given.is_empty() {
        return Ok(Vec::new());
    }
    let stats = index.with(move |index| index.stats()).await?;
    // An index with nothing in it has no sections to check against, and
    // naming every filter against an empty corpus would say the caller's
    // spelling was wrong when the corpus is simply not built yet.
    if stats.per_section.is_empty() {
        return Ok(Vec::new());
    }
    let held: Vec<manpage_parser::Section> = stats
        .per_section
        .iter()
        .map(|(section, _)| manpage_parser::Section::new(section))
        .collect();
    Ok(given
        .iter()
        .zip(parsed)
        .filter(|(_, filter)| !held.iter().any(|section| filter.matches(section)))
        .map(|(raw, _)| raw.clone())
        .collect())
}

/// Spend a budget of characters over a list, in order, keeping items whole.
///
/// Returns what fits and how many were left out, and takes the remaining
/// budget by reference so several lists can share one.
///
/// Items are kept whole and the first that does not fit ends the list:
/// half a heading is not a heading, and a list with a hole in it is worse
/// than a prefix of one, because `available_headings` is in page order and
/// a caller reads it as such. Unlike `lookup_flag`'s `exact`, an empty list
/// here is not ambiguous — the count beside it says whether it is empty
/// because the page has nothing or because the budget was spent.
///
/// `weigh` returns bytes where the body budget counts characters. They
/// differ only for non-ASCII text and only in the conservative direction,
/// since a UTF-8 string is never shorter in bytes than in characters, so a
/// list is bounded at least as tightly as the number says.
/// How many entries of each list the budget had no room for.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ListsOmitted {
    pub(crate) other_sections: usize,
    pub(crate) available_headings: usize,
    pub(crate) see_also: usize,
}

impl ListsOmitted {
    /// Whether any list was cut.
    pub(crate) fn any(&self) -> bool {
        self.other_sections > 0 || self.available_headings > 0 || self.see_also > 0
    }
}

/// Spend one list budget over a page's three lists, in order, in place.
///
/// Both doors onto a page call this, and that is the point. §30.5 gave the
/// lists a budget and §38.3 measured where it went: into `get_man_section`
/// and not into `man://{section}/{name}`, which reaches the same text and
/// kept printing all of it. `man://1/zshall?max_chars=200` returned 9,881
/// characters of which 34 were body — 0.34%, which is §26.4's own figure for
/// the defect §30.5 was fixing, in the sibling path.
///
/// So the order and the weighing are named once here rather than written
/// twice, which is the fix §11.2 made for a bound, §26.9 for a codec and
/// this file's mime constants for a type. The order is §30.5's and the
/// reasoning is unchanged: `other_sections` is a handful of entries and
/// disambiguates the page in hand, `available_headings` is what the
/// follow-up call is made from, and `see_also` is the one a caller can get
/// in full from `get_see_also` instead.
pub(crate) fn fit_lists(page: &mut SectionResponse, budget: usize) -> ListsOmitted {
    let mut left = budget;
    let (other_sections, omitted_other_sections) = fit_list(
        std::mem::take(&mut page.other_sections),
        &mut left,
        |section| section.as_str().len(),
    );
    page.other_sections = other_sections;
    let (available_headings, omitted_headings) = fit_list(
        std::mem::take(&mut page.available_headings),
        &mut left,
        String::len,
    );
    page.available_headings = available_headings;
    let (see_also, omitted_see_also) =
        fit_list(std::mem::take(&mut page.see_also), &mut left, |reference| {
            reference.target_name.len()
                + reference.target_section.as_str().len()
                + reference
                    .one_line_summary
                    .as_deref()
                    .map_or(0, |summary| summary.len())
        });
    page.see_also = see_also;
    ListsOmitted {
        other_sections: omitted_other_sections,
        available_headings: omitted_headings,
        see_also: omitted_see_also,
    }
}

fn fit_list<T>(items: Vec<T>, budget: &mut usize, weigh: impl Fn(&T) -> usize) -> (Vec<T>, usize) {
    let total = items.len();
    let mut kept: Vec<T> = Vec::new();
    for item in items {
        let cost = weigh(&item);
        if cost > *budget {
            break;
        }
        *budget -= cost;
        kept.push(item);
    }
    let omitted = total - kept.len();
    (kept, omitted)
}

/// Fit flag entries into a budget of body characters, in order.
///
/// Returns what fits, how much of the budget it spent, whether anything was
/// cut, and how many entries were left out.
///
/// Entries past the budget are **dropped and counted**, not returned with
/// empty bodies, and that is the whole design. §26.4's complaint about
/// `get_man_section` is a budget that governs a minority of a response's
/// bytes; a flag entry carries its page, section, heading, every spelling
/// of the flag and the term it was found under, which on the entries
/// §26.3 measured is about a quarter of its size. Keeping an entry's
/// metadata only when its body was kept bounds the two together, so this
/// budget governs the response rather than a part of it.
///
/// The first entry is always returned, clipped if it has to be. An empty
/// `exact` beside `page_found: true` is how this tool says there is no such
/// flag, and a bound must not be able to say that.
fn fit_flags(entries: Vec<FlagMatch>, budget: usize) -> (Vec<FlagMatchOut>, usize, bool, usize) {
    let total = entries.len();
    let mut kept: Vec<FlagMatchOut> = Vec::new();
    let mut spent = 0usize;
    let mut truncated = false;
    for entry in entries {
        let left = budget.saturating_sub(spent);
        if left == 0 && !kept.is_empty() {
            break;
        }
        let mut out = into_flag(entry);
        let length = out.body.chars().count();
        if length > left {
            let (body, cut, omitted) = clip(&out.body, left);
            out.body = body;
            out.truncated = cut;
            out.omitted_chars = omitted;
            truncated |= cut;
        }
        spent += length.min(left);
        kept.push(out);
    }
    let omitted_matches = total - kept.len();
    (
        kept,
        spent,
        truncated || omitted_matches > 0,
        omitted_matches,
    )
}

fn parse_sections(given: &[String]) -> Result<Vec<SectionFilter>, ErrorData> {
    given
        .iter()
        .map(|raw| {
            raw.parse::<SectionFilter>().map_err(|error| {
                ErrorData::invalid_params(
                    format!("section {raw:?} is not a section or section group: {error}"),
                    None,
                )
            })
        })
        .collect()
}

fn parse_section(given: Option<&String>) -> Result<Option<SectionFilter>, ErrorData> {
    match given {
        None => Ok(None),
        Some(raw) => Ok(Some(parse_sections(std::slice::from_ref(raw))?.remove(0))),
    }
}

/// Every parameter struct below denies unknown fields, and the reason is
/// DESIGN.md §19. `sections` and `headings` default to empty, so serde's
/// ordinary behaviour turned a misspelled parameter name into *no filter* —
/// `section: ["2"]` and `Sections: ["2"]` both produced byte-identical
/// output to sending no filter at all, with no error anywhere. A caller
/// cannot distinguish a filter that was honoured from one that was
/// discarded, which is §12.4's failure returning through the front door:
/// the answer silently widens and nothing says so.
///
/// A wrong *type* was always rejected — `[2, 3]` and `"2,3"` both error —
/// so this closes the one gap, at the cost of refusing a call that carries
/// a field this server does not know. That is the right trade for a tool
/// whose parameters confine a search: a rejected call is a bug report, and
/// an ignored one is a wrong answer.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchParams {
    /// What to look for. Prose, a flag, a function name, or a mixture: the
    /// lexical half answers what you spelled and the semantic half answers
    /// what you meant.
    pub query: String,
    /// Sections or section groups to confine the search to, e.g. `["1"]`
    /// for commands or `["3pm"]` for that exact section. A bare number is
    /// the whole group, so `"3"` matches `3`, `3pm` and `3tcl`.
    #[serde(default)]
    pub sections: Vec<String>,
    /// Headings to confine the search to, e.g. `["OPTIONS"]`.
    #[serde(default)]
    pub headings: Vec<String>,
    // The numbers this sentence used to carry — "Default 6, clamped to
    // 20" — are `default`, `minimum` and `maximum` below, and a JSON Schema
    // keyword needs no prose to introduce it. §26.5 put the range there;
    // §40.5 found the prose still restating it with no test comparing the
    // two, and §40.6 deleted the restatement rather than deriving it. This
    // comment is `//` and not `///` for §38.11's reason: rustdoc here is
    // the published description, and provenance a caller cannot act on is
    // payload.
    /// How many hits to return.
    ///
    /// A value outside the published range is clamped rather than refused —
    /// the decision `a_search_limit_is_clamped_rather_than_refused` records
    /// — and `SearchOut::limit` says which value was applied.
    #[schemars(
        extend("default" = SEARCH_LIMIT_DEFAULT),
        range(min = SEARCH_LIMIT_MIN, max = SEARCH_LIMIT_MAX)
    )]
    pub limit: Option<usize>,
    /// Which manual to search. Omitted means this host's own.
    pub environment: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchHitOut {
    pub page_name: String,
    pub section: String,
    pub heading: String,
    /// Flags documented in this chunk, when it documents any.
    pub flags: Vec<String>,
    /// Rank-derived, and **not a confidence**: not comparable between
    /// queries, and not a threshold to gate on.
    ///
    /// `score_weight` is `0.0`, so the number is reciprocal-rank
    /// throughout — it says where this hit came in the list beside it and
    /// nothing about whether the list is any good. Use the order, and
    /// `semantic` below for whether the prose half answered.
    // §18.3 is why the sentence above exists: a caller had read this as a
    // confidence and been misled, and it was the one field in this schema
    // with no description at all (§26.10), beside a `build` that spent 705
    // characters explaining a past incident. §45 took the 705 characters
    // down and left the field's own sentence, which is the shape §38.11
    // asked for.
    pub score: f32,
    /// Resource URI for the chunk this hit came from, readable directly —
    /// and **null when the search named an environment**, because then there
    /// is no such URI to give.
    ///
    /// A URI names no environment by design: it is the string an agent
    /// writes down and comes back to, so its meaning cannot depend on an
    /// argument beside it, and a read is answered from this host's own
    /// manual in its own resolution order.
    ///
    /// The round trip is therefore withdrawn whenever `environment` was
    /// sent, including when the name happens to be one the default order
    /// would have reached anyway: the server cannot promise a URI lands in
    /// a named tree. Reach a named environment's pages through the tools,
    /// which take the name.
    // §7, restated in `resources.rs`. §26.2 measured what the two promises
    // cost together: a hit from a tree registered as `container` handed
    // back `man://1/tar/OPTIONS`, and reading it returned the *host's*
    // `tar` — no error, a plausible body, the wrong machine's manual, which
    // is the one thing the environments mechanism exists to prevent. A URI
    // right by coincidence is not a contract, which is why the withdrawal
    // does not look at whether the name would have resolved here anyway.
    pub chunk_uri: Option<String>,
    pub snippet: String,
    /// Which flag this chunk matched on, when it matched on one of them
    /// rather than on the chunk as a whole.
    ///
    /// A hit is a whole section, and a section such as `tar(1)`'s `OPTIONS`
    /// documents 127 flags. Both halves of the retriever work one flag at a
    /// time underneath — a vector per flag, a lexical document per flag —
    /// so the one that answered is known, and this is it. Use it to tell a
    /// hit that matched *because of* `-R` from the same section matching on
    /// something else in it entirely, and pass its `flags` to `lookup_flag`
    /// for the entry's own text.
    ///
    /// Null when the chunk's own prose matched — a `DESCRIPTION`, a page
    /// name, a section documenting no flags — and on an index built before
    /// the server recorded this, which answers exactly as it did before.
    pub matched_flag: Option<MatchedFlagOut>,
}

/// The one flag a search hit matched on, where it matched on one.
//
// No rustdoc link to the field this hangs off, and no citation: this
// paragraph *is* the published description (§45), and
// `no_published_description_carries_this_files_provenance` is the test that
// holds the line.
#[derive(Debug, Serialize, JsonSchema)]
pub struct MatchedFlagOut {
    /// The term line as the page wrote it, e.g. `-R, -r`.
    pub term: String,
    /// Every spelling this entry documents, so `-r` and `--recursive` come
    /// back together whichever of them the query used.
    pub flags: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SearchOut {
    pub hits: Vec<SearchHitOut>,
    /// Section filter values this index has no page in, as the caller spelled
    /// them.
    ///
    /// Populated only when the answer was otherwise empty: an empty hit
    /// list has three causes — a filter that excluded the answer, a filter
    /// that matches nothing anywhere, and a query with no match — and this
    /// separates the middle one from the other two. Empty where the filters
    /// are all sections this index holds, so an empty list beside no hits
    /// means the query is the thing to change.
    ///
    /// Not an error, because the only oracle is the corpus and the corpus
    /// cannot tell a section that is not a section from a section this
    /// index has no pages in.
    // §26.6. The last sentence used to end "See [`sections_not_in_index`]",
    // a rustdoc link on the field of that name — one of the five §38.11
    // counted that no model can resolve, and this one pointed at itself.
    pub sections_not_in_index: Vec<String>,
    /// The environment this search was confined to, echoed, and null when it
    /// was not confined.
    ///
    /// Two environments genuinely hold different prose for the same
    /// `(name, section)`, so a recorded answer that does not say which
    /// manual produced it cannot be checked later. Echoed rather than
    /// resolved: it is the caller's argument back, not a claim about which
    /// of the host's own trees answered when the argument was absent.
    // §26.8's argument for `build`, with the variable that actually changes
    // the text. Which tree answered is not reported by the retrievers, so
    // "echoed rather than resolved" is a limit and not a preference.
    pub environment: Option<String>,
    /// The limit actually applied, after the default and the ceiling.
    pub limit: usize,
    /// True when the hit list is exactly `limit` long, so there may be more
    /// behind it. Not a count of what was left: the retrievers are asked for
    /// a window and never learn the size of what they did not return.
    pub may_have_more: bool,
    /// What answered this: `hybrid` or `lexical`, with the reason beside
    /// it when it is not both.
    ///
    /// Prose questions do measurably worse against a `lexical` server, so
    /// answers from the two are not comparable: record this with `build`.
    /// `man://index/stats` carries the same two fields from the same
    /// derivation.
    ///
    /// Flattened, so the two fields sit beside `build` rather than nested
    /// under a name a caller has to know about first.
    // This replaced `semantic: bool` at DESIGN.md §42, and §38.6 is why:
    // that flag was `cfg(have_onnx_model)` and the vector store opening —
    // *could this process embed a query* — while its own description
    // invited a caller to read it as *did both halves answer this*. The two
    // differ whenever a corpus indexed without the weights is served by a
    // build that has them, where the old field said `true` beside a
    // `vectors: 0` in `man://index/stats`. One derivation
    // (`derive_retrieval`) read by both doors is what makes that
    // disagreement unconstructible rather than merely fixed. §10 has the
    // measurement behind the first sentence of the second paragraph.
    #[serde(flatten)]
    pub retrieval: RetrievalState,
    /// The commit this server was built from, `-dirty` if the tree was not
    /// clean. `unknown` where there was no git to ask.
    ///
    /// On every response rather than only in `man://index/stats`, because a
    /// stdio server keeps the build it was spawned with for the client's
    /// whole session: record this beside any measurement taken from this
    /// server, or the measurement cannot be attributed to a version of the
    /// code later.
    // DESIGN.md §20. It happened — fourteen measurements recorded from a
    // process hours stale, with no way to notice — and it cost two sessions
    // three rounds. The dozen characters per response is the same trade
    // `retrieval` above makes.
    pub build: &'static str,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SectionParams {
    /// Page name, e.g. `tar`.
    pub name: String,
    /// Section or section group, e.g. `"1"`. Omitted searches every
    /// section and takes the environment's own resolution order.
    pub section: Option<String>,
    /// Headings to return. Empty returns `NAME`, `SYNOPSIS` and the summary
    /// rather than the whole page, which is what makes this tool safe to
    /// call on a page you have not seen: `available_headings` comes back
    /// either way, so the second call can ask for what it needs.
    ///
    /// A heading this page does not have comes back in
    /// `headings_not_found` rather than going nowhere quietly.
    #[serde(default)]
    pub headings: Vec<String>,
    // The three numbers are `default`, `minimum` and `maximum` below
    // (§40.5, §40.6); the sentence used to repeat them.
    /// Characters of body text across the whole response — not per
    /// heading, so asking for five headings does not buy five budgets.
    ///
    /// The lists beside the bodies — `available_headings`, `see_also` and
    /// `other_sections` — share a second budget of the same size, so the
    /// response's text is bounded at twice this number. At the default
    /// nothing is dropped from any page measured; it bites when a caller
    /// asks for little, which is when it should.
    // §26.4 is why the lists are bounded at all: before it the knob reached
    // the bodies and nothing else, so `get_man_section{name: "zshall",
    // max_chars: 200}` returned 34 characters of body inside a
    // 10,525-character response and reported `truncated: false`. A bound
    // that governs 0.3% of what arrives is harder to use than no bound,
    // because a caller cannot tell it from an absence. At the default,
    // zshall's 170 headings and 60 cross references come to about 6,000
    // characters together, under the budget they share.
    #[schemars(
        extend("default" = SECTION_CHARS_DEFAULT),
        range(min = SECTION_CHARS_MIN, max = SECTION_CHARS_MAX)
    )]
    pub max_chars: Option<usize>,
    pub environment: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SectionTextOut {
    pub heading: String,
    pub body: String,
    /// True when `body` stops short of the section's text.
    pub truncated: bool,
    /// How much was left out, in characters.
    pub omitted_chars: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SectionOut {
    /// False when this manual has no such page. Not an error: the question
    /// was well formed and the answer is that the page is not installed
    /// here, which a caller needs to be able to act on. The two other page
    /// tools say it the same way.
    pub page_found: bool,
    pub page_name: String,
    pub section: String,
    pub summary: Option<String>,
    pub sections: Vec<SectionTextOut>,
    /// Headings that were asked for and that this page does not have, as
    /// the caller spelled them.
    ///
    /// Matching is tolerant of spelling — `exit codes` finds `EXIT
    /// STATUS` — so a heading listed here was not merely spelled oddly:
    /// the page has nothing it could mean. Empty when every heading
    /// landed, and empty when none was asked for.
    ///
    /// A heading the budget had no room for is *not* listed here; it is
    /// what `truncated` reports.
    // §26.6: `headings: ["EXIT STATUS", "NOSUCHHEADING"]` returned the one
    // section with no mention that the second went nowhere, so a filter
    // that excluded the answer and a filter that names nothing looked the
    // same.
    pub headings_not_found: Vec<String>,
    /// The `section` value asked for, when this index has no page in it at
    /// all — a list because the two tools report this the same way, holding
    /// at most one entry here.
    ///
    /// Distinct from `page_found: false`, which means the page is not
    /// installed here: a mistyped section is the caller's spelling and not
    /// a fact about the manual.
    // §26.6: before this, a mistyped section arrived as `page_found:
    // false`, so a caller was told `tar` is absent because it had
    // misspelled a section. `SearchOut::sections_not_in_index` carries the
    // reason this is a field and not a refusal; the rustdoc link that used
    // to stand here pointed at this field instead (§38.11, §45).
    pub sections_not_in_index: Vec<String>,
    /// The headings this page has, in page order, so a caller can ask again
    /// for one it did not know to ask for.
    ///
    /// Bounded by the list budget `max_chars` sets, and `omitted_headings`
    /// says how many did not fit. A prefix rather than a sample: these are
    /// in page order and a caller reads them as such.
    pub available_headings: Vec<String>,
    /// Headings this page has and this response did not have room for.
    pub omitted_headings: usize,
    /// Other sections publishing this name, e.g. `printf(1)` and
    /// `printf(3)`.
    pub other_sections: Vec<String>,
    /// Entries of `other_sections` the budget had no room for. Realistically
    /// zero: a name is published in a handful of sections at most, and this
    /// list is spent first of the three for that reason.
    pub omitted_other_sections: usize,
    pub see_also: Vec<ManRefOutJson>,
    /// Cross references the budget had no room for.
    pub omitted_see_also: usize,
    /// The budget actually applied, after the default and the clamp, so a
    /// caller that asked for more than the ceiling can tell its own budget
    /// from the server's without diffing two responses.
    // §26.5: the resource path put `manpage-rag/max_chars` in its `_meta`
    // because §24.3 argued a response that applied a bound should say which
    // bound it applied; this path echoed nothing, so both ends of its clamp
    // were silent.
    pub max_chars: usize,
    /// True when this response stops short of the page — a body cut, or a
    /// list cut, or both.
    ///
    /// Each section's `omitted_chars` and the three `omitted_*` counts say
    /// where.
    // It used to mean a cut body alone, which is §26.4's complaint in one
    // field: the lists were the larger part of the bytes and nothing
    // reported them, so `truncated: false` on a 10,525-character `zshall`
    // response was true about the bodies and wrong about the response.
    pub truncated: bool,
    /// The environment this page was read from, echoed, and null when none
    /// was named.
    ///
    /// Two environments hold different prose for the same
    /// `(name, section)`, so without this a response from a tree
    /// registered as `container` is indistinguishable from the host's —
    /// `page_name: "tar"`, `section: "1"`, and nothing else to tell them
    /// apart.
    ///
    /// Echoed rather than resolved: it is the caller's argument back, not a
    /// claim about which of the host's own trees answered when the argument
    /// was absent.
    // This and `build` below are on all three page tools for the reason
    // §24.5 left open and §26.8 restated: `build` was on `SearchOut` and in
    // `man://index/stats` and nowhere else, so a caller that recorded a
    // `get_man_section`, `lookup_flag` or `get_see_also` answer could not
    // attribute it to a commit — §20's failure exactly, surviving on these
    // three because §20 was written while looking at search. §27 did
    // search's half of the environment echo. Which tree answered is not
    // something the retrievers report.
    pub environment: Option<String>,
    /// The commit this server was built from, `-dirty` if the tree was not
    /// clean, `unknown` where there was no git to ask. Record it beside any
    /// measurement taken from this server: a stdio server keeps one build
    /// for the client's whole session.
    pub build: &'static str,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ManRefOutJson {
    pub target_name: String,
    pub target_section: String,
    /// Whether this manual actually has the page it points at. A manual
    /// cites pages that are not installed, and a caller following the graph
    /// should know which links go nowhere before it spends a call on one.
    pub exists_locally: bool,
    pub one_line_summary: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FlagParams {
    /// Page name, e.g. `tar`.
    pub name: String,
    pub section: Option<String>,
    /// The flag, with or without its dashes: `--strip-components`, `-C`.
    pub flag: String,
    // The three numbers are `default`, `minimum` and `maximum` below, and
    // they are `get_man_section`'s own: one body has one budget (DESIGN.md
    // §24), so both doors read one set of constants (§40.1, §40.6).
    /// Characters of body text across the whole response — not per entry,
    /// so a flag documented forty times does not buy forty budgets. The
    /// same budget `get_man_section` takes, because one body has one
    /// budget. A flag family such as `-XX` can match entries by the
    /// hundred, which is what this bounds.
    // DESIGN.md §24 for one body one budget. This tool had no bound at all
    // until §26.3 measured it: `java -XX` returned 186 entries and 72,408
    // characters, about 18,000 tokens, from the tool the server's own
    // instructions call the cheap one, with nothing in the response saying
    // it was large and no parameter available to have asked for less.
    // `near` was capped at 8 and `exact` at nothing, so the server bounded
    // the speculative half of the answer and not the authoritative one.
    #[schemars(
        extend("default" = SECTION_CHARS_DEFAULT),
        range(min = SECTION_CHARS_MIN, max = SECTION_CHARS_MAX)
    )]
    pub max_chars: Option<usize>,
    pub environment: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FlagMatchOut {
    pub page_name: String,
    pub section: String,
    pub heading: String,
    /// Every flag this entry documents, which is how `-z` and
    /// `--compress` come back together when either is asked for.
    pub flags: Vec<String>,
    pub term: String,
    pub body: String,
    /// True when `body` stops short of the entry's text, which the budget
    /// can do to the last entry it had room for.
    pub truncated: bool,
    /// How much of this entry was left out, in characters.
    pub omitted_chars: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct FlagOut {
    /// Whether the page exists at all, which separates "no such flag" from
    /// "no such page" — two different mistakes with two different fixes.
    pub page_found: bool,
    pub exact: Vec<FlagMatchOut>,
    /// Offered only when `exact` is empty: flags documented on the page that
    /// resemble the one asked for, or — for a flag of one or two characters
    /// — that begin with it. `near_by_prefix` says which, and `near_found`
    /// how many there were.
    ///
    /// A prefix family is offered whole or not at all: a sample of a family
    /// of 828 is not a correction, so above eight the count is the answer
    /// and this list is empty — except for a flag that is the one you asked
    /// for but for case, which is a correction and is always offered.
    // §43.3 is why a sample is not a correction and §43.4 is the case
    // rescue; §45.2's rule put both citations here rather than in the text
    // above, which is the description a caller reads.
    pub near: Vec<FlagMatchOut>,
    /// Candidates the near search found, before any cap or budget.
    ///
    /// Read it with `near_by_prefix`: a prefix family is offered whole or
    /// not at all, so `near_found: 828` beside an empty `near` means 828
    /// flags on this page begin with what you asked for and none of them is
    /// a correction — narrow the flag, or read the page's `OPTIONS` with
    /// `get_man_section`. `near_found: 0` beside an empty `near` means
    /// nothing on the page begins with it at all, which is a different
    /// answer.
    // DESIGN.md §43 added this field because `near` alone cannot say how
    // much it is a sample of: the two cases named above used to be one
    // answer. The sentence above is the caller-facing half of what §43's
    // own description said, split per §45.2.
    pub near_found: usize,
    /// Whether `near` holds flags that begin with what was asked for rather
    /// than flags that resemble it.
    ///
    /// True only for a query of one or two bare characters, where neither
    /// resemblance rule can fire: the edit budget is zero below four
    /// characters, and containment needs three characters of agreement. A
    /// prefix list is a menu to choose from; a resemblance list is a
    /// correction to accept.
    // §38.9 proved the two rules cannot fire on a query that short, which is
    // why those queries got a rule of their own rather than a lower floor;
    // §43 is that rule.
    pub near_by_prefix: bool,
    /// The budget actually applied, after the default and the clamp, so a
    /// caller that asked for more than the ceiling can tell its own budget
    /// from the server's.
    // §26.5's reason, which this tool had the chance to get right from the
    // start.
    pub max_chars: usize,
    /// True when the budget stopped this response short — a body cut, an
    /// entry left out, or both.
    pub truncated: bool,
    /// Entries that matched and were not returned, because the budget was
    /// spent before they were reached. Ask again with a larger `max_chars`,
    /// or with a more specific flag.
    pub omitted_matches: usize,
    /// The environment this flag was looked up in, echoed, and null when
    /// none was named. The caller's argument back, not a claim about which
    /// of the host's own trees answered.
    pub environment: Option<String>,
    /// The commit this server was built from, `-dirty` if the tree was not
    /// clean, `unknown` where there was no git to ask.
    pub build: &'static str,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SeeAlsoParams {
    pub name: String,
    pub section: Option<String>,
    pub environment: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SeeAlsoOut {
    pub page_found: bool,
    pub refs: Vec<ManRefOutJson>,
    /// The environment this page's references were read from, echoed, and
    /// null when none was named. The caller's argument back, not a claim
    /// about which of the host's own trees answered.
    pub environment: Option<String>,
    /// The commit this server was built from, `-dirty` if the tree was not
    /// clean, `unknown` where there was no git to ask.
    pub build: &'static str,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReindexParams {
    /// Manual roots to walk. Empty means every root this host has, or every
    /// root of `environment` when one is named.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Re-read and re-embed everything, rather than skipping files whose
    /// fingerprint and claims are unchanged. Slow by design, and how slow
    /// depends on this build: without the embedding model a forced pass
    /// over this host's 16,292 pages is about a minute against five
    /// seconds, and with it the re-embed dominates and takes about two
    /// hours. `man://index/stats` says which build this is.
    // The two numbers are DESIGN.md §28.2's and §3.7.12's.
    #[serde(default)]
    pub force: bool,
    /// Reindex one environment's roots instead of every root. Cheaper, and
    /// the only safe way to refresh a registered tree without walking the
    /// host's manual.
    pub environment: Option<String>,
    /// How many progress notifications to send, per phase.
    ///
    /// Nothing is sent at all unless this request carries a progress
    /// token, so this sets the granularity of progress rather than asking
    /// for it. Clamped into the published range and echoed back as
    /// `reports`, so a clamp is visible in the response rather than only by
    /// diffing two.
    ///
    /// Per phase because a pass is three of them and they are not
    /// comparable: parsing pages, embedding passages, and building the
    /// vector index. An upper bound rather than a promise — a pass with
    /// fewer units of work than this sends fewer reports, the encoder
    /// finishes passages a batch at a time and cannot report inside one,
    /// and the server sends at most one notification every 500ms however
    /// many the pass offers.
    ///
    /// A value outside the published range is clamped rather than refused,
    /// and `ReindexOut::reports` says which value was applied.
    // §38.4: this parameter arrived with §37 publishing `{"minimum": 0}`
    // and no maximum, which is §26.5's finding on `limit` and `max_chars`
    // word for word — "a bound applied and not advertised, in the one
    // place a program would look" — on a parameter added after those two
    // were fixed. §40.5 then found the sentence above restating what the
    // schema had begun publishing, which §40.6 deleted. `//` and not `///`
    // for §38.11's reason.
    #[schemars(
        extend("default" = manpage_index::progress::DEFAULT_REPORTS),
        range(min = REINDEX_REPORTS_MIN, max = REINDEX_REPORTS_MAX)
    )]
    pub reports: Option<usize>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReindexOut {
    pub indexed: usize,
    pub updated: usize,
    pub skipped: usize,
    /// Pages whose text the index already held, so only their claims were
    /// written: no parse and no embedding.
    pub folded: usize,
    /// Files that are no longer on disk.
    pub removed: usize,
    /// Pages no file on disk holds any more.
    pub dropped: usize,
    pub failed: usize,
    pub scope: Option<String>,
    /// Whether this pass stopped early because the caller withdrew it.
    ///
    /// `true` means the counts beside it are a prefix of the work, not a
    /// failure: what was indexed is indexed and searchable, and the pages
    /// the pass never reached are picked up by the next one. A caller that
    /// sent `notifications/cancelled` and is reading this at all is the
    /// unusual case — the request it belongs to was withdrawn — but a
    /// client that cancelled on a timeout and then asked
    /// `man://index/stats` deserves to know which kind of partial index it
    /// is looking at.
    pub cancelled: bool,
    pub duration_ms: u64,
    /// Progress reports per phase this pass was willing to send, after
    /// clamping — not the number actually sent, which depends on how much
    /// work there was and on the throttle. Echoed so a clamped or
    /// defaulted value is visible here rather than only by inference.
    pub reports: usize,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct EnvironmentOut {
    pub name: String,
    pub roots: Vec<String>,
    /// An environment whose roots are searched after this one's.
    pub extends: Option<String>,
    /// Whether this is one of the host's own trees. A registered tree is
    /// not trusted: its `.so` includes may not leave it, so a foreign page
    /// cannot fold onto a local one.
    pub trusted: bool,
    /// How it came to exist: discovered on this host, or registered.
    pub origin: String,
}

/// The environments, wrapped.
///
/// A bare array would serialise, but MCP's structured content is an object:
/// `Json<Vec<T>>` publishes no output schema and reaches the caller as a
/// text block instead of `structuredContent`. One field is the price of
/// being machine-readable.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EnvironmentsOut {
    pub environments: Vec<EnvironmentOut>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterParams {
    /// Name to register the tree under. Must not be a name already taken.
    pub name: String,
    /// Manual roots, in resolution order: the first root that supplies a
    /// `(name, section)` owns it.
    pub roots: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForgetParams {
    pub name: String,
}

/// `list_environments` takes nothing, and says so rather than ignoring what
/// it is given.
///
/// A struct with no fields looks like ceremony and is not. §38.5 measured
/// what the absence cost: this was the one tool with no parameter struct, so
/// `deny_unknown_fields` — which §19 added to every other one and §26.12
/// confirmed works — had nothing to attach to, and rmcp dropped the
/// arguments. `list_environments{environment: "node-v20.18.0"}` therefore
/// answered with all sixteen environments and `isError: false`.
///
/// Which argument it dropped is the reason this is a defect and not a
/// curiosity. `INSTRUCTIONS` said "Every tool takes an optional
/// `environment`", so the way to reach it was to believe the server: the
/// answer silently widened from one environment to sixteen, which is §19's
/// "an ignored call is a wrong answer" arrived at by following the
/// instructions. The sentence is corrected too (§38.13), and a caller that
/// read the old one still gets a refusal rather than a wrong answer.
///
/// Deliberately *not* an `environment` filter. Filtering a list of sixteen
/// is something the caller can do, and a tool whose whole job is to say what
/// the names are should not need one of them first.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NoParams {}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ForgetOut {
    /// False when there was no such environment, which is not an error:
    /// forgetting what is already forgotten is the state the caller wanted.
    pub forgotten: bool,
    /// What forgetting did and when: the pages are unreachable at once, and
    /// they leave the index at the next reindex.
    ///
    /// Naming the environment is the *only* route to a registered tree's
    /// pages — it `extends` nothing, so `host` never claims them — and the
    /// name stops resolving on this call. The pages are still in the index
    /// while that is true; the next reindex is when they leave it.
    // The sentence this replaces had the two halves the wrong way round,
    // and §28.4 measured it: the same requests go from two search hits to
    // `-32602 no environment named …` in the same minute.
    pub note: String,
}

#[tool_router(router = tool_router, vis = "pub(crate)")]
impl ManServer {
    /// Search the manual, lexically and semantically at once.
    #[tool(
        name = "search_man",
        // "a readable URI for each" until §38.12: §27 withdrew that promise
        // from `chunk_uri`, where it is now explained at length, and left it
        // standing in the sentence a model reads *before* deciding whether to
        // call the tool. A description is the one piece of prose a caller
        // cannot skip, so it carries the condition rather than the slogan.
        description = "Search this host's manual pages by prose, flag or symbol. \
                       Returns ranked chunks with a snippet, and a readable \
                       resource URI for each hit when the search named no \
                       environment. Use this when you do not already know \
                       which page answers the question."
    )]
    pub async fn search_man(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<Json<SearchOut>, Failure> {
        let limit = params
            .limit
            .unwrap_or(SEARCH_LIMIT_DEFAULT)
            .clamp(SEARCH_LIMIT_MIN, SEARCH_LIMIT_MAX);
        let sections = parse_sections(&params.sections)?;
        // The parsed filters are kept for the diagnosis below, which needs
        // them beside the strings the caller spelled: `params.sections` is
        // never moved, so only this half has to be cloned.
        let parsed_sections = sections.clone();
        // Kept before the request takes it: whether the caller named an
        // environment decides whether a `chunk_uri` can be honestly
        // offered, and it is echoed so a recorded answer says which manual
        // it is an answer from.
        let confined = params.environment.clone();
        let request = SearchRequest {
            query: params.query,
            sections,
            headings: params.headings,
            limit: Some(limit),
            environment: params.environment,
        };
        // Whether the semantic half can answer is read from the same locked
        // index that answered, in the same closure, so the mode cannot
        // describe a different moment than the hits do.
        let named_environment = confined.is_some();
        let answered = self
            .index
            .with(move |index| Ok((index.search(&request)?, index.semantic_ready())))
            .await;
        let (hits, semantic_ready) = match answered {
            Ok(pair) => pair,
            Err(error) => return Err(diagnose(&self.index, named_environment, error).await),
        };
        // `None` for the page count: a search against an empty index failed
        // above, so `retrieval: "none"` is not a state this door reaches.
        let retrieval = derive_retrieval(self.index.has_semantic(), semantic_ready, None);
        // An empty hit list has three causes a caller cannot tell apart
        // (§26.6): a filter that excluded the answer, a filter that matches
        // nothing anywhere, and a query with no match. The middle one is
        // separable from the other two, and only here, where there is
        // nothing to report anyway.
        let sections_not_in_index = if hits.is_empty() {
            sections_not_in_index(&self.index, &params.sections, &parsed_sections).await?
        } else {
            Vec::new()
        };
        let may_have_more = hits.len() == limit;
        Ok(Json(SearchOut {
            hits: hits
                .into_iter()
                .map(|hit| SearchHitOut {
                    page_name: hit.page_name,
                    section: hit.section.to_string(),
                    heading: hit.heading,
                    flags: hit.flags,
                    score: hit.score,
                    chunk_uri: confined.is_none().then_some(hit.chunk_uri),
                    snippet: hit.snippet,
                    // The entry id is deliberately not published: it is an
                    // id in no URI and no other tool's argument, so a
                    // caller could do nothing with it but quote it back.
                    // The flags are the handle `lookup_flag` takes.
                    matched_flag: hit.matched_entry.map(|matched| MatchedFlagOut {
                        term: matched.term,
                        flags: matched.flags,
                    }),
                })
                .collect(),
            sections_not_in_index,
            environment: confined,
            limit,
            may_have_more,
            retrieval,
            build: crate::BUILD,
        }))
    }

    /// Read named sections of one page.
    #[tool(
        name = "get_man_section",
        description = "Read a manual page, a heading at a time. With no headings \
                       it returns NAME, SYNOPSIS and the summary plus the list of \
                       headings the page has, so a second call can ask for the one \
                       that matters. Prefer this over reading a whole page."
    )]
    pub async fn get_man_section(
        &self,
        Parameters(params): Parameters<SectionParams>,
    ) -> Result<Json<SectionOut>, Failure> {
        let section = parse_section(params.section.as_ref())?;
        let max_chars = params
            .max_chars
            .unwrap_or(SECTION_CHARS_DEFAULT)
            .clamp(SECTION_CHARS_MIN, SECTION_CHARS_MAX);
        let name = params.name.clone();
        // Kept before the request takes it, so the answer says which manual
        // it is an answer from (§24.5, §26.8).
        let confined = params.environment.clone();
        let asked_headings = params.headings.clone();
        let request = SectionRequest {
            name: params.name,
            section: section.clone(),
            headings: params.headings,
            max_chars: Some(max_chars),
            environment: params.environment,
        };
        let named_environment = confined.is_some();
        let found = match self
            .index
            .with(move |index| index.get_section(&request))
            .await
        {
            Ok(found) => found,
            Err(error) => return Err(diagnose(&self.index, named_environment, error).await),
        };
        let Some(page) = found else {
            // `page_found: false` means the page is not installed here, and
            // a mistyped section had been arriving as exactly that (§26.6).
            // Asked only when there is no page to report, so the common
            // path does not pay for it.
            let unknown = match (params.section.as_ref(), section.as_ref()) {
                (Some(raw), Some(filter)) => {
                    sections_not_in_index(
                        &self.index,
                        std::slice::from_ref(raw),
                        std::slice::from_ref(filter),
                    )
                    .await?
                }
                _ => Vec::new(),
            };
            return Ok(Json(SectionOut::missing(
                name, confined, max_chars, unknown,
            )));
        };
        // A heading the page does not have went nowhere quietly: §26.6
        // measured `headings: ["EXIT STATUS", "NOSUCHHEADING"]` returning
        // the one section with no mention that the second found nothing.
        // Compared against the page's whole heading list rather than
        // against the sections returned, because the budget can stop the
        // loop early and a starved heading is not a missing one —
        // `truncated` is what says that happened.
        let headings_not_found: Vec<String> = asked_headings
            .into_iter()
            .filter(|raw| {
                let canonical = manpage_parser::headings::canonicalize_query(raw);
                !page.available_headings.contains(&canonical)
            })
            .collect();
        let bodies_cut = page.sections.iter().any(|section| section.truncated);
        // The lists share a second budget of the same size. Spent by
        // [`fit_lists`], which the resource path calls too — §38.3 is what
        // happens when only one of the two doors spends it.
        let mut page = page;
        let omitted = fit_lists(&mut page, max_chars);
        Ok(Json(SectionOut {
            page_found: true,
            page_name: page.page_name,
            section: page.section.to_string(),
            summary: page.summary,
            sections: page
                .sections
                .into_iter()
                .map(|text| SectionTextOut {
                    heading: text.heading,
                    body: text.body,
                    truncated: text.truncated,
                    omitted_chars: text.omitted_chars,
                })
                .collect(),
            headings_not_found,
            // A page that was found was found in a section this index holds.
            sections_not_in_index: Vec::new(),
            available_headings: page.available_headings,
            omitted_headings: omitted.available_headings,
            other_sections: page
                .other_sections
                .into_iter()
                .map(|section| section.to_string())
                .collect(),
            omitted_other_sections: omitted.other_sections,
            see_also: page.see_also.into_iter().map(into_ref).collect(),
            omitted_see_also: omitted.see_also,
            max_chars,
            truncated: bodies_cut || omitted.any(),
            environment: confined,
            build: crate::BUILD,
        }))
    }

    /// What one flag of one page does.
    #[tool(
        name = "lookup_flag",
        description = "Look up exactly what a flag does on a given page, e.g. \
                       --strip-components on tar(1). Exact: this never guesses. \
                       When there is no such flag it offers the flags on that \
                       page that resemble it, and for a flag of one or two \
                       characters — too short to compare for resemblance — \
                       the flags that begin with it instead, offered whole \
                       when there are few enough to read. near_by_prefix \
                       says which rule answered and near_found how many it \
                       found, so an empty near with a large near_found means \
                       narrow the flag rather than that nothing matched. A flag family such as -XX can match a \
                       hundred entries, so the response takes the same \
                       max_chars budget get_man_section does and says how many \
                       entries it left out."
    )]
    pub async fn lookup_flag(
        &self,
        Parameters(params): Parameters<FlagParams>,
    ) -> Result<Json<FlagOut>, Failure> {
        let section = parse_section(params.section.as_ref())?;
        let max_chars = params
            .max_chars
            .unwrap_or(SECTION_CHARS_DEFAULT)
            .clamp(SECTION_CHARS_MIN, SECTION_CHARS_MAX);
        let confined = params.environment.clone();
        let request = FlagRequest {
            name: params.name,
            section,
            flag: params.flag,
            environment: params.environment,
        };
        let named_environment = confined.is_some();
        let found = match self
            .index
            .with(move |index| index.lookup_flag(&request))
            .await
        {
            Ok(found) => found,
            Err(error) => return Err(diagnose(&self.index, named_environment, error).await),
        };
        // One budget across both lists. They are mutually exclusive in
        // practice — `near` is offered only when `exact` is empty — so the
        // second call almost always has the whole budget or nothing to
        // spend it on; sharing it rather than granting one each is simply
        // the claim the parameter makes.
        let (exact, spent, exact_cut, exact_omitted) = fit_flags(found.exact, max_chars);
        // No second cap here. `near_flags` already returns at most
        // `NEAR_FLAGS` of them and counts what it found before capping, so
        // the `take(NEAR_MATCHES_MAX)` that used to sit here was the no-op
        // §38.15 spotted — and with `near_found` published it would have
        // been worse than a no-op, since two caps of eight would have made
        // the count mean two different things.
        let (near, _, near_cut, near_omitted) =
            fit_flags(found.near, max_chars.saturating_sub(spent));
        Ok(Json(FlagOut {
            page_found: found.page_found,
            exact,
            near,
            max_chars,
            near_found: found.near_found,
            near_by_prefix: found.near_by_prefix,
            truncated: exact_cut || near_cut,
            omitted_matches: exact_omitted + near_omitted,
            environment: confined,
            build: crate::BUILD,
        }))
    }

    /// The pages one page points at.
    #[tool(
        name = "get_see_also",
        description = "Follow a page's SEE ALSO cross references, with a one-line \
                       summary of each and whether this manual actually has it. \
                       Use this to find the neighbouring page rather than \
                       searching again."
    )]
    pub async fn get_see_also(
        &self,
        Parameters(params): Parameters<SeeAlsoParams>,
    ) -> Result<Json<SeeAlsoOut>, Failure> {
        let section = parse_section(params.section.as_ref())?;
        let name = params.name;
        let environment = params.environment;
        let confined = environment.clone();
        let named_environment = confined.is_some();
        let found = match self
            .index
            .with(move |index| index.see_also(&name, section.as_ref(), environment.as_deref()))
            .await
        {
            Ok(found) => found,
            Err(error) => return Err(diagnose(&self.index, named_environment, error).await),
        };
        Ok(Json(SeeAlsoOut {
            page_found: found.is_some(),
            refs: found
                .map(|refs| refs.into_iter().map(into_ref).collect())
                .unwrap_or_default(),
            environment: confined,
            build: crate::BUILD,
        }))
    }

    /// Bring the index up to date with the disk.
    #[tool(
        name = "reindex_man_pages",
        description = "Re-walk the manual and update the index. Incremental by \
                       default: unchanged files are skipped on their fingerprint. \
                       Scope it to one environment to refresh a registered tree \
                       without walking the host's whole manual."
    )]
    pub async fn reindex_man_pages(
        &self,
        Parameters(params): Parameters<ReindexParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<Json<ReindexOut>, ErrorData> {
        let paths: Vec<std::path::PathBuf> =
            params.paths.iter().map(std::path::PathBuf::from).collect();
        // `register_environment` validates roots this way and this tool
        // validated nothing, which made a typo destructive: a path that is
        // not there is read as "everything previously claimed here is
        // gone", and the walk reports `dropped`/`removed` with `failed: 0`
        // and no error. An empty list still means the host's whole manual,
        // so the loop runs zero times for it.
        //
        // What this does take away: naming a root that has since been
        // deleted, in order to prune its pages. That was never documented
        // and the two routes that are still work — an incremental pass over
        // the surviving parent drops what vanished under it, and
        // `forget_environment` drops a registered tree by name.
        for path in &paths {
            if !path.is_dir() {
                return Err(ErrorData::invalid_params(
                    format!(
                        "{} is not a directory. Naming a path that is not \
                         there would drop everything indexed under it.",
                        path.display()
                    ),
                    None,
                ));
            }
        }
        let reports = params
            .reports
            .unwrap_or(manpage_index::progress::DEFAULT_REPORTS)
            .clamp(REINDEX_REPORTS_MIN, REINDEX_REPORTS_MAX);
        let mut request = ReindexRequest::new().over(paths).reporting(reports);
        if params.force {
            request = request.forced(true);
        }
        if let Some(name) = &params.environment {
            request = request.in_environment(name);
        }

        // Progress goes out only to a caller that asked for it, which the
        // protocol signals by putting a token in the request's `_meta`.
        // Without one there is nothing to address a notification to.
        let token = context.meta.get_progress_token();
        let forwarding = token.map(|token| {
            let (sender, mut receiver) =
                tokio::sync::mpsc::unbounded_channel::<manpage_index::progress::Tick>();
            let peer = context.peer.clone();
            // The forwarder lives on the runtime while the walk runs on the
            // blocking pool, which is the whole point: the server keeps
            // reading its own input and answering pings during a pass that
            // can take minutes.
            let task = tokio::spawn(async move {
                // A `Tick` counts within its phase, and each phase starts
                // again from zero in its own unit — which is right for a
                // Rust caller and wrong for this wire, where the protocol
                // requires `progress` to increase for the life of a token.
                // So the phases are laid end to end here: each one's counts
                // are offset by everything the phases before it reached,
                // and the phase and its own numbers travel in `message`,
                // which is where a reader wants them anyway.
                //
                // The totals are therefore added as they are discovered —
                // a pass does not know its passage count when it starts
                // parsing — so `total` grows at a phase boundary. That is
                // allowed and it is honest; `progress` is the number that
                // may not move backwards, and it does not.
                let mut base = 0f64;
                let mut phase: Option<manpage_index::progress::Phase> = None;
                // The furthest this pass has got, in the laid-out scale.
                let mut reached = 0f64;
                let mut last_sent = f64::NEG_INFINITY;
                while let Some(tick) = receiver.recv().await {
                    if phase != Some(tick.phase) {
                        base = reached;
                        phase = Some(tick.phase);
                    }
                    let value = base + tick.done as f64;
                    reached = reached.max(value);
                    let ceiling = tick.total.map(|total| base + total as f64);
                    // A phase that has begun without finishing anything
                    // carries the count the previous phase ended on. Half a
                    // unit says "begun" without going backwards: more than
                    // the last value sent, and never past the end of the
                    // phase it is reporting, because a progress that
                    // overshot its own total would be worse than one that
                    // repeated itself.
                    let sent = if value <= last_sent {
                        match ceiling {
                            Some(ceiling) => (last_sent + 0.5).min(ceiling),
                            None => last_sent + 0.5,
                        }
                    } else {
                        value
                    };
                    last_sent = sent;

                    let mut notification = ProgressNotificationParam::new(token.clone(), sent)
                        .with_message(match tick.total {
                            Some(total) => format!(
                                "{}: {} of {} {}",
                                tick.phase.label(),
                                tick.done,
                                total,
                                tick.phase.unit()
                            ),
                            // The embed phase before its first batch has no
                            // total to name, and saying so is better than
                            // naming a wrong one.
                            None => format!(
                                "{}: {} {}",
                                tick.phase.label(),
                                tick.done,
                                tick.phase.unit()
                            ),
                        });
                    // Omitted rather than guessed where the phase does not
                    // know it: the protocol reads an absent total as
                    // indeterminate and a present one as fact.
                    if let Some(ceiling) = ceiling {
                        notification = notification.with_total(ceiling);
                    }
                    if peer.notify_progress(notification).await.is_err() {
                        // The client is gone, or does not want these. The
                        // walk carries on either way.
                        break;
                    }
                }
            });
            (sender, task)
        });
        // The one line §49.3 is about. rmcp cancels this token on
        // `notifications/cancelled` and on a dropped connection, it has been
        // on `RequestContext` the whole time, and nothing read it — so a
        // 7,447-second pass held the one mutex this server has whatever the
        // caller did. Cloned rather than borrowed because the closure below
        // runs on the blocking pool and must own what it asks.
        let token = context.ct.clone();
        let report = match forwarding {
            Some((sender, task)) => {
                let cancel = token.clone();
                let result = self
                    .index
                    .with_progress(Progress::to(sender), move |index, report| {
                        let withdrawn = || cancel.is_cancelled();
                        index.reindex(&request, report, &Cancel::when(&withdrawn))
                    })
                    .await;
                // Dropping the sender ends the loop; this waits for the
                // ticks already in flight so the last one cannot arrive
                // after the response it was describing.
                task.await.ok();
                result?
            }
            None => {
                self.index
                    .with(move |index| {
                        let withdrawn = || token.is_cancelled();
                        index.reindex(&request, &mut |_| {}, &Cancel::when(&withdrawn))
                    })
                    .await?
            }
        };
        Ok(Json(ReindexOut {
            indexed: report.indexed,
            updated: report.updated,
            skipped: report.skipped,
            folded: report.folded,
            removed: report.removed,
            dropped: report.dropped,
            failed: report.failed,
            scope: report.scope,
            cancelled: report.cancelled,
            duration_ms: report.duration_ms,
            reports,
        }))
    }

    /// Every manual this index can answer from.
    #[tool(
        name = "list_environments",
        description = "List the manuals this index holds: the host's own trees \
                       (system, Homebrew, each toolchain on the PATH) and any \
                       registered from elsewhere. Every other tool takes one of \
                       these names."
    )]
    pub async fn list_environments(
        &self,
        Parameters(_): Parameters<NoParams>,
    ) -> Result<Json<EnvironmentsOut>, ErrorData> {
        let found = self.index.with(move |index| index.environments()).await?;
        Ok(Json(EnvironmentsOut {
            environments: found.into_iter().map(into_environment).collect(),
        }))
    }

    /// Register a manual tree from somewhere else.
    #[tool(
        name = "register_environment",
        description = "Register a manual tree copied from another machine or \
                       container, so it can be searched beside this host's own \
                       without being confused with it. It claims nothing until \
                       the next reindex walks its roots."
    )]
    pub async fn register_environment(
        &self,
        Parameters(params): Parameters<RegisterParams>,
    ) -> Result<Json<EnvironmentOut>, ErrorData> {
        let name = params.name;
        let roots: Vec<std::path::PathBuf> =
            params.roots.iter().map(std::path::PathBuf::from).collect();
        if roots.is_empty() {
            return Err(ErrorData::invalid_params(
                "an environment needs at least one root".to_string(),
                None,
            ));
        }
        for root in &roots {
            if !root.is_dir() {
                return Err(ErrorData::invalid_params(
                    format!("{} is not a directory", root.display()),
                    None,
                ));
            }
        }
        let registered = name.clone();
        let found = self
            .index
            .with(move |index| {
                // `register_environment` upserts, so a name already taken
                // would be overwritten rather than refused. For a tree
                // registered earlier that is the useful behaviour — it is
                // how you correct its roots. For one of the host's own it
                // is silent damage: the roots would be replaced and
                // `trusted` would flip to false, which is what decides
                // whether a `.so` include may leave the tree (§3.3). So a
                // discovered environment is not writable through here.
                let existing = index
                    .environments()?
                    .into_iter()
                    .find(|env| env.name == name);
                if let Some(env) = &existing
                    && env.origin == manpage_parser::Origin::Discovered
                {
                    // Carried out as a value rather than an index error,
                    // because it is the caller's to fix and the error map
                    // in `index.rs` cannot tell which `Error` variants are.
                    return Ok(Err(format!(
                        "{name} is one of this host's own manuals, discovered \
                         from the manpath, and cannot be replaced by a \
                         registered tree. Choose another name."
                    )));
                }
                index.register_environment(&name, roots)?;
                let all = index.environments()?;
                Ok(Ok(all.into_iter().find(|env| env.name == name)))
            })
            .await?;
        let found = found.map_err(|refused| ErrorData::invalid_params(refused, None))?;
        let Some(env) = found else {
            return Err(ErrorData::internal_error(
                format!("{registered} was registered but cannot be read back"),
                None,
            ));
        };
        Ok(Json(into_environment(env)))
    }

    /// Forget a registered manual tree.
    #[tool(
        name = "forget_environment",
        description = "Forget a registered manual tree. The name stops resolving \
                       at once, and naming the environment was the only way to \
                       reach its pages, so they are unreachable from this call \
                       onwards; the next reindex is when they leave the index. \
                       Re-registering the same roots and reindexing brings them \
                       back."
    )]
    pub async fn forget_environment(
        &self,
        Parameters(params): Parameters<ForgetParams>,
    ) -> Result<Json<ForgetOut>, ErrorData> {
        let name = params.name;
        let forgotten = self
            .index
            .with(move |index| {
                // The same guard `register_environment` carries, for the
                // same reason and in the same words. That tool refuses to
                // overwrite a discovered environment because `trusted`
                // decides whether a `.so` include may leave its tree
                // (§3.3); this one had no guard at all, and forgetting a
                // discovered environment is strictly worse than
                // overwriting it. The name resolves nowhere afterwards, so
                // `search_man`, `get_man_section`, `lookup_flag`,
                // `get_see_also` and the page resource path all fail — on
                // requests that never named an environment — while
                // `man://index/stats` goes on reporting the page count. An
                // incremental reindex does not undo it, because the files
                // are skipped on their fingerprint and the environment's
                // claims are never re-asserted; only a forced pass
                // rebuilds them, which §28.2 timed at about a minute on
                // this host without the embedding model and §3.7.12 puts
                // at two hours with it. §10.5's "an hour", cited here
                // before, was neither.
                //
                // That last sentence is true of a *discovered* manual and
                // only of one, which is worth saying because the guard
                // above is the only reason this comment is about that
                // case. §28.4 measured the registered case and found
                // `force` has no restorative role in it at all —
                // `dropped: 0, removed: 0`, because the incremental pass
                // had already dropped the page — so what brings a
                // forgotten registered tree back is re-registering its
                // roots and an ordinary incremental pass, which is what
                // this tool's description now says.
                let existing = index
                    .environments()?
                    .into_iter()
                    .find(|env| env.name == name);
                if let Some(env) = &existing
                    && env.origin == manpage_parser::Origin::Discovered
                {
                    // Carried out as a value for the reason
                    // `register_environment` gives: it is the caller's to
                    // fix, and the error map in `index.rs` cannot tell
                    // which `Error` variants are.
                    return Ok(Err(format!(
                        "{name} is one of this host's own manuals, discovered \
                         from the manpath, and cannot be forgotten. Only a \
                         registered tree can be."
                    )));
                }
                Ok(Ok(index.forget_environment(&name)?))
            })
            .await?;
        let forgotten = forgotten.map_err(|refused| ErrorData::invalid_params(refused, None))?;
        Ok(Json(ForgetOut {
            forgotten,
            note: if forgotten {
                "forgotten; nothing resolves that name any more, so its pages are \
                 already unreachable, and the next reindex is when they leave the \
                 index"
                    .to_string()
            } else {
                "there was no such environment".to_string()
            },
        }))
    }
}

impl SectionOut {
    /// The answer for a page this manual does not have.
    ///
    /// It carries `environment` and `build` like any other: a caller that
    /// records "not installed" needs to know which manual was asked and
    /// which server answered as much as one that records a body, and more
    /// so, because §26.8 measured a registered tree answering `page_found:
    /// false` for a page that is in it but has not been walked yet.
    fn missing(
        name: String,
        environment: Option<String>,
        max_chars: usize,
        sections_not_in_index: Vec<String>,
    ) -> Self {
        Self {
            page_found: false,
            page_name: name,
            section: String::new(),
            summary: None,
            sections: Vec::new(),
            headings_not_found: Vec::new(),
            sections_not_in_index,
            available_headings: Vec::new(),
            omitted_headings: 0,
            other_sections: Vec::new(),
            omitted_other_sections: 0,
            see_also: Vec::new(),
            omitted_see_also: 0,
            max_chars,
            truncated: false,
            environment,
            build: crate::BUILD,
        }
    }
}

fn into_environment(env: manpage_parser::Environment) -> EnvironmentOut {
    EnvironmentOut {
        name: env.name,
        roots: env
            .roots
            .into_iter()
            .map(|root| root.to_string_lossy().into_owned())
            .collect(),
        extends: env.extends,
        trusted: env.trusted,
        origin: format!("{:?}", env.origin),
    }
}

fn into_ref(reference: ManRefOut) -> ManRefOutJson {
    ManRefOutJson {
        target_name: reference.target_name,
        target_section: reference.target_section.to_string(),
        exists_locally: reference.exists_locally,
        one_line_summary: reference.one_line_summary,
    }
}

fn into_flag(matched: FlagMatch) -> FlagMatchOut {
    FlagMatchOut {
        page_name: matched.page_name,
        section: matched.section.to_string(),
        heading: matched.heading,
        flags: matched.flags,
        term: matched.term,
        body: matched.body,
        // Whole until the budget says otherwise; `fit_flags` is what says
        // otherwise, and it is the only caller.
        truncated: false,
        omitted_chars: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use manpage_index::query::SectionText;
    use manpage_parser::Section;

    /// One budget, three lists, three different numbers of entries dropped.
    ///
    /// [`fit_lists`] had no direct test. Everything that reached it came
    /// through one of the two doors, and both doors go through real pages, so
    /// the only `ListsOmitted` fields either door has ever made non-zero are
    /// `available_headings` and `see_also`. `other_sections` is spent first
    /// of the three and a section name costs one to three characters, so a
    /// real page would need some seventy sections publishing its name before
    /// one entry was dropped. No corpus has that, which is why
    /// `omitted_other_sections` was the one `_meta` key with no assertion
    /// anywhere behind it. (Written before the prefix was renamed, so the
    /// key is named without one: the point is which key, not which spelling.)
    ///
    /// This asserts the wiring rather than a corpus: the three counts are
    /// deliberately 3, 2 and 1, so a field assigned from the wrong local in
    /// the `ListsOmitted` literal fails here instead of being reported to a
    /// client as somebody else's number.
    #[test]
    fn each_list_reports_its_own_omissions() {
        let mut page = SectionResponse {
            page_name: "sprawl".to_string(),
            section: Section::new("1"),
            summary: None,
            sections: vec![SectionText {
                heading: "NAME".to_string(),
                body: "sprawl - a page with more lists than budget".to_string(),
                truncated: false,
                omitted_chars: 0,
            }],
            // Four characters each, so a 10-character budget seats two.
            other_sections: vec![
                Section::new("3abc"),
                Section::new("3abc"),
                Section::new("3abc"),
                Section::new("3abc"),
                Section::new("3abc"),
            ],
            // One character each, against the 2 the first list leaves.
            available_headings: vec![
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
                "d".to_string(),
            ],
            // Two characters, against the 0 the second list leaves.
            see_also: vec![ManRefOut {
                target_name: "x".to_string(),
                target_section: Section::new("1"),
                exists_locally: true,
                one_line_summary: None,
            }],
        };

        let omitted = fit_lists(&mut page, 10);

        assert_eq!(omitted.other_sections, 3, "{omitted:?}");
        assert_eq!(omitted.available_headings, 2, "{omitted:?}");
        assert_eq!(omitted.see_also, 1, "{omitted:?}");
        assert!(omitted.any());

        // And what was kept is the prefix the budget paid for, not a
        // selection: `fit_list` stops at the first entry that does not fit.
        assert_eq!(page.other_sections.len(), 2);
        assert_eq!(page.available_headings.len(), 2);
        assert_eq!(page.see_also.len(), 0);
    }

    /// The first list cannot starve the other two by being spent first.
    ///
    /// The order is §30.5's and the reason is in [`fit_lists`]'s own doc, but
    /// nothing checked that a budget large enough for everything leaves every
    /// list whole — which is the case every assertion about a *cut* leaves
    /// untested, and the case a client sees on nearly every read.
    #[test]
    fn a_budget_that_fits_cuts_nothing() {
        let mut page = SectionResponse {
            page_name: "sprawl".to_string(),
            section: Section::new("1"),
            summary: None,
            sections: Vec::new(),
            other_sections: vec![Section::new("3"), Section::new("8")],
            available_headings: vec!["NAME".to_string(), "SYNOPSIS".to_string()],
            see_also: vec![ManRefOut {
                target_name: "printf".to_string(),
                target_section: Section::new("3"),
                exists_locally: true,
                one_line_summary: Some("formatted output".to_string()),
            }],
        };

        let omitted = fit_lists(&mut page, SECTION_CHARS_MAX);

        assert_eq!(omitted.other_sections, 0, "{omitted:?}");
        assert_eq!(omitted.available_headings, 0, "{omitted:?}");
        assert_eq!(omitted.see_also, 0, "{omitted:?}");
        assert!(!omitted.any());
        assert_eq!(page.other_sections.len(), 2);
        assert_eq!(page.available_headings.len(), 2);
        assert_eq!(page.see_also.len(), 1);
    }
}
