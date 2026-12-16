//! Shared distance helpers for the in-process vector stores and the
//! retrievers that rank their results.
//!
//! Every vector score in cognee is the backend's raw **distance**, lower =
//! closer, the contract of Python's `VectorDBInterface`
//! (`vector_db_interface.py`: "`score` is the backend's raw distance -- cosine
//! distance for the built-in adapters -- so lower is better"). The SQL and
//! LanceDB adapters get that distance from their engine; the in-memory stores
//! (brute-force and the test mock) compute it here, so the two cannot drift.

use std::cmp::Ordering;
use std::collections::HashSet;

use uuid::Uuid;

use crate::models::{SearchResult, VectorPoint};

/// Cosine similarity `cos(a, b)` in `[-1.0, 1.0]`, higher = closer: the
/// quantity the in-memory stores rank by (see [`cmp_similarity_as_distance`])
/// before reporting it as [`cosine_distance`].
///
/// The denominator is clamped with `max(f32::EPSILON)`, so a zero-norm
/// operand — which has no direction, so its cosine is undefined — scores `0.0`
/// (orthogonal) rather than NaN: the row stays searchable, ranking behind
/// every row with positive cosine similarity and ahead of rows pointing away
/// from the query. A NaN component propagates to NaN.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "cosine_similarity inputs must match");
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na.sqrt() * nb.sqrt()).max(f32::EPSILON);
    dot / denom
}

/// Cosine distance `1 - cos(a, b)`, nominally in `[0.0, 2.0]` but unclamped:
/// f32 rounding can put an identical vector a few ULP below `0.0` and an
/// opposite one slightly above `2.0`. `0.0` for the same
/// direction, `1.0` for orthogonal vectors (and for a zero-norm operand, see
/// [`cosine_similarity`]), `2.0` for opposite ones. A NaN component gives a
/// NaN distance, which [`cmp_distance`] ranks last.
pub fn cosine_distance(a: &[f32], b: &[f32]) -> f32 {
    1.0 - cosine_similarity(a, b)
}

/// Ascending order on distances with NaN **last**: the order every vector
/// search returns its results in (closest first).
///
/// `f32::total_cmp` alone would put a negative NaN first; a NaN distance (a
/// NaN component, or pgvector's zero-norm row) carries no ranking signal, so
/// it always sorts behind every real distance. Two NaNs compare equal, which
/// keeps a stable sort's input order between them.
pub fn cmp_distance(a: f32, b: f32) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.total_cmp(&b),
    }
}

/// [`cmp_distance`] over two cosine *similarities*: closest first, NaN last —
/// the order of their distances `1 - s`, decided at the similarities' own
/// precision.
///
/// An in-memory scan ranks by this rather than by the rounded f32 distance it
/// reports. `1 - s` is coarser than `s` where most unrelated rows sit: near
/// `s = 0` an f32 similarity resolves ~1e-9 while the distance near `1.0` only
/// resolves ~1.2e-7, so near-orthogonal rows a similarity tells apart would tie
/// as distances and fall back to insertion order. Negation is exact, and
/// ascending `-s` is ascending `1 - s`, so this is the distance order without
/// the rounding. Rounding is monotone, so the reported distances are still
/// non-decreasing in this order and any later stable re-sort by them keeps it.
pub(crate) fn cmp_similarity_as_distance(a: f32, b: f32) -> Ordering {
    cmp_distance(-a, -b)
}

/// The in-memory stores' `score_by_ids` / `score_by_ids_batch`: the `points`
/// whose id is in `ids`, scored by [`cosine_distance`] against each of
/// `query_vectors` — one list per vector, in order, each in `points` order
/// with the point's metadata. Shared so a batch is exactly the per-vector
/// calls, and the brute-force store and the mock cannot drift. Widths are the
/// caller's to check.
pub(crate) fn score_points_by_ids<Q: AsRef<[f32]>>(
    points: &[VectorPoint],
    ids: &[Uuid],
    query_vectors: &[Q],
) -> Vec<Vec<SearchResult>> {
    let ids: HashSet<&Uuid> = ids.iter().collect();
    let matched: Vec<&VectorPoint> = points.iter().filter(|p| ids.contains(&p.id)).collect();
    query_vectors
        .iter()
        .map(|query_vector| {
            matched
                .iter()
                .map(|p| SearchResult {
                    id: p.id,
                    distance: cosine_distance(&p.vector, query_vector.as_ref()),
                    metadata: p.metadata.clone(),
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_distance_spans_zero_to_two() {
        assert!((cosine_distance(&[1.0, 0.0], &[2.0, 0.0]) - 0.0).abs() < 1e-6);
        assert!((cosine_distance(&[1.0, 0.0], &[0.0, 3.0]) - 1.0).abs() < 1e-6);
        assert!((cosine_distance(&[1.0, 0.0], &[-1.0, 0.0]) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn similarity_order_is_the_distance_order_at_full_precision() {
        // Distinct similarities whose f32 distances round to the same 1.0.
        let (a, b) = (2e-9_f32, -3e-9_f32);
        assert_eq!(1.0 - a, 1.0 - b);
        assert_eq!(cmp_similarity_as_distance(a, b), Ordering::Less);
        assert_eq!(
            cmp_similarity_as_distance(f32::NAN, -1.0),
            Ordering::Greater
        );
        assert_eq!(cmp_similarity_as_distance(0.9, 0.1), Ordering::Less);
    }

    #[test]
    fn zero_norm_scores_as_orthogonal_and_nan_propagates() {
        assert_eq!(cosine_distance(&[0.0, 0.0], &[1.0, 0.0]), 1.0);
        assert_eq!(cosine_distance(&[1.0, 0.0], &[0.0, 0.0]), 1.0);
        assert!(cosine_distance(&[f32::NAN, 0.0], &[1.0, 0.0]).is_nan());
    }

    #[test]
    fn cmp_distance_is_ascending_with_every_nan_last() {
        let mut v = [0.7, f32::NAN, 0.1, -f32::NAN, 1.9, 0.0];
        v.sort_by(|a, b| cmp_distance(*a, *b));
        assert_eq!(&v[..4], &[0.0, 0.1, 0.7, 1.9]);
        assert!(v[4].is_nan() && v[5].is_nan());
    }
}
