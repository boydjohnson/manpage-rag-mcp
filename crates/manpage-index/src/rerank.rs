//! The reranker boundary: a relevance judgment, and why it is a different
//! quantity from anything else here.
//!
//! The model itself lands with `manpage-embed`, because it cannot be built or
//! benchmarked without weights — the same division [`crate::semantic`] was
//! written under, and for the same reason. What matters here is the shape of
//! the boundary and the contract on the number that crosses it.
//!
//! ## Why this exists, which is not the obvious reason
//!
//! DESIGN.md §18.4 argued for a reranker from recall headroom: the targets
//! this index misses on paraphrase queries sit at semantic ranks 100 to 207,
//! inside a fetched window of 192, so reordering that window could recover
//! about 3 of 9. That is a thin reason to add 87 MiB of weights.
//!
//! §22 is the real reason. Four separate findings want an absolute
//! match-quality signal — a no-match gate, a wrong-filter warning, a fused
//! score that means something across queries — and the cheap answer was
//! that the semantic half already computes one and discards it. Measured, it
//! does not work: over both labelled sets the top cosine of the semantic
//! list is 0.718 on the cases the system answers and 0.720 on the cases it
//! does not. A bi-encoder's top cosine says how close the nearest passage in
//! the corpus is to the query, and on 88,661 passages of technical English
//! something is always about 0.72 away. It measures the corpus, not the
//! answer.
//!
//! A cross-encoder scores `(query, passage)` **jointly**. Its output is a
//! judgment about that pair rather than a distance between two independent
//! embeddings, which is why it is the only quantity in reach that could
//! carry a threshold. Whether it does is a measurement nobody has made yet,
//! and this boundary exists so that it can be made.
//!
//! ## What the contract demands
//!
//! [`Judgment::relevance`] is bounded, absolute and comparable across
//! queries. That is a much stronger promise than
//! [`crate::semantic::SemanticHit::score`] makes — "whatever scale the
//! retriever uses" — and the strength is deliberate: the weak contract is
//! exactly what forced `confidence()` to min-max within a list, which is
//! what §14 measured as making fusion worse and §22 found destroys the only
//! scale the system had. A reranker that cannot answer on an absolute scale
//! should not implement this trait.

use crate::Result;

/// One `(query, passage)` pair, judged.
#[derive(Clone, Debug, PartialEq)]
pub struct Judgment {
    pub chunk_id: String,
    /// Relevance of this passage to the query, in `0.0..=1.0`, higher
    /// better, **comparable across queries**.
    ///
    /// Bounded rather than a raw logit for two reasons. A caller comparing
    /// two queries' answers needs the same scale under both, which is the
    /// whole point (§22.2). And the page prior multiplies this downstream,
    /// so a quantity that could go negative would make a preferred page
    /// rank *below* a disliked one on the same evidence.
    pub relevance: f32,
}

/// A passage offered for judgment: its id, and the text to judge.
///
/// The text carries the heading before the body, because the heading is a
/// strong and almost free relevance cue — `EXAMPLES` against `OPTIONS`
/// against `BUGS` decides a great deal about whether a chunk answers a
/// question, and §18.2 found the plain-language query's nearest chunk inside
/// a page was usually its `EXAMPLES`. A reranker that wants only the body
/// can split on the first newline; one that wants neither should not be a
/// reranker.
#[derive(Clone, Debug, PartialEq)]
pub struct Passage {
    pub chunk_id: String,
    pub text: String,
}

/// How much of a passage is offered for judgment.
///
/// A cross-encoder truncates at a few hundred tokens of its own accord, so
/// this is not the bound that decides what the model sees — it bounds *this*
/// side, where a 25 KB chunk (`tar(1)`'s `OPTIONS`) would otherwise be
/// copied once per candidate and then thrown away. Deliberately generous
/// enough that the model's own truncation is the one that bites, which keeps
/// this from quietly becoming a tuning knob nobody measured.
pub const PASSAGE_CHARS: usize = 2_000;

impl Passage {
    /// Build a passage from a chunk, heading first, clipped to
    /// [`PASSAGE_CHARS`] on a character boundary.
    pub fn clipped(chunk_id: &str, heading: &str, body: &str) -> Self {
        let room = PASSAGE_CHARS.saturating_sub(heading.len() + 1);
        let end = body
            .char_indices()
            .map(|(at, _)| at)
            .chain(std::iter::once(body.len()))
            .take_while(|at| *at <= room)
            .last()
            .unwrap_or(0);
        Self {
            chunk_id: chunk_id.to_string(),
            text: format!("{heading}\n{}", &body[..end]),
        }
    }
}

/// A reranker over the fused candidate window.
pub trait Reranker: Send + Sync {
    /// Judge every passage against the query.
    ///
    /// A reranker may return fewer judgments than it was given passages, and
    /// may return them in any order; the caller matches on `chunk_id` and
    /// leaves an unjudged candidate in its fused position. That is not
    /// politeness — it is what lets a reranker refuse a passage it cannot
    /// encode, such as one that is entirely a table of indent units
    /// (§18.5), without silently dropping it from the answer.
    fn judge(&self, query: &str, passages: &[Passage]) -> Result<Vec<Judgment>>;

    /// How many of the fused candidates this reranker is worth handing.
    ///
    /// Zero means "do not call me", which is what makes [`NoReranking`] free
    /// rather than merely cheap. The number lives with the reranker because
    /// the cost is the reranker's: a cross-encoder pays per pair, and §18.4's
    /// recoverable cases sit as deep as rank 207, so the depth that buys
    /// recall and the depth that costs latency are the same number and it
    /// has to be measured rather than assumed.
    fn window(&self) -> usize {
        0
    }

    /// Whether this reranker can answer at all.
    fn is_ready(&self) -> bool {
        false
    }

    /// Identifier of the reranking model, for `man://index/stats`.
    fn model_id(&self) -> Option<String> {
        None
    }
}

/// The reranker used when there is no model: none at all.
///
/// Not a reranker that returns the input order — one that is never called,
/// because `window()` is zero. A no-op that still fetched passage text and
/// walked the window would make a checkout without weights pay for a feature
/// it does not have.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoReranking;

impl Reranker for NoReranking {
    fn judge(&self, _query: &str, _passages: &[Passage]) -> Result<Vec<Judgment>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_passage_leads_with_its_heading() {
        let passage = Passage::clipped("c1", "OPTIONS", "-v  be verbose");
        assert_eq!(passage.text, "OPTIONS\n-v  be verbose");
    }

    #[test]
    fn a_long_passage_is_clipped_without_splitting_a_character() {
        let body = "\u{e9}".repeat(PASSAGE_CHARS);
        let passage = Passage::clipped("c1", "DESCRIPTION", &body);
        assert!(
            passage.text.len() <= PASSAGE_CHARS,
            "clipped to the bound, got {}",
            passage.text.len()
        );
        assert!(
            passage.text.starts_with("DESCRIPTION\n\u{e9}"),
            "and still valid text, not a split two-byte character"
        );
    }

    #[test]
    fn the_absent_reranker_is_never_called() {
        let none = NoReranking;
        assert_eq!(none.window(), 0, "zero is what makes it free, not cheap");
        assert!(!none.is_ready());
        assert!(none.model_id().is_none());
        assert!(
            none.judge("anything", &[])
                .expect("an empty judgment is not an error")
                .is_empty()
        );
    }
}
