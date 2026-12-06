//! Reciprocal Rank Fusion.
//!
//! BM25 scores and cosine similarities are not comparable — they have
//! different scales and different distributions per query — so the two result
//! lists are fused by *rank*, not by score. Each list contributes
//! `weight / (k + rank)` to a document, and the sums are sorted.
//!
//! `k` damps the top of each list: with `k = 60`, rank 1 contributes 0.0164
//! and rank 2 contributes 0.0161, so a document both retrievers like beats one
//! that only the stronger retriever ranked first.
//!
//! # Rank arithmetic ties, and what that costs
//!
//! Two lists of equal weight make `weight / (k + rank)` the *same number* for
//! rank `r` in either list. On this corpus the lists barely overlap — 170,192
//! chunks, 24 candidates fetched from each — so most candidates are found by
//! exactly one retriever, and every one of those collides with whatever the
//! other retriever put at the same rank. §3.7.3 measured the result: six hits
//! holding four distinct scores, and four labelled cases moving on nothing
//! but a change of chunk id.
//!
//! There are only three places to break such a tie:
//!
//! - **The id**, which is stable and arbitrary. [`TieBreak::Id`].
//! - **Each retriever's own confidence**, rescaled within the query.
//!   [`TieBreak::Confidence`]. This cannot separate the two lists' *best*
//!   hits, since rescaling makes both 1.0, but it orders everything below.
//! - **The weights**, which is the only thing that removes the collision
//!   rather than arbitrating it: at unequal weights `w_l / (k + i)` and
//!   `w_s / (k + j)` essentially never coincide for small integers.
//!
//! So the weights are not only a relevance knob, they decide whether there is
//! a tie to break at all; and the gap between two runs that differ only in
//! which list wins ties is a direct measure of how much of the ranking is
//! being decided by neither retriever.

/// The constant from the original RRF paper, and the usual default.
pub const DEFAULT_K: f32 = 60.0;

/// How to order candidates whose fused scores are equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TieBreak {
    /// The chunk id. Stable across calls — a search that reshuffles
    /// equal-scoring hits between calls is no use to an agent comparing
    /// answers — and otherwise meaningless, since the id is a hash.
    Id,
    /// Each list's own score, rescaled to `[0, 1]` against that list's best
    /// and worst candidate *for this query*, summed with the list weights,
    /// and the id after that.
    ///
    /// The rescaling is per query and per list, so this is not a quality
    /// signal that can be compared between queries, and it deliberately is
    /// not fusing by score: it only orders candidates the rank arithmetic
    /// already declared equal. Its blind spot is the pair that matters most,
    /// each list's rank 1, which rescales to 1.0 on both sides.
    ///
    /// **Measured and not chosen.** On the labelled set it moved MRR@6 by
    /// -0.001 and no case at all (DESIGN.md §3.7.4): the ties that matter
    /// are mostly between candidates near the top of their own list, where
    /// the rescaled confidences are close to equal, so the blind spot above
    /// is most of the population. It is kept because `--sweep` is how that
    /// gets re-asked on another corpus, not because it helps on this one.
    Confidence,
}

/// One ranked input list, best first.
pub struct RankedList<'a> {
    pub ids: &'a [String],
    /// The retriever's own score per id, in the same order, higher better.
    ///
    /// Only ever used to break ties, and only after rescaling within this
    /// list, so the scale is the retriever's business — BM25 and a negated
    /// vector distance are both fine, and neither is compared with the other
    /// directly.
    pub scores: Option<&'a [f32]>,
    pub weight: f32,
}

impl<'a> RankedList<'a> {
    pub fn new(ids: &'a [String]) -> Self {
        Self {
            ids,
            scores: None,
            weight: 1.0,
        }
    }

    pub fn weighted(ids: &'a [String], weight: f32) -> Self {
        Self {
            ids,
            scores: None,
            weight,
        }
    }

    /// Attach the retriever's scores, which must be one per id.
    ///
    /// A mismatched length drops them rather than panicking: a tie-break is
    /// an improvement to the ordering, not a reason to fail a search.
    pub fn with_scores(mut self, scores: &'a [f32]) -> Self {
        debug_assert_eq!(
            scores.len(),
            self.ids.len(),
            "one score per id, in the same order"
        );
        if scores.len() == self.ids.len() {
            self.scores = Some(scores);
        }
        self
    }

    /// This list's scores rescaled to `[0, 1]`, best 1.0.
    ///
    /// A list whose scores are all equal — or which has one entry — is all
    /// 1.0: it has no opinion about its own candidates, so it should not
    /// push any of them down.
    fn confidence(&self) -> Option<Vec<f32>> {
        let scores = self.scores?;
        let best = scores.iter().copied().fold(f32::MIN, f32::max);
        let worst = scores.iter().copied().fold(f32::MAX, f32::min);
        let span = best - worst;
        Some(
            scores
                .iter()
                .map(|score| {
                    if span > 0.0 {
                        (score - worst) / span
                    } else {
                        1.0
                    }
                })
                .collect(),
        )
    }
}

/// Everything that decides the fused order.
#[derive(Clone, Copy, Debug)]
pub struct Fusion {
    pub k: f32,
    pub lexical_weight: f32,
    pub semantic_weight: f32,
    pub tie_break: TieBreak,
    /// How many times the caller's limit each retriever contributes.
    ///
    /// Fusing only as many hits as the caller asked for would let a chunk
    /// both retrievers rank seventh lose to one a single retriever ranked
    /// sixth, which is the opposite of what RRF is for. It also bounds what
    /// any re-ranking can reach: [`crate::prior::Prior`] reorders this
    /// window and nothing outside it, so a page that does not make the
    /// window cannot be recovered by preferring its section — which is
    /// exactly what was happening to `tar(1)`. DESIGN.md §3.7.6.
    pub over_fetch: usize,
    /// How much a page's *best* rank counts, on top of the sum.
    ///
    /// Plain RRF adds `w/(k + r)` across the lists and nothing else, so two
    /// mediocre agreements beat one strong single-list signal: a page at
    /// rank 40 in both lists outscores a page one retriever put 5th. That is
    /// the intended behaviour of RRF on lists of comparable quality, and it
    /// is wrong for a semantic list whose whole contribution is finding
    /// pages the lexical half cannot see — the measured effect is that
    /// widening the window demotes the answers the embedder alone found
    /// (DESIGN.md §3.7.9).
    ///
    /// With `best_bonus = b` the score becomes
    /// `Σ w_i/(k + r_i) + b · max_i w_i/(k + r_i)`: agreement still wins,
    /// but a page no other retriever saw is paid for the rank it did get.
    /// 0.0 is plain RRF.
    pub best_bonus: f32,
    /// How much of a list's contribution comes from its own score rather
    /// than from its rank. 0.0 is plain RRF and is what ships.
    ///
    /// The scores were always there and never read: `with_scores` feeds
    /// [`RankedList::confidence`], which only [`TieBreak::Confidence`]
    /// consulted, and the shipped tie-break is [`TieBreak::Id`]. So every
    /// search gathered both retrievers' scores, handed them to fusion, and
    /// discarded them (DESIGN.md §12.3). This is the knob that reads them:
    ///
    /// `contribution = w · [ (1 - c)/(k + r)  +  c · conf/(k + 1) ]`
    ///
    /// At `c = 1` rank is gone and a list's own normalized score decides,
    /// scaled so a perfect score is worth what rank 1 was worth. At `c = 0`
    /// the arithmetic is unchanged, down to the floating-point operations,
    /// which is what lets this default to off and be swept rather than
    /// argued about.
    ///
    /// What it cannot do is fix §12's paraphrase miss, and the reason is
    /// worth keeping next to the knob: `confidence` is min-max *within* a
    /// list, so whatever a list's top hit is, its confidence is 1.0. The
    /// junk lexical rank 1 for "make sure only one process touches a file
    /// at a time" is therefore 1.0 by construction, and `flock(2)`'s 0.687
    /// cosine against a 0.751 ceiling and a ~0.60 floor normalizes to about
    /// 0.58. No value of `c` promotes 0.58 past 1.0. Cross-list calibration
    /// is what that would need, and neither BM25 nor this cosine offers one.
    /// §14 has the measurement; §13 is the fix that did work.
    pub score_weight: f32,
}

impl Fusion {
    /// Textbook RRF: equal weights, ties on the id.
    ///
    /// Every number recorded in DESIGN.md before §3.7.4 was measured here,
    /// so the sweep keeps it as the row to beat.
    pub const fn plain_rrf() -> Self {
        Self {
            k: DEFAULT_K,
            lexical_weight: 1.0,
            semantic_weight: 1.0,
            tie_break: TieBreak::Id,
            over_fetch: 4,
            best_bonus: 0.0,
            score_weight: 0.0,
        }
    }
}

impl Default for Fusion {
    /// The weights the labelled set chose: lexical 0.8 against semantic 1.0.
    ///
    /// Two things at once, and the second is the surprise. Unequal weights
    /// dissolve the rank collisions — 53 of 74 cases came back holding tied
    /// hits at equal weights, and none do here — and the ratio itself is
    /// worth MRR@6 0.432 against 0.422, at the same recall. DESIGN.md §3.7.4
    /// has the scan: everything from 0.7 to 0.9 scores identically, so this
    /// is the middle of a plateau rather than the peak of a spike, which is
    /// the only reason a number picked on 74 cases is defensible at all.
    ///
    /// It demotes the lexical list hard — its rank 1 lands between the
    /// semantic list's ranks 16 and 17 — which is less alarming than it
    /// sounds: a chunk both retrievers found still outranks either, flag
    /// queries never build a semantic list to lose to (§9.5.2), and the set
    /// says the semantic half is simply the better retriever for prose
    /// intents. It is still a prose-weighted judgment: the set has no
    /// bare-page-name cases, so `grep`, `chmod` and `ssh` were checked by
    /// hand, and `chmod` improved because `chmod(2)` had been beating
    /// `chmod(1)` on a tie.
    ///
    /// The joint grid in §3.7.6 revisited this once the prior existed, and
    /// the honest summary changed: with the prior in place equal weights
    /// find *one more* case (52 against 51) while this ratio holds 0.495
    /// MRR against 0.484 and leaves no tied hits where equal weights leave
    /// 22 cases' worth. One case is the noise floor, so the ratio is kept
    /// for the part that is not noise — the ranking being decided by the
    /// retrievers rather than by a hash.
    /// The best-rank bonus is 0.8, which is the middle of a band rather than
    /// a peak: 0.6 through 1.0 all find 56 cases, MRR climbs from 0.561 to
    /// 0.580 across it, and 1.1 gives a case back. The MRR peak is at 0.9
    /// and 0.011 above this, which is inside the measured noise floor, so
    /// the middle is taken for the same reason as the weight ratio — and the
    /// low end is the safe end here too, since what a larger bonus buys is
    /// pages *one* retriever liked, which is also how a confidently wrong
    /// embedding gets in. DESIGN.md §3.7.10.
    fn default() -> Self {
        Self {
            lexical_weight: 0.8,
            over_fetch: 32,
            best_bonus: 0.8,
            ..Self::plain_rrf()
        }
    }
}

/// Fuse ranked lists into one ranking, best first.
pub fn fuse(lists: &[RankedList<'_>], k: f32, tie_break: TieBreak) -> Vec<(String, f32)> {
    fuse_with(lists, k, tie_break, 0.0)
}

/// [`fuse`] with [`Fusion::best_bonus`] and no score term.
pub fn fuse_with(
    lists: &[RankedList<'_>],
    k: f32,
    tie_break: TieBreak,
    best_bonus: f32,
) -> Vec<(String, f32)> {
    fuse_scored(lists, k, tie_break, best_bonus, 0.0)
}

/// [`fuse_with`] plus [`Fusion::score_weight`].
pub fn fuse_scored(
    lists: &[RankedList<'_>],
    k: f32,
    tie_break: TieBreak,
    best_bonus: f32,
    score_weight: f32,
) -> Vec<(String, f32)> {
    let mut scores: std::collections::HashMap<&str, f32> = std::collections::HashMap::new();
    let mut best: std::collections::HashMap<&str, f32> = std::collections::HashMap::new();
    let mut confidence: std::collections::HashMap<&str, f32> = std::collections::HashMap::new();

    // Computed when either the tie-break or the score term needs it, and
    // skipped otherwise: it is a pass over the list to find its own range.
    let wants_scores = score_weight > 0.0 || tie_break == TieBreak::Confidence;
    for list in lists {
        let rescaled = if wants_scores {
            list.confidence()
        } else {
            None
        };
        for (index, id) in list.ids.iter().enumerate() {
            let rank = index as f32 + 1.0;
            // `score_weight == 0.0` has to leave this *bit for bit* what it
            // was, or every number DESIGN.md records before §14 is no longer
            // reproducible by the code that recorded them.
            let contribution = if score_weight > 0.0 {
                // A list with no scores has no opinion, so it keeps its rank
                // term whole rather than being treated as confidence zero.
                let confidence = rescaled.as_ref().map_or(1.0, |rescaled| rescaled[index]);
                list.weight
                    * ((1.0 - score_weight) / (k + rank) + score_weight * confidence / (k + 1.0))
            } else {
                list.weight / (k + rank)
            };
            *scores.entry(id.as_str()).or_insert(0.0) += contribution;
            let seen = best.entry(id.as_str()).or_insert(0.0);
            *seen = seen.max(contribution);
            if let Some(rescaled) = &rescaled {
                *confidence.entry(id.as_str()).or_insert(0.0) += list.weight * rescaled[index];
            }
        }
    }

    let mut fused: Vec<(String, f32)> = scores
        .iter()
        .map(|(id, score)| {
            let bonus = best_bonus * best.get(*id).copied().unwrap_or(0.0);
            (id.to_string(), *score + bonus)
        })
        .collect();
    fused.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                let left = confidence.get(a.0.as_str()).copied().unwrap_or(0.0);
                let right = confidence.get(b.0.as_str()).copied().unwrap_or(0.0);
                right
                    .partial_cmp(&left)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.0.cmp(&b.0))
    });
    fused
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_single_list_keeps_its_order() {
        let list = ids(&["a", "b", "c"]);
        let fused = fuse(&[RankedList::new(&list)], DEFAULT_K, TieBreak::Id);
        let order: Vec<&str> = fused.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(order, ["a", "b", "c"]);
    }

    #[test]
    fn agreement_beats_a_single_strong_hit() {
        // `b` is second in both lists; `a` is first in one and absent from the
        // other. Fusion should prefer the document both retrievers found.
        let lexical = ids(&["a", "b"]);
        let semantic = ids(&["c", "b"]);
        let fused = fuse(
            &[RankedList::new(&lexical), RankedList::new(&semantic)],
            DEFAULT_K,
            TieBreak::Id,
        );
        assert_eq!(fused[0].0, "b", "{fused:?}");
    }

    #[test]
    fn weights_tilt_the_result() {
        let lexical = ids(&["a"]);
        let semantic = ids(&["b"]);
        let fused = fuse(
            &[
                RankedList::weighted(&lexical, 3.0),
                RankedList::weighted(&semantic, 1.0),
            ],
            DEFAULT_K,
            TieBreak::Id,
        );
        assert_eq!(fused[0].0, "a");
    }

    #[test]
    fn ties_break_deterministically() {
        let first = ids(&["b", "a"]);
        let second = ids(&["a", "b"]);
        let fused = fuse(
            &[RankedList::new(&first), RankedList::new(&second)],
            DEFAULT_K,
            TieBreak::Id,
        );
        // Both documents score identically, so the id decides — every time.
        assert_eq!(fused[0].0, "a");
        assert_eq!(fused[1].0, "b");
        assert!((fused[0].1 - fused[1].1).abs() < f32::EPSILON);
    }

    #[test]
    fn an_empty_or_absent_list_changes_nothing() {
        let list = ids(&["a", "b"]);
        let empty: Vec<String> = Vec::new();
        let with = fuse(
            &[RankedList::new(&list), RankedList::new(&empty)],
            DEFAULT_K,
            TieBreak::Id,
        );
        let without = fuse(&[RankedList::new(&list)], DEFAULT_K, TieBreak::Id);
        assert_eq!(with, without);
    }

    #[test]
    fn no_lists_yields_nothing() {
        assert!(fuse(&[], DEFAULT_K, TieBreak::Id).is_empty());
    }

    #[test]
    fn equal_weights_make_the_same_rank_in_either_list_an_exact_tie() {
        // The whole reason TieBreak exists: these two scores are not close,
        // they are identical, and no amount of tuning k changes that.
        let lexical = ids(&["chmod"]);
        let semantic = ids(&["Test__File"]);
        let fused = fuse(
            &[RankedList::new(&lexical), RankedList::new(&semantic)],
            DEFAULT_K,
            TieBreak::Id,
        );
        assert_eq!(fused[0].1, fused[1].1);
        // And the alphabet decides a question about file permissions.
        assert_eq!(fused[0].0, "Test__File");
    }

    #[test]
    fn unequal_weights_remove_the_collision_rather_than_arbitrate_it() {
        let lexical = ids(&["chmod"]);
        let semantic = ids(&["Test__File"]);
        let fused = fuse(
            &[
                RankedList::weighted(&lexical, 1.0),
                RankedList::weighted(&semantic, 0.999),
            ],
            DEFAULT_K,
            TieBreak::Id,
        );
        assert_ne!(fused[0].1, fused[1].1);
        assert_eq!(fused[0].0, "chmod");
    }

    #[test]
    fn confidence_orders_candidates_the_ranks_declared_equal() {
        // `a` is its list's rank 2 but close behind its rank 1; `d` is the
        // other list's rank 2 and far behind. Equal ranks, equal RRF, and a
        // real difference the retrievers reported and RRF discarded.
        let first = ids(&["b", "a"]);
        let first_scores = [10.0, 9.5];
        let second = ids(&["c", "d"]);
        let second_scores = [10.0, 1.0];
        let fused = fuse(
            &[
                RankedList::new(&first).with_scores(&first_scores),
                RankedList::new(&second).with_scores(&second_scores),
            ],
            DEFAULT_K,
            TieBreak::Confidence,
        );
        let order: Vec<&str> = fused.iter().map(|(id, _)| id.as_str()).collect();
        // b and c tie at rank 1 and the id settles it; a beats d on
        // confidence, where the id alone would have put d first.
        assert_eq!(order, ["b", "c", "a", "d"], "{fused:?}");
    }

    #[test]
    fn confidence_cannot_separate_two_lists_best_hits() {
        // Stated as a test because it is the limitation, not an oversight:
        // rescaling makes every list's best 1.0, so this pair stays tied and
        // falls through to the id.
        let first = ids(&["b"]);
        let second = ids(&["a"]);
        let fused = fuse(
            &[
                RankedList::new(&first).with_scores(&[1000.0]),
                RankedList::new(&second).with_scores(&[0.001]),
            ],
            DEFAULT_K,
            TieBreak::Confidence,
        );
        assert_eq!(fused[0].0, "a");
    }

    #[test]
    fn the_default_weights_leave_no_cross_list_collisions() {
        // Equal weights collide at every i == j, across the whole window:
        // that is the systematic tie the alphabet was being asked to
        // adjudicate. Unequal weights collide only where the ratio happens
        // to land on integers — at 0.8 that is every fifth rank of the
        // semantic list — so the collisions become incidental rather than
        // universal, and the labelled set measured 0 tied hits in 74 cases.
        let fusion = Fusion::default();
        let plain = Fusion::plain_rrf();
        let window = fusion.over_fetch * crate::query::DEFAULT_SEARCH_LIMIT;
        let mut collisions = Vec::new();
        let mut plain_collisions = 0;
        for i in 1..=window {
            for j in 1..=window {
                let lexical = |f: Fusion| f.lexical_weight / (f.k + i as f32);
                let semantic = |f: Fusion| f.semantic_weight / (f.k + j as f32);
                if lexical(fusion) == semantic(fusion) {
                    collisions.push((i, j));
                }
                if lexical(plain) == semantic(plain) {
                    plain_collisions += 1;
                }
            }
        }
        assert_eq!(
            plain_collisions, window,
            "equal weights tie at every i == j, which is the whole problem"
        );
        // Not zero, and it cannot be promised to be — the ratio is a float
        // and the window moves with the caller's limit. What matters is that
        // it is sparse and that no collision involves either list's best,
        // which is where a tie is most expensive.
        assert!(
            collisions.len() * 4 < window,
            "{} collisions in a window of {window}",
            collisions.len()
        );
        assert!(
            collisions.iter().all(|(i, j)| *i > 1 && *j > 1),
            "a rank-1 collision is the one that costs: {collisions:?}"
        );
        // The id stays the guarantee of determinism, not of meaning.
        assert_eq!(collisions.first(), Some(&(4, 20)), "{collisions:?}");
    }

    #[test]
    fn a_list_with_no_opinion_pushes_nothing_down() {
        // All scores equal: the list cannot rank its own candidates, so it
        // must not make them lose ties to a list that can.
        let flat = ids(&["a", "b"]);
        let list = RankedList::new(&flat).with_scores(&[1.0, 1.0]);
        let confidence = list.confidence().unwrap();
        assert_eq!(confidence, vec![1.0, 1.0]);
    }

    /// Helper: a list of ids where only position matters.
    fn ranks(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_string()).collect()
    }

    #[test]
    fn no_bonus_is_plain_rrf() {
        let lexical = ranks(&["a", "b"]);
        let semantic = ranks(&["b", "c"]);
        let lists = [
            RankedList::weighted(&lexical, 0.8),
            RankedList::weighted(&semantic, 1.0),
        ];
        assert_eq!(
            fuse_with(&lists, DEFAULT_K, TieBreak::Id, 0.0),
            fuse(&lists, DEFAULT_K, TieBreak::Id),
        );
    }

    #[test]
    fn the_bonus_lets_one_strong_rank_beat_two_weak_agreements() {
        // `alone` is 5th in the semantic list and in no other. `agreed` is
        // 40th in both. Plain RRF prefers `agreed` — 0.8/100 + 1.0/100
        // against 1.0/65 — which is RRF working as designed on two lists of
        // comparable quality, and wrong here: the semantic half's whole
        // contribution is pages the lexical half cannot see at all, so a
        // rank it gave with confidence is the only signal such a page will
        // ever have. DESIGN.md §3.7.9 measured the consequence —
        // `directory(3)` is the 5th nearest of 321,757 passages to "walk the
        // entries of a directory" and was not returned.
        let mut lexical: Vec<String> = (0..39).map(|n| format!("filler{n}")).collect();
        lexical.push("agreed".to_string());
        let mut semantic: Vec<String> = (0..4).map(|n| format!("other{n}")).collect();
        semantic.push("alone".to_string());
        semantic.extend((5..39).map(|n| format!("other{n}")));
        semantic.push("agreed".to_string());
        assert_eq!(semantic[4], "alone", "alone is 5th");
        assert_eq!(semantic[39], "agreed", "agreed is 40th in both");
        assert_eq!(lexical[39], "agreed");

        let lists = [
            RankedList::weighted(&lexical, 0.8),
            RankedList::weighted(&semantic, 1.0),
        ];
        let rank_of = |fused: &[(String, f32)], id: &str| {
            fused.iter().position(|(got, _)| got == id).expect(id)
        };

        let plain = fuse_with(&lists, DEFAULT_K, TieBreak::Id, 0.0);
        assert!(
            rank_of(&plain, "agreed") < rank_of(&plain, "alone"),
            "plain RRF prefers the agreement: {plain:?}"
        );

        let bonused = fuse_with(
            &lists,
            DEFAULT_K,
            TieBreak::Id,
            Fusion::default().best_bonus,
        );
        assert!(
            rank_of(&bonused, "alone") < rank_of(&bonused, "agreed"),
            "the bonus pays the one good rank: {bonused:?}"
        );
    }

    #[test]
    fn the_bonus_still_prefers_agreement_at_equal_ranks() {
        // It pays for the best rank, it does not replace the sum: two
        // retrievers agreeing at rank 1 must still beat one retriever's rank
        // 1, or the bonus has inverted the point of fusing at all.
        let lexical = ranks(&["both", "lexical-only"]);
        let semantic = ranks(&["both", "semantic-only"]);
        let lists = [
            RankedList::weighted(&lexical, 1.0),
            RankedList::weighted(&semantic, 1.0),
        ];
        for bonus in [0.0, 0.8, 4.0] {
            let fused = fuse_with(&lists, DEFAULT_K, TieBreak::Id, bonus);
            assert_eq!(fused[0].0, "both", "at bonus {bonus}: {fused:?}");
        }
    }

    /// `score_weight = 0.0` must leave the arithmetic exactly where it was.
    ///
    /// Not "close to": every figure DESIGN.md records before §14 was
    /// measured by this function, and a float that drifts in the last bit
    /// makes a tie fall the other way and a recorded rank unreproducible.
    #[test]
    fn no_score_weight_is_the_arithmetic_that_was_there_before() {
        let lexical = ranks(&["a", "b", "c", "d"]);
        let semantic = ranks(&["c", "a", "e", "f"]);
        let lists = [
            RankedList::weighted(&lexical, 0.8).with_scores(&[9.0, 4.0, 2.0, 1.0]),
            RankedList::weighted(&semantic, 1.0).with_scores(&[-0.1, -0.2, -0.3, -0.9]),
        ];
        for bonus in [0.0, 0.8] {
            for tie_break in [TieBreak::Id, TieBreak::Confidence] {
                assert_eq!(
                    fuse_scored(&lists, DEFAULT_K, tie_break, bonus, 0.0),
                    fuse_with(&lists, DEFAULT_K, tie_break, bonus),
                    "the score term changed a fusion that does not use it"
                );
            }
        }
    }

    /// At `score_weight = 1.0` the rank is gone and the score decides.
    #[test]
    fn a_full_score_weight_reorders_by_score_and_not_by_rank() {
        // One list, so there is nothing to fuse and the only question is
        // whether the order comes from the ranks or from the scores. The
        // scores disagree with the ranks on purpose: the list is given in
        // rank order but `b` scores far above the rest.
        let only = ranks(&["a", "b", "c"]);
        let lists = [RankedList::weighted(&only, 1.0).with_scores(&[1.0, 1.0, 0.0])];

        let by_rank = fuse_scored(&lists, DEFAULT_K, TieBreak::Id, 0.0, 0.0);
        assert_eq!(by_rank[0].0, "a", "plain RRF follows the given order");

        // `a` and `b` share the top score, so at full score weight they tie
        // on the score term and the id breaks it — `a` again. What must
        // change is that `c`, which scores worst, is now further behind than
        // one rank of difference would put it.
        let by_score = fuse_scored(&lists, DEFAULT_K, TieBreak::Id, 0.0, 1.0);
        let rank_gap = by_rank[0].1 - by_rank[2].1;
        let score_gap = by_score[0].1 - by_score[2].1;
        assert!(
            score_gap > rank_gap * 2.0,
            "the score term should separate a 1.0 from a 0.0 far harder \
             than two ranks do: {score_gap} against {rank_gap}"
        );
    }

    /// A list that carries no scores keeps its rank term whole.
    ///
    /// The alternative — treating "no scores" as confidence zero — would
    /// have a retriever that cannot score itself lose every comparison with
    /// one that can, which is a silent demotion rather than a measurement.
    #[test]
    fn a_list_without_scores_is_not_punished_for_it() {
        let scored = ranks(&["a", "b"]);
        let bare = ranks(&["c", "d"]);
        let lists = [
            RankedList::weighted(&scored, 1.0).with_scores(&[1.0, 0.0]),
            RankedList::weighted(&bare, 1.0),
        ];
        let fused = fuse_scored(&lists, DEFAULT_K, TieBreak::Id, 0.0, 1.0);
        let at = |want: &str| {
            fused
                .iter()
                .find(|(id, _)| id == want)
                .map(|(_, score)| *score)
                .expect("present")
        };
        // `c` is rank 1 of a list with no opinion; `a` is rank 1 of a list
        // that is sure. They should be level, and `b` — rank 2 and scored
        // worst — below both.
        assert!(
            (at("a") - at("c")).abs() < f32::EPSILON,
            "{} against {}",
            at("a"),
            at("c")
        );
        assert!(at("b") < at("d"), "{} against {}", at("b"), at("d"));
    }

    /// Min-max confidence puts every list's top hit at 1.0, which is why
    /// this knob cannot rescue §12's paraphrase miss.
    ///
    /// Encoded as a test rather than left in a comment because it is the
    /// reason the knob ships at 0.0, and a later reader raising it will want
    /// to know that the arithmetic was checked and not merely asserted.
    #[test]
    fn the_score_term_cannot_promote_a_deep_hit_past_another_lists_first() {
        // The real shape: a lexical list whose every hit is junk, and a
        // semantic list holding the answer 76 deep at a cosine near its own
        // ceiling. 0.687 against a 0.751 best and a 0.60 floor.
        let junk: Vec<String> = (0..80).map(|at| format!("junk{at}")).collect();
        let junk_scores: Vec<f32> = (0..80).map(|at| 10.0 - at as f32 / 10.0).collect();
        let mut semantic: Vec<String> = (0..75).map(|at| format!("other{at}")).collect();
        semantic.push("flock".to_string());
        let semantic_scores: Vec<f32> = (0..76)
            .map(|at| 0.751 - (0.751 - 0.687) * at as f32 / 75.0)
            .collect();

        for weight in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let lists = [
                RankedList::weighted(&junk, 0.8).with_scores(&junk_scores),
                RankedList::weighted(&semantic, 1.0).with_scores(&semantic_scores),
            ];
            let fused = fuse_scored(&lists, DEFAULT_K, TieBreak::Id, 0.8, weight);
            let at = fused
                .iter()
                .position(|(id, _)| id == "flock")
                .expect("present");
            assert!(
                at > 0,
                "score weight {weight} promoted the deep hit to first, \
                 which min-max confidence cannot do: its competitor's rank \
                 1 normalizes to 1.0 whatever it scores"
            );
        }
    }
}
