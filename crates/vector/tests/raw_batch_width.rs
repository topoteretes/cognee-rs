//! The raw-batch width rule as an out-of-tree `VectorDB` sees it: only
//! through the crate root's re-exports, `cognee_vector::raw_batch_width` and
//! `cognee_vector::raw_vector_size_error` (SDK-2076, port of Python's
//! `validate_raw_vector_points`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]

use std::collections::HashMap;

use cognee_vector::{
    CollectionVectorLengthMismatch, VectorDBError, VectorPoint, raw_batch_width,
    raw_vector_size_error,
};
use uuid::Uuid;

fn point(len: usize) -> VectorPoint {
    VectorPoint {
        id: Uuid::new_v4(),
        vector: vec![0.5; len],
        metadata: HashMap::new(),
    }
}

#[test]
fn a_new_collection_takes_the_batch_width() {
    let batch = [point(4), point(4)];
    assert_eq!(raw_batch_width("Entity_name", &batch, None).unwrap(), 4);
}

#[test]
fn an_existing_collection_takes_a_batch_of_its_width() {
    let batch = [point(3), point(3)];
    assert_eq!(raw_batch_width("Entity_name", &batch, Some(3)).unwrap(), 3);
}

#[test]
fn a_batch_of_another_width_than_the_collection_is_the_typed_mismatch() {
    let batch = [point(4), point(4)];
    let err = raw_batch_width("Entity_name", &batch, Some(3)).unwrap_err();
    assert!(
        matches!(
            &err,
            VectorDBError::DimensionMismatch { collection, expected: 3, actual: 4 }
                if collection == "Entity_name"
        ),
        "{err:?}"
    );
    assert_eq!(
        err.collection_length_mismatch(),
        Some(CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 4,
        })
    );
}

#[test]
fn a_batch_that_disagrees_with_itself_gets_pythons_value_error_text() {
    // A new collection: the shorter point is refused, not stored at 4.
    let batch = [point(4), point(2), point(4)];
    let err = raw_batch_width("Entity_name", &batch, None).unwrap_err();
    assert!(
        matches!(&err, VectorDBError::StorageError(text)
            if text == "Raw vector size 2 does not match expected size 4"),
        "{err:?}"
    );
    assert_eq!(err.collection_length_mismatch(), None);

    // An existing collection of the longest point's width: the same refusal.
    let err = raw_batch_width("Entity_name", &batch, Some(4)).unwrap_err();
    assert_eq!(
        err.to_string(),
        raw_vector_size_error(2, 4, None).to_string()
    );
}

#[test]
fn the_size_error_names_the_collection_length_only_when_it_differs() {
    let text = |err: VectorDBError| match err {
        VectorDBError::StorageError(text) => text,
        other => panic!("expected a StorageError, got {other:?}"),
    };
    assert_eq!(
        text(raw_vector_size_error(5, 8, None)),
        "Raw vector size 5 does not match expected size 8"
    );
    assert_eq!(
        text(raw_vector_size_error(5, 8, Some(8))),
        "Raw vector size 5 does not match expected size 8"
    );
    assert_eq!(
        text(raw_vector_size_error(5, 8, Some(4))),
        "Raw vector size 5 does not match expected size 8 or 4"
    );
}
