//! The retained state answers exactly what a replay from scratch would.
//!
//! Three things in the linearizer are now kept between calls rather than derived on
//! each one: every node's vector clock (built as the node arrives), reachability read
//! off that clock instead of walked, and the confirmation frontier a
//! [`Linearizer::confirmed_view`] reached. Each is only sound if it agrees with the
//! definition it replaced, so each is checked here against that definition over
//! generated causal DAGs — including partitioned ones, where writers fork and merge.
//!
//! A cache that drifts is worse than a slow one: these are the tests that say it does
//! not.

use std::collections::{BTreeMap, BTreeSet};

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

/// A generated DAG: each node with the cross-writer heads it referenced (the
/// same-writer predecessor is implicit — `Linearizer::add` adds it).
struct Dag {
    steps: Vec<(NodeId, Vec<NodeId>)>,
}

impl Dag {
    /// Every node's full dependency set, as `add` reconstructs it — the definition the
    /// reachability check walks.
    fn deps(&self) -> BTreeMap<NodeId, BTreeSet<NodeId>> {
        self.steps
            .iter()
            .map(|(node, cross)| {
                let mut d: BTreeSet<NodeId> = cross.iter().copied().collect();
                if node.seq > 0 {
                    d.insert(NodeId::new(node.key, node.seq - 1));
                }
                (*node, d)
            })
            .collect()
    }

    fn nodes(&self) -> Vec<NodeId> {
        self.steps.iter().map(|(n, _)| *n).collect()
    }
}

/// `ref_num/ref_den` is the chance of referencing (and of retiring) each live tail:
/// `den/den` is the cooperative regime — every node sees everything so far — and
/// anything less forks the DAG into concurrent branches that merge later.
fn gen(writers: usize, nodes: usize, ref_num: usize, ref_den: usize, rng: &mut Rng) -> Dag {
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

    Dag { steps }
}

/// The DAGs every property below is checked over: cooperative, lightly partitioned and
/// heavily partitioned, at several seeds. `(label, writers, dag)`.
fn corpus() -> Vec<(String, usize, Dag)> {
    let mut out = Vec::new();
    for (num, den, shape) in [(1usize, 1usize, "cooperative"), (3, 4, "lightly partitioned"), (1, 3, "partitioned")] {
        for seed in 1..=3u64 {
            for writers in [1usize, 2, 4] {
                let mut rng = Rng(seed * 7919 + writers as u64);
                out.push((format!("{shape}, {writers} writers, seed {seed}"), writers, gen(writers, 60, num, den, &mut rng)));
            }
        }
    }
    out
}

/// A linearizer over the first `n` nodes of `dag`, with the first writer an indexer (so
/// confirmation runs at all).
fn fed(dag: &Dag, writers: usize, n: usize) -> Linearizer {
    let mut lin = Linearizer::with_indexers((0..writers.min(3)).map(wkey));
    for (node, cross) in dag.steps.iter().take(n) {
        lin.add(*node, cross).expect("the generated order is a causal delivery");
    }
    lin
}

/// Reachability by walking the dependency map — the definition `sees` stands in for.
fn reaches(deps: &BTreeMap<NodeId, BTreeSet<NodeId>>, from: NodeId, to: NodeId) -> bool {
    if from == to {
        return true;
    }
    let mut stack = vec![from];
    let mut seen: BTreeSet<NodeId> = BTreeSet::new();
    while let Some(node) = stack.pop() {
        for d in deps.get(&node).into_iter().flatten() {
            if *d == to {
                return true;
            }
            if seen.insert(*d) {
                stack.push(*d);
            }
        }
    }
    false
}

#[test]
fn clocks_are_the_closure_walked() {
    for (label, writers, dag) in corpus() {
        let lin = fed(&dag, writers, dag.steps.len());
        for node in dag.nodes() {
            assert_eq!(
                lin.clock(&node),
                lin.clock_walked(&node),
                "{label}: the cached clock of {node:?} differs from the closure walked"
            );
        }
    }
}

#[test]
fn sees_agrees_with_a_walk() {
    for (label, writers, dag) in corpus() {
        let lin = fed(&dag, writers, dag.steps.len());
        let deps = dag.deps();
        let nodes = dag.nodes();
        for a in &nodes {
            for b in &nodes {
                assert_eq!(
                    lin.sees(a, b),
                    reaches(&deps, *a, *b),
                    "{label}: sees({a:?}, {b:?}) disagrees with the walk"
                );
            }
        }
    }
}

/// A linearizer asked after every node must answer what one asked only once does. This
/// is the retained confirmation frontier: the resumed view and a replay from scratch
/// agree at **every** prefix, not merely at the end.
#[test]
fn a_resumed_confirmed_view_matches_a_replay() {
    for (label, writers, dag) in corpus() {
        // Asked after every add, so every answer but the first resumes.
        let mut live = Linearizer::with_indexers((0..writers.min(3)).map(wkey));
        for (n, (node, cross)) in dag.steps.iter().enumerate() {
            live.add(*node, cross).expect("a causal delivery");
            let resumed = live.finalized();
            // The same node set in a linearizer that was never asked before.
            let replayed = fed(&dag, writers, n + 1).finalized();
            assert_eq!(resumed, replayed, "{label}: at {} nodes the resumed view differs from a replay", n + 1);
            assert_eq!(live.order(), fed(&dag, writers, n + 1).order(), "{label}: at {} nodes the order differs", n + 1);
        }
    }
}

/// And it only ever extends: what the resumption carries forward is a prefix of what it
/// later answers, so nothing confirmed is ever unconfirmed.
#[test]
fn the_confirmed_view_only_extends() {
    for (label, writers, dag) in corpus() {
        let mut live = Linearizer::with_indexers((0..writers.min(3)).map(wkey));
        let mut before: Vec<NodeId> = Vec::new();
        for (node, cross) in &dag.steps {
            live.add(*node, cross).expect("a causal delivery");
            let now = live.finalized();
            assert!(now.starts_with(&before), "{label}: the confirmed view reordered at {node:?}");
            before = now;
        }
    }
}

/// A reconfiguration moves the base, so the retained frontier must go with it: the view
/// after one starts with the new base and holds every node once.
#[test]
fn a_reconfiguration_discards_the_retained_frontier() {
    for (label, writers, dag) in corpus() {
        if writers < 2 {
            continue;
        }
        let mut lin = fed(&dag, writers, dag.steps.len());
        let confirmed = lin.finalized(); // fills the retained frontier
        if confirmed.len() < 2 {
            continue;
        }
        let through = confirmed.len() / 2;
        let base = confirmed[..through].to_vec();
        // A fresh committee: the second writer alone.
        lin.reconfigure(through, [wkey(1)]).expect("half the confirmed prefix is a legal base");
        let after = lin.finalized();
        assert!(after.starts_with(&base), "{label}: the view after a reconfiguration does not start with its base");
        let unique: BTreeSet<NodeId> = after.iter().copied().collect();
        assert_eq!(unique.len(), after.len(), "{label}: the view after a reconfiguration names a node twice");
    }
}
