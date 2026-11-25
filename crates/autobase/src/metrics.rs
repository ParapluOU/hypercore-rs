//! Work counters: how much graph walking a linearization actually cost.
//!
//! The ordering and confirmation predicates are written over the DAG directly, so
//! the cost of a call is not visible in its signature — [`Linearizer::order`] is
//! one call that may walk the causal closure thousands of times. These counters
//! make that countable from a test or a benchmark, so a claim about where the time
//! goes is *measured* rather than read off a profiler's symbol names.
//!
//! They are process-global and `Relaxed`: an increment is a few nanoseconds beside
//! the walks it counts, and no counter is ever read for a decision — only reported.
//!
//! ```
//! # use autobase::{Linearizer, NodeId, metrics};
//! let mut lin = Linearizer::new();
//! lin.add(NodeId::new([1; 32], 0), &[]).unwrap();
//! let before = metrics::snapshot();
//! let _ = lin.order();
//! assert_eq!(metrics::snapshot().since(&before).order, 1);
//! ```
//!
//! [`Linearizer::order`]: crate::Linearizer::order

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

macro_rules! counters {
    ($($field:ident = $static:ident: $doc:literal),* $(,)?) => {
        $( static $static: AtomicU64 = AtomicU64::new(0); )*

        /// A reading of every counter. Subtract two readings with
        /// [`since`](Counters::since) to get the work one call did.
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
    order = ORDER: "Calls to `Linearizer::order`.",
    plain_order = PLAIN_ORDER: "Calls to `Linearizer::plain_order` — a full topological sort each.",
    confirmed_view = CONFIRMED_VIEW: "Calls to `Linearizer::confirmed_view` (and so to `finalized`).",
    confirmed_view_resumed = CONFIRMED_VIEW_RESUMED: "Those answered from retained state instead of from scratch.",
    shifts = SHIFTS: "`shift_once` drives — each one asks the confirmation predicates over the frontier.",
    is_confirmed = IS_CONFIRMED: "Calls to the confirmation predicate.",
    sees = SEES: "Calls to `Linearizer::sees`.",
    sees_steps = SEES_STEPS: "Edges walked by `sees` — what asking whether one node sees another really costs.",
    clock = CLOCK: "Calls to `Linearizer::clock`.",
    clock_cached = CLOCK_CACHED: "Those answered from the per-node clock cache.",
    clock_steps = CLOCK_STEPS: "Nodes visited building a clock that was not cached.",
}

pub(crate) fn order() {
    ORDER.fetch_add(1, Relaxed);
}
pub(crate) fn plain_order() {
    PLAIN_ORDER.fetch_add(1, Relaxed);
}
pub(crate) fn confirmed_view(resumed: bool) {
    CONFIRMED_VIEW.fetch_add(1, Relaxed);
    if resumed {
        CONFIRMED_VIEW_RESUMED.fetch_add(1, Relaxed);
    }
}
pub(crate) fn shift() {
    SHIFTS.fetch_add(1, Relaxed);
}
pub(crate) fn is_confirmed() {
    IS_CONFIRMED.fetch_add(1, Relaxed);
}
pub(crate) fn sees(steps: u64) {
    SEES.fetch_add(1, Relaxed);
    SEES_STEPS.fetch_add(steps, Relaxed);
}
pub(crate) fn clock(steps: u64) {
    CLOCK.fetch_add(1, Relaxed);
    CLOCK_STEPS.fetch_add(steps, Relaxed);
}
pub(crate) fn clock_cached() {
    CLOCK.fetch_add(1, Relaxed);
    CLOCK_CACHED.fetch_add(1, Relaxed);
}
