//! Turning a sequence of token vectors into one sentence vector.
//!
//! Which reduction to use is **the model's** decision, not ours, and the two
//! common ones disagree. bge-small-en-v1.5 ships
//! `1_Pooling/config.json` saying `pooling_mode_cls_token: true,
//! pooling_mode_mean_tokens: false`; all-MiniLM-L6-v2 says the opposite.
//! Guessing wrong does not fail: it degrades quietly, worst on short text,
//! where the pooled vector drifts toward a generic centroid and a five-word
//! `NAME` line starts scoring 0.6 against everything. That is what the first
//! run of `examples/probe` showed, which is the whole reason it exists.

/// Take the `[CLS]` vector, which BERT puts at position 0.
///
/// What bge is trained to produce. The sequence's other positions are
/// discarded, so `mask` is not needed — `[CLS]` is never padding.
pub fn cls_pool(hidden: &[Vec<f32>]) -> Vec<f32> {
    hidden.first().cloned().unwrap_or_default()
}

/// Average the token vectors, counting only real tokens.
///
/// `hidden` is `[sequence, width]` and `mask` is 1 for a token and 0 for
/// padding. Padding has to be excluded rather than averaged over: a batch is
/// padded to its longest member, so including it would make a short sentence's
/// vector depend on what else happened to be in the batch. That is the kind of
/// bug that leaves retrieval merely *worse* rather than broken, so it never
/// gets noticed.
pub fn mean_pool(hidden: &[Vec<f32>], mask: &[u32]) -> Vec<f32> {
    let width = hidden.first().map_or(0, Vec::len);
    let mut summed = vec![0.0f32; width];
    let mut counted = 0u32;
    for (vector, keep) in hidden.iter().zip(mask) {
        if *keep == 0 {
            continue;
        }
        counted += 1;
        for (slot, value) in summed.iter_mut().zip(vector) {
            *slot += value;
        }
    }
    if counted == 0 {
        return summed;
    }
    for slot in &mut summed {
        *slot /= counted as f32;
    }
    summed
}

/// Scale to unit length, so a dot product is a cosine.
///
/// bge is trained with cosine similarity, and normalizing here means the
/// vector store can use the cheaper inner product and every score lands in
/// a comparable range.
pub fn normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in vector {
            *value /= norm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mean_pool, normalize};

    #[test]
    fn padding_does_not_move_the_vector() {
        let real = vec![vec![1.0, 0.0], vec![0.0, 1.0]];
        let padded = vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![9.0, 9.0]];
        assert_eq!(
            mean_pool(&real, &[1, 1]),
            mean_pool(&padded, &[1, 1, 0]),
            "padding leaked into the mean"
        );
    }

    #[test]
    fn an_all_padding_sequence_is_zero_not_a_division_by_zero() {
        assert_eq!(mean_pool(&[vec![3.0, 4.0]], &[0]), vec![0.0, 0.0]);
    }

    #[test]
    fn normalizing_gives_unit_length() {
        let mut vector = [3.0, 4.0];
        normalize(&mut vector);
        assert_eq!(vector, [0.6, 0.8]);
    }

    #[test]
    fn normalizing_zero_does_not_produce_nan() {
        let mut vector = [0.0, 0.0];
        normalize(&mut vector);
        assert!(vector.iter().all(|v| v.is_finite()), "{vector:?}");
    }
}
