//! The semantic retriever boundary.
//!
//! The vector store itself (`arroy` over LMDB) lands with `manpage-embed`, because
//! it cannot be built or benchmarked without an embedding model. What matters
//! now is the *shape* of the boundary, because it decides the index layout:
//!
//! **A semantic hit resolves to a chunk id.** tar(1)'s `OPTIONS` chunk is 25 KB
//! and names 127 flags, which is far too much text for one vector, so the
//! embedding granularity will be finer than a chunk: one vector per
//! [`manpage_parser::FlagEntry`], plus windowed slices of chunks that have no
//! entries. Those vectors map back to their parent chunk before they are
//! returned here, so fusion compares one id space and a caller never has to
//! know which granularity answered.

use manpage_parser::ManPage;

use crate::Result;

/// One semantic hit: a chunk, and how well it matched.
///
/// `score` is higher-is-better on whatever scale the retriever uses — a
/// negated vector distance is as good as a similarity — because fusion only
/// ever compares it with the other scores from the *same* retriever on the
/// *same* query, after rescaling. See [`crate::rrf::TieBreak::Confidence`].
#[derive(Clone, Debug, PartialEq)]
pub struct SemanticHit {
    pub chunk_id: String,
    pub score: f32,
    /// The flag entry whose vector actually won, when one did.
    ///
    /// A hit resolves to a chunk because that is the id space fusion
    /// compares, and that resolution used to be the end of the passage: a
    /// vector for `cp(1)`'s `-R` entry and a window of the prose around it
    /// arrived here indistinguishable, both of them "cp(1) DESCRIPTION" —
    /// which is where this host's `cp` documents its flags at all. The
    /// id travels beside the chunk rather than in place of it, so fusion
    /// still compares one id space and a caller that wants to know which
    /// flag answered no longer has to guess from the snippet.
    ///
    /// `None` for a window over prose, which belongs to no entry, and for a
    /// store written before this field existed.
    pub entry_id: Option<String>,
}

/// How much of the true nearest-neighbour window the approximate search
/// actually returns.
///
/// An approximate index has a recall, and until this existed nothing but the
/// labelled set could see it. §3.7.12 measured 84.9% on one forest and
/// concluded the missing 15% cost nothing; §10.5 then grew the corpus by 4%,
/// the trees were rebuilt, and three labelled answers fell into that 15%.
/// The deficiency had not changed — only which chunks it happened to hold —
/// and a server with no labelled set of its own had no way to notice.
///
/// So this is a self-check, not an evaluation. It says how well the trees
/// index the vectors that are in them; it says nothing about whether those
/// vectors answer anyone's question.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecallCheck {
    /// How many probes were run.
    pub probes: usize,
    /// How many neighbours each probe asked for.
    pub window: usize,
    /// Mean fraction of the exact window the approximate search returned.
    pub mean: f32,
    /// The worst single probe. A healthy mean hides a forest that fails
    /// badly on one region of the space, and §3.7.12's worst query was
    /// 35.9% against a mean of 84.9%, so the two are reported together.
    pub worst: f32,
}

/// A ranked semantic retriever over chunks.
///
/// The write half is part of the trait rather than a separate interface
/// because [`crate::ManIndex::reindex`] already owns the hard parts —
/// deciding what changed, batching the writes, reporting progress — and
/// a second traversal of 24,000 pages to feed a vector store would be a
/// second place for the two indexes to disagree about what is in them.
///
/// Every write method defaults to doing nothing, so a lexical-only index
/// needs no vector store and pays nothing for the possibility of one.
/// What a query is allowed to see.
///
/// Every axis here has to reach the retriever, and the reason is DESIGN.md
/// §12.4: before this existed, `sections` and `headings` were read in one
/// place each inside the lexical retriever and nowhere else. The semantic
/// half was asked for its own global best, those hits won fusion, and
/// `sections: ["2","3"]` came back six-for-six in section 1. Narrowing a
/// prose query made it *worse*, because the filter shrank the only list it
/// reached while the list that decided the answer went unconfined.
///
/// It is one struct rather than three arguments so that adding an axis is a
/// change every retriever has to look at, and it is passed by reference into
/// [`SemanticIndex::search`] rather than offered as an optional second
/// method, so no implementation can ignore an axis by simply not overriding
/// anything. A retriever that cannot confine itself on some axis must say
/// so; it must not silently answer a wider question.
#[derive(Clone, Copy, Debug, Default)]
pub struct Confinement<'a> {
    /// Which resolution to answer in. `None` searches everything, which is
    /// what the recall diagnostics want.
    pub environment: Option<&'a str>,
    /// Exact section names, already expanded from whatever the caller wrote:
    /// a bare `3` has become every section in group 3 that this host has.
    /// Empty means every section.
    pub sections: &'a [String],
    /// Canonical headings, already resolved through
    /// `manpage_parser::headings::canonicalize_query`, so `exit codes` arrives
    /// as `EXIT STATUS` and a retriever can compare them by equality.
    /// Empty means every heading.
    pub headings: &'a [String],
}

impl<'a> Confinement<'a> {
    /// Confined to an environment and nothing else.
    pub fn in_environment(environment: Option<&'a str>) -> Self {
        Self {
            environment,
            sections: &[],
            headings: &[],
        }
    }

    pub fn with_sections(mut self, sections: &'a [String]) -> Self {
        self.sections = sections;
        self
    }

    pub fn with_headings(mut self, headings: &'a [String]) -> Self {
        self.headings = headings;
        self
    }

    /// Whether anything but the environment narrows this query.
    ///
    /// A retriever that confines only by environment can use this to tell a
    /// query it answers correctly from one it would answer too widely.
    pub fn is_faceted(&self) -> bool {
        !self.sections.is_empty() || !self.headings.is_empty()
    }
}

pub trait SemanticIndex: Send + Sync {
    /// Hits for `query`, best first, at most `limit`, within `confine`.
    ///
    /// The confinement has to happen *here* rather than by filtering the
    /// result, and DESIGN.md §10.5 has the measurement that says so: an
    /// approximate retriever returns its own top-N, so a chunk the caller
    /// cannot see consumes a slot before anything downstream exists to
    /// remove it. Two copies of one page sit at nearly the same distance
    /// from a query and fill that top-N together.
    ///
    /// §12.4 is the same argument arriving a second time, and it is why
    /// [`Confinement`] carries sections and headings too. Filtering those
    /// afterwards cannot work even in principle: `flock(2)` sits at semantic
    /// rank 76 for "make sure only one process touches a file at a time", so
    /// a window filtered down to section 2 would have to be 76 deep before
    /// it held the answer at all, where a window confined to section 2
    /// holds it first.
    fn search(
        &self,
        query: &str,
        limit: usize,
        confine: &Confinement<'_>,
    ) -> Result<Vec<SemanticHit>>;

    /// Record which chunks an environment can reach.
    ///
    /// Called once per environment at the end of a reindex, with the whole
    /// set rather than a delta: an environment's reach changes when any
    /// page's claims change, and recomputing it is a single query where
    /// tracking it incrementally would be a second place for the two halves
    /// of the index to disagree.
    fn set_environment(&mut self, name: &str, chunk_ids: &[String]) -> Result<()> {
        let _ = (name, chunk_ids);
        Ok(())
    }

    /// Forget an environment's candidate set.
    fn forget_environment(&mut self, name: &str) -> Result<()> {
        let _ = name;
        Ok(())
    }

    /// Record which chunks carry each section and each heading.
    ///
    /// Called once at the end of a reindex with the whole corpus, in the
    /// same place and for the same reason as [`Self::set_environment`]: a
    /// retriever that buffers has assigned its passages nothing to be named
    /// by until it flushes, and the axes are cheap to recompute whole where
    /// tracking them incrementally would be a second place for the two
    /// halves of the index to disagree.
    ///
    /// Both arguments are `(value, chunk ids)`, the values being exact
    /// section names and canonical headings — the same spellings
    /// [`Confinement`] carries, so a retriever can match them by equality.
    ///
    /// The default does nothing, which is honest for a retriever that does
    /// not confine itself on these axes; it is [`Confinement::is_faceted`]
    /// that such a retriever must then answer for.
    fn set_facets(
        &mut self,
        sections: &[(String, Vec<String>)],
        headings: &[(String, Vec<String>)],
    ) -> Result<()> {
        let _ = (sections, headings);
        Ok(())
    }

    /// Measure the approximate search against an exact one.
    ///
    /// Called at the end of a reindex that changed something, so a forest
    /// that splits this corpus badly is reported rather than discovered
    /// later by a labelled set the server does not have. `None` from a
    /// retriever that cannot answer it, including one with nothing indexed.
    ///
    /// The cost is one pass over every vector, so it is priced for once per
    /// reindex and nowhere near a query path.
    fn recall_check(&self, probes: usize, window: usize) -> Result<Option<RecallCheck>> {
        let _ = (probes, window);
        Ok(None)
    }

    /// Embed and store the passages of `pages`.
    ///
    /// Called once per batch of a reindex, after that batch's metadata is
    /// committed, so a store that buffers can flush on its own schedule.
    ///
    /// `embedded` is how this reports its progress, and it is the reason
    /// the signature changed: embedding is where a pass spends its time —
    /// 124 of the 124.6 seconds measured in [`crate::progress`] — and
    /// before this it was the one phase that reported nothing.
    ///
    /// Its two arguments are the passages finished since the last call and
    /// the passages this call still has to do. The first is a delta rather
    /// than a running total because the pass keeps the total, and so
    /// decides which calls become reports; an implementation never has to
    /// know how often a caller wants to hear from it. The second is the
    /// one thing the pass genuinely cannot work out for itself: a page's
    /// passages are produced from the page, so only the retriever holding
    /// them knows how many there are. Reporting it is what lets a tick
    /// state a total instead of extrapolating one.
    ///
    /// A retriever that buffers rather than embeds reports nothing here and
    /// reports it in [`Self::flush_pending`] instead.
    fn index_pages(
        &mut self,
        pages: &[ManPage],
        embedded: &mut dyn FnMut(usize, usize),
    ) -> Result<()> {
        let _ = (pages, embedded);
        Ok(())
    }

    /// Embed whatever is still buffered.
    ///
    /// Split out of [`Self::commit`] so the two halves of what a buffering
    /// store does at the end of a pass can be told apart from outside: this
    /// one is passages and is reported as they are embedded, and
    /// [`Self::commit`] is the tree build, which is one step over every
    /// vector at once and cannot be observed part-done. Before they were
    /// split, a small pass embedded *everything* inside `commit` — after
    /// the pass had already reported itself finished.
    ///
    /// Idempotent, and calling it is never required: [`Self::commit`] must
    /// still flush anything left, so a caller that skips this loses the
    /// reporting and nothing else.
    fn flush_pending(&mut self, embedded: &mut dyn FnMut(usize, usize)) -> Result<()> {
        let _ = embedded;
        Ok(())
    }

    /// Forget every vector belonging to these chunks.
    ///
    /// Called with the chunks of changed and deleted pages, the same list the
    /// lexical index deletes, so the two cannot drift.
    fn forget_chunks(&mut self, chunk_ids: &[String]) -> Result<()> {
        let _ = chunk_ids;
        Ok(())
    }

    /// Make writes searchable.
    ///
    /// Separate from [`Self::index_pages`] because for an approximate index
    /// this is where the real cost is: arroy builds its trees here, over
    /// every vector at once, and doing that per batch would rebuild them
    /// hundreds of times.
    ///
    /// Must also embed anything still buffered, so that a caller which
    /// never calls [`Self::flush_pending`] still ends up with every
    /// passage in the index.
    fn commit(&mut self) -> Result<()> {
        Ok(())
    }

    /// How many vectors are stored, for `man://index/stats`.
    fn len(&self) -> u64 {
        0
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Identifier of the embedding model, for `man://index/stats`.
    fn model_id(&self) -> Option<String> {
        None
    }

    /// Whether this retriever can answer. A built index with no embeddings yet
    /// is a normal state, not an error.
    fn is_ready(&self) -> bool {
        false
    }
}

/// The retriever used until `manpage-embed` exists: lexical search alone.
///
/// Fusing one list is the identity, so every query path is already exercised
/// and nothing has to change when the real retriever arrives.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoSemantics;

impl SemanticIndex for NoSemantics {
    /// Empty whatever the confinement, which is the one answer that cannot
    /// be too wide.
    fn search(
        &self,
        _query: &str,
        _limit: usize,
        _confine: &Confinement<'_>,
    ) -> Result<Vec<SemanticHit>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_environment_alone_is_not_a_facet() {
        assert!(!Confinement::in_environment(Some("host")).is_faceted());
        let sections = vec!["2".to_string()];
        assert!(
            Confinement::in_environment(Some("host"))
                .with_sections(&sections)
                .is_faceted(),
            "a section filter has to be visible to a retriever that cannot \
             honour it"
        );
        let headings = vec!["OPTIONS".to_string()];
        assert!(Confinement::default().with_headings(&headings).is_faceted());
    }

    #[test]
    fn the_placeholder_retriever_returns_nothing_and_is_not_ready() {
        let semantic = NoSemantics;
        let confine = Confinement::in_environment(None);
        assert!(
            semantic
                .search("anything", 10, &confine)
                .unwrap()
                .is_empty()
        );
        assert!(!semantic.is_ready());
        assert!(semantic.model_id().is_none());
    }
}
