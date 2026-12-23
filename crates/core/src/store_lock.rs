//! The store lock: one process-wide read/write lock that makes a delete's
//! claimant check and its destructive phase atomic with respect to the writes
//! of every other dataset in a **shared** store (SDK-1567).
//!
//! # The race it closes
//!
//! In a shared store (no per-dataset storage) a graph node or edge can be
//! claimed by several datasets, each through its own ledger rows. A delete
//! (or a failed run's sweep) first asks the ledger which of its artifacts no
//! other owner claims, then deletes those from the graph and the vector store.
//! It holds only the [`DatasetLocks`](crate::DatasetLocks) of the datasets it
//! deletes, so a cognify of another dataset used to be free to write a claim
//! on the same artifact between the check and the delete:
//!
//! 1. A's delete finds `berlin` unclaimed.
//! 2. B's cognify writes its ledger row for `berlin` and upserts the node.
//! 3. A's delete removes `berlin`; B's row now names a node that is gone.
//!
//! Python has the same gap (its `dataset_lock` is per dataset as well).
//!
//! # The protocol
//!
//! - A **writer** takes the shared side ([`shared`]) around each *write unit*:
//!   from the existence checks it bases its writes on (`has_edges`,
//!   `get_nodes`, …) through its last ledger, graph and vector write. Once a
//!   unit's ledger rows have landed, every later delete sees its claims, so
//!   only the inside of a unit is racy and the lock is held for one unit
//!   (one document), never for a whole run.
//! - A **destructive phase** — a shared-store delete's graph/vector cleanup
//!   and its hard-mode orphan sweep, a run sweep (whole, per item, or keeping
//!   completed items) — takes the exclusive side ([`exclusive`]) from its
//!   claimant check through its last graph and vector delete.
//!
//! Under per-dataset storage nothing is shared between datasets, so deletes
//! do not take the exclusive side there; writers still take the shared side,
//! which costs nothing uncontended.
//!
//! # Lock order
//!
//! Dataset locks first, then the store lock (the order SDK-483 fixed for the
//! queue slot). Code holding the store lock never waits on a dataset lock, so
//! the two cannot form a cycle.
//!
//! # Re-entrancy
//!
//! tokio's `RwLock` is fair: once a writer queues, new readers wait behind it.
//! Code that took the shared side and asked for it again would then wait on
//! itself. Both entry points therefore record the side held in a task-local
//! scoped to the future they run, and a call nested inside that future runs
//! without acquiring again:
//!
//! - [`shared`] inside [`shared`] or [`exclusive`] — free;
//! - [`exclusive`] inside [`exclusive`] — free;
//! - [`exclusive`] inside [`shared`] cannot be granted (no upgrade). It is a
//!   bug: debug builds panic; release builds log an error and run unlocked
//!   rather than hang.
//!
//! The scope covers the wrapped future only, not the whole task: a `join!`
//! sibling outside it, or a `tokio::spawn`ed task (as with
//! [`DatasetLocks::hold`](crate::DatasetLocks::hold)), does not see it. So a
//! unit must not hand nested write units to spawned tasks it then awaits.
//!
//! # Cost
//!
//! A write unit holds the shared side across its embedding calls, and the lock
//! is fair: once a delete or sweep queues, every new write unit of every
//! dataset waits until the units in flight finish (embedding retries included)
//! and the destructive phase completes. A stall, not a deadlock, bounded by
//! one document's write plus one destructive phase.
//!
//! # Scope: one process
//!
//! Like the dataset locks, this is an in-process lock. Several writer
//! processes on one store need a lock in the database (a Postgres advisory
//! lock, for example), which is a follow-up of SDK-1567.

use std::future::Future;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::RwLock;

/// Which side of the store lock the current task holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Shared,
    Exclusive,
}

tokio::task_local! {
    static HELD: Held;
}

/// The process-wide store lock.
static STORE: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));

/// Tasks waiting for the shared side right now (see [`shared_waiters`]).
static SHARED_WAITERS: AtomicUsize = AtomicUsize::new(0);

/// Run `fut` holding the shared side of the store lock: one write unit.
///
/// Waits while a destructive phase holds the exclusive side. Re-entrant: inside
/// an enclosing [`shared`] or [`exclusive`] scope of the same task it runs
/// `fut` at once.
pub async fn shared<F: Future>(fut: F) -> F::Output {
    if HELD.try_with(|_| ()).is_ok() {
        return fut.await;
    }
    let guard = {
        // Counted while waiting, and uncounted on drop too, so a writer
        // cancelled while it waits does not leave the count behind.
        let _waiting = Waiting::enter();
        STORE.read().await
    };
    let output = HELD.scope(Held::Shared, fut).await;
    drop(guard);
    output
}

/// Run `fut` holding the exclusive side of the store lock: a destructive
/// phase, from its claimant check through its last graph and vector delete.
///
/// Waits for every write unit in flight to finish, and holds new ones off
/// until `fut` completes (or is dropped). Re-entrant inside an enclosing
/// [`exclusive`] scope. Called inside a [`shared`] scope it is a bug (see the
/// module docs): debug builds panic, release builds log and run unlocked.
pub async fn exclusive<F: Future>(fut: F) -> F::Output {
    match HELD.try_with(|held| *held) {
        Ok(Held::Exclusive) => return fut.await,
        Ok(Held::Shared) => {
            debug_assert!(
                false,
                "store_lock::exclusive called inside a store_lock::shared scope; \
                 the shared side cannot be upgraded"
            );
            tracing::error!(
                "store lock: a destructive phase ran inside a write unit of the same task; \
                 running it without the exclusive lock instead of deadlocking"
            );
            return fut.await;
        }
        Err(_) => {}
    }
    let guard = STORE.write().await;
    let output = HELD.scope(Held::Exclusive, fut).await;
    drop(guard);
    output
}

/// One waiter in [`SHARED_WAITERS`], for as long as it lives.
struct Waiting;

impl Waiting {
    fn enter() -> Self {
        SHARED_WAITERS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        SHARED_WAITERS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How many tasks are waiting for the shared side at this moment.
///
/// For tests that interleave a paused destructive phase with a writer: once
/// this is non-zero while the phase holds the exclusive side, the writer has
/// reached its unit and is held off by the lock.
pub fn shared_waiters() -> usize {
    SHARED_WAITERS.load(Ordering::SeqCst)
}

/// Whether the current task runs inside a [`shared`] or [`exclusive`] scope.
pub fn is_held() -> bool {
    HELD.try_with(|_| ()).is_ok()
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "test code — panics are acceptable failures"
    )]

    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::Notify;

    use super::*;

    /// Scenario: a destructive phase holds the exclusive side while a writer
    /// asks for the shared side.
    /// Expected: the writer waits until the phase finishes, then runs.
    /// Verification: the writer's flag stays unset while the phase is paused
    /// and is set once it is released.
    ///
    /// The only test here that takes the process-wide lock for longer than an
    /// instant; the others nest inside one scope.
    #[tokio::test]
    async fn a_writer_waits_for_the_destructive_phase() {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let phase = {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(exclusive(async move {
                entered.notify_one();
                release.notified().await;
            }))
        };
        entered.notified().await;

        let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let wrote = Arc::clone(&wrote);
            tokio::spawn(shared(async move {
                wrote.store(true, Ordering::SeqCst);
            }))
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !wrote.load(Ordering::SeqCst),
            "the writer ran while the destructive phase held the lock"
        );

        release.notify_one();
        phase.await.unwrap();
        writer.await.unwrap();
        assert!(wrote.load(Ordering::SeqCst));
    }

    /// Scenario: a write unit nests another (a document write calling the
    /// group persist), and a destructive phase nests another.
    /// Expected: neither waits on itself.
    /// Verification: completion; a non-re-entrant lock would hang here once a
    /// writer queued, so the timeout turns that hang into a failure.
    #[tokio::test]
    async fn nested_scopes_are_re_entrant() {
        let run = async {
            shared(async {
                assert!(is_held());
                shared(async {}).await;
            })
            .await;
            exclusive(async {
                exclusive(async {}).await;
                shared(async {}).await;
            })
            .await;
        };
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("a nested scope waited on its own task");
        assert!(!is_held());
    }

    /// Scenario: a destructive phase is started inside a write unit.
    /// Expected: debug builds panic (it would otherwise deadlock).
    /// Verification: the panic is caught by the spawned task's join.
    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn exclusive_inside_shared_is_a_bug() {
        let joined = tokio::spawn(shared(exclusive(async {}))).await;
        assert!(
            joined.is_err(),
            "exclusive inside shared must panic in debug"
        );
    }
}
