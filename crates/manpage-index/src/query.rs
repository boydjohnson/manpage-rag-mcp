//! The typed requests and responses the MCP tools map onto.
//!
//! Every response that can be large carries an explicit truncation flag, so an
//! agent is never left guessing whether it saw the whole thing.

use std::str::FromStr;

use manpage_parser::Section;
use serde::{Deserialize, Serialize};

/// Default number of search hits. Small on purpose: an agent that needs more
/// can ask, and one that is handed 20 chunks of prose stops reasoning.
pub const DEFAULT_SEARCH_LIMIT: usize = 6;
pub const MAX_SEARCH_LIMIT: usize = 20;
/// Default cap on returned section text.
pub const DEFAULT_MAX_CHARS: usize = 8_000;

/// A caller's section filter.
///
/// A bare number is a *group*: `3` matches `3`, `3pm` and `3tcl`, which is
/// what someone asking for "library calls" means. A qualified section is
/// exact: `3pm` matches only perl pages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SectionFilter {
    Group(u8),
    Exact(Section),
}

impl SectionFilter {
    pub fn matches(&self, section: &Section) -> bool {
        match self {
            Self::Group(group) => section.matches_group(*group),
            Self::Exact(exact) => section == exact,
        }
    }
}

impl FromStr for SectionFilter {
    type Err = std::num::ParseIntError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
            return Ok(Self::Group(trimmed.parse()?));
        }
        Ok(Self::Exact(Section::new(trimmed)))
    }
}

impl From<u8> for SectionFilter {
    fn from(group: u8) -> Self {
        Self::Group(group)
    }
}

/// `search_man`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SearchRequest {
    /// Natural-language intent, or a command or flag token.
    pub query: String,
    #[serde(default)]
    pub sections: Vec<SectionFilter>,
    /// Canonical headings, tolerant of spelling: `exit codes` finds
    /// `EXIT STATUS`.
    #[serde(default)]
    pub headings: Vec<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Which resolution to answer in. Omitted means the host's own manual,
    /// every root on its manpath — which is what a caller that has never
    /// heard of environments gets, and what it would have got before they
    /// existed.
    #[serde(default)]
    pub environment: Option<String>,
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Default::default()
        }
    }

    /// Answer in a named environment rather than the host's own manual.
    pub fn in_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    pub fn in_sections(mut self, sections: impl IntoIterator<Item = SectionFilter>) -> Self {
        self.sections = sections.into_iter().collect();
        self
    }

    pub fn in_headings<S: Into<String>>(mut self, headings: impl IntoIterator<Item = S>) -> Self {
        self.headings = headings.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Clamped so a caller cannot ask for an unbounded response.
    pub fn effective_limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT)
    }
}

/// One compact search hit. Deliberately small: the agent follows `chunk_uri`
/// or calls `get_man_section` when it wants the prose.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub chunk_id: String,
    pub chunk_uri: String,
    pub page_name: String,
    pub section: Section,
    pub heading: String,
    /// Flags named in this chunk, capped for response size.
    pub flags: Vec<String>,
    pub score: f32,
    pub snippet: String,
    /// Which flag entry inside the chunk the retrievers matched, when they
    /// matched one.
    ///
    /// Both halves of this index work at a finer granularity than the hit
    /// they return: `manpage-embed` embeds one vector per flag entry and the
    /// lexical index writes one document per entry, each resolving to the
    /// parent chunk so that fusion compares one id space (DESIGN.md §8.1,
    /// §3.7.8). The chunk is still the hit; this says which entry won it,
    /// which until §52 was known inside both retrievers and thrown away at
    /// the boundary — the discard §49.4 costed, of which this is the half
    /// it called separable.
    ///
    /// `None` when the chunk itself matched rather than one of its entries
    /// — a `DESCRIPTION` window, a page-name match, a chunk with no entries
    /// at all — and on an index written before the field existed, which
    /// answers as it always did.
    pub matched_entry: Option<MatchedEntry>,
}

/// The flag entry a [`SearchHit`] was won by.
///
/// Deliberately not a [`FlagMatch`]: that carries the entry's whole body,
/// and a search hit is "deliberately small" by the same reasoning that
/// keeps prose out of the rest of it. The term is what names the flag; the
/// body is a `lookup_flag` or a section read away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MatchedEntry {
    pub entry_id: String,
    /// The term line as the page wrote it, e.g. `-R, -r`.
    pub term: String,
    /// Every flag spelling this entry documents.
    pub flags: Vec<String>,
}

/// `get_man_section`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SectionRequest {
    pub name: String,
    /// Omitted means "pick the most relevant section", with the available
    /// sections reported alongside.
    #[serde(default)]
    pub section: Option<SectionFilter>,
    /// Empty means `NAME` + `SYNOPSIS` rather than an unbounded dump.
    #[serde(default)]
    pub headings: Vec<String>,
    #[serde(default)]
    pub max_chars: Option<usize>,
    /// Which resolution to answer in. Omitted means the host's own manual,
    /// every root on its manpath — which is what a caller that has never
    /// heard of environments gets, and what it would have got before they
    /// existed.
    #[serde(default)]
    pub environment: Option<String>,
}

impl SectionRequest {
    /// Answer in a named environment rather than the host's own manual.
    pub fn in_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    pub fn effective_max_chars(&self) -> usize {
        self.max_chars
            .unwrap_or(DEFAULT_MAX_CHARS)
            .clamp(200, 64_000)
    }

    /// Headings to return when the caller named none.
    pub fn default_headings() -> &'static [&'static str] {
        &["NAME", "SYNOPSIS"]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SectionText {
    pub heading: String,
    pub body: String,
    /// Set when `body` was cut to fit `max_chars`.
    pub truncated: bool,
    /// Characters omitted, so the agent can judge whether to ask for more.
    pub omitted_chars: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SectionResponse {
    pub page_name: String,
    pub section: Section,
    pub summary: Option<String>,
    pub sections: Vec<SectionText>,
    /// Every heading on the page, so a follow-up call can be precise.
    pub available_headings: Vec<String>,
    /// Other sections carrying the same page name, e.g. `printf(1)` and
    /// `printf(3)`.
    pub other_sections: Vec<Section>,
    pub see_also: Vec<ManRefOut>,
}

/// `lookup_flag`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FlagRequest {
    pub name: String,
    #[serde(default)]
    pub section: Option<SectionFilter>,
    pub flag: String,
    /// Which resolution to answer in. Omitted means the host's own manual,
    /// every root on its manpath — which is what a caller that has never
    /// heard of environments gets, and what it would have got before they
    /// existed.
    #[serde(default)]
    pub environment: Option<String>,
}

impl FlagRequest {
    /// Answer in a named environment rather than the host's own manual.
    pub fn in_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }
    pub fn new(name: impl Into<String>, flag: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            section: None,
            flag: flag.into(),
            environment: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlagMatch {
    pub entry_id: String,
    pub page_name: String,
    pub section: Section,
    pub heading: String,
    /// Every spelling this entry documents.
    pub flags: Vec<String>,
    pub term: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FlagResponse {
    /// Entries documenting the requested flag exactly.
    pub exact: Vec<FlagMatch>,
    /// Offered only when `exact` is empty: flags on the same page that look
    /// close to what was asked for.
    pub near: Vec<FlagMatch>,
    /// Candidates the near search found, before the list was capped.
    ///
    /// DESIGN.md §43. `near` is at most eight entries, and until this field
    /// existed a caller could not tell eight of eight from eight of 828 —
    /// which is what `-f` on `g++-16` is.
    pub near_found: usize,
    /// Whether `near` holds flags that *begin with* what was asked for
    /// rather than flags that resemble it.
    ///
    /// True only for a query of one or two bare characters, which neither
    /// resemblance rule can act on (§38.9). The distinction matters to a
    /// caller: a prefix list is a menu to choose from, where a resemblance
    /// list is a correction to accept.
    pub near_by_prefix: bool,
    /// Set when the page exists but documents no such flag, which is a
    /// different answer from "no such page".
    pub page_found: bool,
}

/// What [`crate::meta::Meta::near_flags`] found.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NearFlags {
    pub matches: Vec<FlagMatch>,
    /// Candidates before the cap. See [`FlagResponse::near_found`].
    pub found: usize,
    /// See [`FlagResponse::near_by_prefix`].
    pub by_prefix: bool,
}

/// `get_see_also`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManRefOut {
    pub target_name: String,
    pub target_section: Section,
    /// Whether the target is indexed on this host.
    pub exists_locally: bool,
    /// The target's one-line summary, when it has one. About one page in eight
    /// genuinely has none.
    pub one_line_summary: Option<String>,
}

/// `man://index/stats`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct IndexStats {
    pub pages: usize,
    pub chunks: usize,
    pub flag_entries: usize,
    pub see_also_edges: usize,
    /// The approximate retriever's own recall, as last measured by a
    /// reindex. An approximate index that never reports this degrades
    /// silently, which DESIGN.md §10.5 is the account of.
    pub semantic_recall: Option<crate::semantic::RecallCheck>,
    /// Environments resolved against this index.
    pub environments: usize,
    /// `(environment, name, section)` rows: every name that reaches a page,
    /// counted once per environment that can reach it.
    pub claims: usize,
    /// Whether the lexical half confines a query to its environment itself,
    /// rather than being filtered afterwards.
    ///
    /// The one difference between a rebuilt index and one carried over that
    /// nothing else reports: an index written before the `environments`
    /// field existed cannot be labelled in place, answers correctly all the
    /// same, and pays the over-fetch for it. Worth being able to ask.
    pub confines_lexically: bool,
    /// Page count per section, highest first.
    pub per_section: Vec<(String, usize)>,
    pub embedding_model: Option<String>,
    /// Vectors the semantic half holds, or `None` when there is no semantic
    /// half to hold any.
    ///
    /// Reported because its absence is what let DESIGN.md §35 happen: a
    /// forced pass doubled this number for months and no response said the
    /// number existed. `pages` and `chunks` were both published and both
    /// stayed correct, which is exactly why neither could show it.
    pub vectors: Option<u64>,
    /// The reranking model, where one is attached. Absent means the fused
    /// order is the final order — which is the honest thing to publish,
    /// because a caller comparing two sessions' scores has no other way to
    /// tell whether the numbers came from the same stage of the pipeline.
    pub rerank_model: Option<String>,
    /// Seconds since the Unix epoch.
    pub updated_at: Option<i64>,
}

/// `reindex_man_pages`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReindexRequest {
    /// Manual roots to index, overriding the host's `manpath`. Empty means
    /// discover it.
    #[serde(default)]
    pub roots: Vec<std::path::PathBuf>,
    /// Reindex a file whose size and mtime are unchanged.
    #[serde(default)]
    pub force: bool,
    /// Index one environment rather than every root there is.
    ///
    /// The case this exists for is a tree registered a moment ago: walking
    /// 34,000 files across twenty roots to find the 900 that just arrived is
    /// most of an hour spent proving nothing changed. Scoped, the pass walks
    /// that environment's own search path — its roots plus what it extends,
    /// because the resolution needs the roots it inherits to be shadowed
    /// correctly — and leaves every page outside it alone, claims included.
    ///
    /// Omitted means every root on the manpath plus every registered
    /// environment's, which is the only pass that can reconcile the whole
    /// corpus and the only one that may turn the lexical environment clause
    /// on (DESIGN.md §10.5).
    #[serde(default)]
    pub environment: Option<String>,
    /// How many progress reports this pass should make, per phase.
    ///
    /// Zero means [`crate::progress::DEFAULT_REPORTS`], which is what a
    /// caller who has not thought about it wants and what `Default` gives.
    /// The number is per phase rather than per pass because the phases are
    /// not comparable: see [`crate::progress::Phase`].
    #[serde(default)]
    pub reports: usize,
}

impl ReindexRequest {
    pub fn new() -> Self {
        Self::default()
    }

    /// Index these roots instead of the host's `manpath`.
    pub fn over(mut self, roots: Vec<std::path::PathBuf>) -> Self {
        self.roots = roots;
        self
    }

    pub fn forced(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// Confine the pass to one environment's search path.
    pub fn in_environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    /// Make about `reports` progress reports per phase.
    pub fn reporting(mut self, reports: usize) -> Self {
        self.reports = reports;
        self
    }

    /// The report target, resolved: zero means the default.
    pub fn report_target(&self) -> usize {
        if self.reports == 0 {
            crate::progress::DEFAULT_REPORTS
        } else {
            self.reports
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReindexReport {
    pub indexed: usize,
    pub updated: usize,
    pub skipped: usize,
    /// Files that are no longer on disk, whose fingerprints were dropped.
    ///
    /// Files, not pages, and the two differ whenever a page is duplicated:
    /// deleting one copy of a page that two roots supply removes a file and
    /// no page at all. [`Self::dropped`] is the other number.
    pub removed: usize,
    /// Pages no file on disk holds any more.
    ///
    /// The whole of page removal, since a page is keyed by its content: it
    /// goes when the last file holding those bytes does, whether that file
    /// was deleted or rewritten into something else. Counted separately from
    /// [`Self::removed`] because a pass can easily do one and not the other
    /// — rewriting a page that only one root supplies drops a page and
    /// removes no file, and deleting a duplicate removes a file and drops no
    /// page.
    pub dropped: usize,
    /// Files a higher-precedence manual root already supplied that
    /// `(name, section)` for, as the host's own environment resolves it.
    /// Eight copies of `node(1)` are eight toolchains on the `MANPATH` —
    /// reported here, and no longer discarded: each belongs to its own
    /// environment (DESIGN.md §10.5).
    pub shadowed: usize,
    /// Extra names indexed pages answer to, beyond their canonical one.
    /// `man ssh` and `man slogin` are one page and two names, not two pages:
    /// section 3 alone publishes `strcasecmp.3` under four.
    pub aliases: usize,
    pub failed: usize,
    /// Pages whose text this index already held, so only their claims were
    /// written.
    ///
    /// An outcome of its own, counted instead of `indexed` or `updated` and
    /// not alongside them. Two ways to reach it, one write either way:
    /// the page was found under *another* path, byte for byte, so a second
    /// copy of it was not indexed — a registered tree copied from a similar
    /// host is mostly this; or it was found under *this* path with only the
    /// set of names claiming it having moved, so its chunks and vectors,
    /// which are hashes of text that did not change, were left alone rather
    /// than recomputed to the same values.
    pub folded: usize,
    /// The environment this pass was confined to, if any.
    pub scope: Option<String>,
    /// Whether the caller withdrew before the pass had walked everything.
    ///
    /// A `true` here is not a failure and the counts beside it are true: the
    /// pages it names are indexed, their vectors are in the trees, and the
    /// pass finished the way any pass finishes. What it means is that the
    /// pages it did *not* reach have no fingerprint written, so the next
    /// pass picks them up — which is what every pass after the first one
    /// does anyway. `manpage_index::cancel` is the argument; DESIGN.md §51 is
    /// the measurement.
    ///
    /// Reported rather than returned as an error because an error would
    /// throw away counts that are correct, and §19's rule cuts the other
    /// way here: a pass that did less and says so is not a silently widened
    /// answer.
    pub cancelled: bool,
    /// How much of the true nearest-neighbour window the approximate search
    /// returns, measured after the trees were built. `None` when nothing
    /// changed — the trees were not rebuilt, so neither was the answer — or
    /// when there is no semantic retriever to ask.
    pub semantic_recall: Option<crate::semantic::RecallCheck>,
    pub duration_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_numbers_are_groups_and_qualified_sections_are_exact() {
        let group: SectionFilter = "3".parse().unwrap();
        assert_eq!(group, SectionFilter::Group(3));
        assert!(group.matches(&Section::new("3")));
        assert!(group.matches(&Section::new("3pm")));
        assert!(!group.matches(&Section::new("1")));

        let exact: SectionFilter = "3pm".parse().unwrap();
        assert!(exact.matches(&Section::new("3pm")));
        assert!(
            !exact.matches(&Section::new("3")),
            "a qualified filter must not widen to the whole group"
        );
    }

    #[test]
    fn alphabetic_sections_parse_as_exact() {
        let tcl: SectionFilter = "n".parse().unwrap();
        assert_eq!(tcl, SectionFilter::Exact(Section::new("n")));
        assert!(tcl.matches(&Section::new("n")));
    }

    #[test]
    fn limits_are_clamped() {
        assert_eq!(
            SearchRequest::new("x").effective_limit(),
            DEFAULT_SEARCH_LIMIT
        );
        assert_eq!(SearchRequest::new("x").with_limit(0).effective_limit(), 1);
        assert_eq!(
            SearchRequest::new("x").with_limit(9_999).effective_limit(),
            MAX_SEARCH_LIMIT
        );
    }

    #[test]
    fn max_chars_is_clamped() {
        assert_eq!(
            SectionRequest::new("tar").effective_max_chars(),
            DEFAULT_MAX_CHARS
        );
        let mut request = SectionRequest::new("tar");
        request.max_chars = Some(1);
        assert_eq!(request.effective_max_chars(), 200);
        request.max_chars = Some(10_000_000);
        assert_eq!(request.effective_max_chars(), 64_000);
    }
}
