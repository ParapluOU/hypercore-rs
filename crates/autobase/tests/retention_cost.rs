//! What the retention is for, counted: asking again costs no replay of the log.
//!
//! The work counters are **process-global**, so a test that reads them must not share
//! a process with another test that drives a linearizer — cargo runs a binary's tests
//! in parallel threads and the counts would interleave. Hence its own test binary;
//! the correctness properties live in `retained.rs`.

use std::collections::BTreeSet;

use autobase::{Linearizer, NodeId, WriterKey};

/// SplitMix64 — seeded, so a failure is a permanent repro.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.below(den) < num
    }
}

fn wkey(i: usize) -> WriterKey {
    [(i as u8) + 1; 32]
}

/// Cooperative-to-partitioned DAG generation, as in `retained.rs`: each node references
/// (and retires) each live cross-writer tail with chance `ref_num/ref_den`.
fn gen(writers: usize, nodes: usize, ref_num: usize, ref_den: usize, rng: &mut Rng) -> Vec<(NodeId, Vec<NodeId>)> {
    let keys: Vec<WriterKey> = (0..writers).map(wkey).collect();
    let mut next_seq = vec![0u64; writers];
    let mut tails: BTreeSet<NodeId> = BTreeSet::new();
    let mut steps = Vec::with_capacity(nodes);

    while steps.len() < nodes {
        let wi = rng.below(writers);
        let (key, seq) = (keys[wi], next_seq[wi]);
        let node = NodeId::new(key, seq);
        let mut cross = Vec::new();
        for t in tails.iter() {
            if t.key != key && rng.chance(ref_num, ref_den) {
                cross.push(*t);
            }
        }
        next_seq[wi] = seq + 1;
        for t in &cross {
            if rng.chance(ref_num, ref_den) {
                tails.remove(t);
            }
        }
        if seq > 0 && rng.chance(ref_num, ref_den) {
            tails.remove(&NodeId::new(key, seq - 1));
        }
        tails.insert(node);
        steps.push((node, cross));
    }
    steps
}

/// What the retention is for: asking does not cost a replay of the log. Over a run of
/// 400 nodes queried after every one, the confirmation machine's `shift` drives must
/// stay proportional to the nodes confirmed — not to nodes × asks. (Counted, not timed,
/// so the assertion does not depend on the machine.)
#[test]
fn asking_again_costs_no_replay() {
    let mut rng = Rng(42);
    let steps = gen(3, 400, 1, 1, &mut rng);
    let mut lin = Linearizer::with_indexers((0..3).map(wkey));

    let before = autobase::metrics::snapshot();
    for (node, cross) in &steps {
        lin.add(*node, cross).expect("a causal delivery");
        // Several asks per node, as a host loop makes: each must be nearly free.
        for _ in 0..4 {
            let _ = lin.finalized();
            let _ = lin.order();
        }
    }
    let did = autobase::metrics::snapshot().since(&before);

    let confirmed = lin.finalized().len() as u64;
    assert!(confirmed > 0, "the run confirmed nothing, so there is nothing to measure");
    // A replay per ask would be ~400 nodes x 2000 asks of shift drives; proportional to
    // what was confirmed is a few per node.
    assert!(
        did.shifts < 20 * (steps.len() as u64),
        "the confirmation machine was replayed: {} shift drives over {} nodes and {} asks",
        did.shifts,
        steps.len(),
        did.confirmed_view
    );
    // And no reachability question walked the closure: the clocks answer them.
    assert_eq!(did.sees_steps, 0, "a `sees` walked the DAG instead of reading a clock");
    assert_eq!(did.clock, did.clock_cached, "a clock was built instead of read from the cache");
}
