//! The shared NaN-ordering contract case ([`common::test_nan_vector_ranks_last`],
//! SDK-1123) on the `MockVectorDB` test double, which has no shared-suite
//! harness of its own. The brute-force harness registers it next to its other
//! shared cases.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test — panics are acceptable"
)]

use crate::common;

use cognee_test_utils::MockVectorDB;

#[tokio::test]
async fn mock_nan_vector_ranks_last() {
    common::test_nan_vector_ranks_last(&MockVectorDB::new()).await;
}
