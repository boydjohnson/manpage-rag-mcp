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

/// The constant from the original RRF paper, and the usual default.
pub const DEFAULT_K: f32 = 60.0;

/// One ranked input list, best first.
pub struct RankedList<'a> {
    pub ids: &'a [String],
    pub weight: f32,
}

impl<'a> RankedList<'a> {
    pub fn new(ids: &'a [String]) -> Self {
        Self { ids, weight: 1.0 }
    }

    pub fn weighted(ids: &'a [String], weight: f32) -> Self {
        Self { ids, weight }
    }
}

/// Fuse ranked lists into one ranking, best first.
///
/// Ties break on the id, so the same inputs always produce the same order; a
/// search that reshuffles equal-scoring hits between calls is no use to an
/// agent that is comparing answers.
pub fn fuse(lists: &[RankedList<'_>], k: f32) -> Vec<(String, f32)> {
    let mut scores: std::collections::HashMap<&str, f32> = std::collections::HashMap::new();

    for list in lists {
        for (index, id) in list.ids.iter().enumerate() {
            let rank = index as f32 + 1.0;
            *scores.entry(id.as_str()).or_insert(0.0) += list.weight / (k + rank);
        }
    }

    let mut fused: Vec<(String, f32)> = scores
        .into_iter()
        .map(|(id, score)| (id.to_string(), score))
        .collect();
    fused.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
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
        let fused = fuse(&[RankedList::new(&list)], DEFAULT_K);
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
        );
        let without = fuse(&[RankedList::new(&list)], DEFAULT_K);
        assert_eq!(with, without);
    }

    #[test]
    fn no_lists_yields_nothing() {
        assert!(fuse(&[], DEFAULT_K).is_empty());
    }
}
