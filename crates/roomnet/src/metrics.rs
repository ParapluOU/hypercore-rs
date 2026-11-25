//! Work counters: what one entry appended to a room actually costs.
//!
//! A room does several things per entry that are each written as though they were
//! cheap — recompute the derived state, reset the live projection to the finalized
//! one and refold the tail, scan for the causal heads, persist the writer's core.
//! None of their costs is visible in a signature, and reading a profiler's symbol
//! names has twice named the wrong one. So they are counted.
//!
//! Process-global and `Relaxed`; nothing is read for a decision, only reported.
//! See [`autobase::metrics`] for the linearizer's own counters.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

macro_rules! counters {
    ($($field:ident = $static:ident: $doc:literal),* $(,)?) => {
        $( static $static: AtomicU64 = AtomicU64::new(0); )*

        /// A reading of every counter. Subtract two with [`since`](Counters::since).
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub struct Counters {
            $( #[doc = $doc] pub $field: u64, )*
        }

        /// Read every counter.
        pub fn snapshot() -> Counters {
            Counters { $( $field: $static.load(Relaxed) ),* }
        }

        impl Counters {
            /// The work done between an earlier reading and this one.
            pub fn since(&self, before: &Counters) -> Counters {
                Counters { $( $field: self.$field.saturating_sub(before.$field) ),* }
            }
        }
    };
}

counters! {
    advances = ADVANCES: "Calls to `Room::advance` — once per entry delivered or appended.",
    live_resets = LIVE_RESETS: "Times the live projection was reset to the finalized one.",
    live_folds = LIVE_FOLDS: "Entries folded into the live view — the speculative tail, refolded each advance.",
    finalized_folds = FINALIZED_FOLDS: "Entries folded into the finalized view — each entry once, ever.",
    heads_calls = HEADS: "Calls asking the linearizer for the causal heads.",
    heads_nodes = HEADS_NODES: "Nodes scanned answering those — the whole DAG each time.",
    orders = ORDERS: "Calls asking the linearizer for the order (each builds a vector of every node).",
    order_nodes = ORDER_NODES: "Node ids copied out by those calls.",
    persists = PERSISTS: "Calls persisting a core.",
    reset_ns = RESET_NS: "Nanoseconds spent resetting the live projection to the finalized one.",
    live_fold_ns = LIVE_FOLD_NS: "Nanoseconds spent folding the speculative tail into the live view.",
    final_fold_ns = FINAL_FOLD_NS: "Nanoseconds spent folding newly finalized entries.",
    heads_ns = HEADS_NS: "Nanoseconds spent scanning for the causal heads.",
    order_ns = ORDER_NS: "Nanoseconds spent getting the order out of the linearizer.",
    persist_ns = PERSIST_NS: "Nanoseconds spent persisting cores.",
}

pub(crate) fn advance() {
    ADVANCES.fetch_add(1, Relaxed);
}
pub(crate) fn live_reset() {
    LIVE_RESETS.fetch_add(1, Relaxed);
}
pub(crate) fn live_folds(n: u64) {
    LIVE_FOLDS.fetch_add(n, Relaxed);
}
pub(crate) fn finalized_folds(n: u64) {
    FINALIZED_FOLDS.fetch_add(n, Relaxed);
}
pub(crate) fn heads(nodes: u64) {
    HEADS.fetch_add(1, Relaxed);
    HEADS_NODES.fetch_add(nodes, Relaxed);
}
pub(crate) fn order(nodes: u64) {
    ORDERS.fetch_add(1, Relaxed);
    ORDER_NODES.fetch_add(nodes, Relaxed);
}
pub(crate) fn persist() {
    PERSISTS.fetch_add(1, Relaxed);
}

/// Time `f`, adding what it took to `counter`. The clock reading is tens of
/// nanoseconds against the work these wrap, which is why they are timed at all.
///
/// **Not on `wasm32-unknown-unknown`**, where `Instant::now` has no clock to read
/// and panics — and the panic is a trap at the first append, which is to say the
/// whole thing falls over. The counts are still kept there; only the timings are
/// not, and a host that wants them has a clock to measure with anyway.
#[cfg(not(target_arch = "wasm32"))]
fn timed<T>(counter: &'static AtomicU64, f: impl FnOnce() -> T) -> T {
    let at = std::time::Instant::now();
    let out = f();
    counter.fetch_add(at.elapsed().as_nanos() as u64, Relaxed);
    out
}

#[cfg(target_arch = "wasm32")]
fn timed<T>(_counter: &'static AtomicU64, f: impl FnOnce() -> T) -> T {
    f()
}

pub(crate) fn timing_reset<T>(f: impl FnOnce() -> T) -> T {
    timed(&RESET_NS, f)
}
/// A fold loop's time, added when the guard goes out of scope — for a loop that
/// borrows too much to pass as a closure. Keeps no clock on
/// `wasm32-unknown-unknown`, for the reason given on [`timed`].
pub(crate) struct Timing(
    // Read by `Drop`, which there is none of on wasm32 — the counter is still named
    // there so the call sites stay one piece of code.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))] &'static AtomicU64,
    #[cfg(not(target_arch = "wasm32"))] std::time::Instant,
);

#[cfg(not(target_arch = "wasm32"))]
impl Drop for Timing {
    fn drop(&mut self) {
        self.0.fetch_add(self.1.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Time spent folding newly finalized entries.
pub(crate) struct FinalFoldTiming;

impl FinalFoldTiming {
    pub(crate) fn start() -> Timing {
        Timing(
            &FINAL_FOLD_NS,
            #[cfg(not(target_arch = "wasm32"))]
            std::time::Instant::now(),
        )
    }
}

/// Time spent folding the speculative tail into the live view.
pub(crate) struct LiveFoldTiming;

impl LiveFoldTiming {
    pub(crate) fn start() -> Timing {
        Timing(
            &LIVE_FOLD_NS,
            #[cfg(not(target_arch = "wasm32"))]
            std::time::Instant::now(),
        )
    }
}
pub(crate) fn timing_heads<T>(f: impl FnOnce() -> T) -> T {
    timed(&HEADS_NS, f)
}
pub(crate) fn timing_order<T>(f: impl FnOnce() -> T) -> T {
    timed(&ORDER_NS, f)
}
pub(crate) fn timing_persist<T>(f: impl FnOnce() -> T) -> T {
    timed(&PERSIST_NS, f)
}
