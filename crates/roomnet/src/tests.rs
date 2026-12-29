//! Unit tests for the sans-IO `Room` core (single-room, no transport).

use codec::Codec;
use hypercore::Hypercore;
use identity::SecretKey;
use storage::MemoryStore;

use crate::config::RoomConfig;
use crate::entry::{Entry, EntryCodec};
use crate::room::Room;
use crate::store::MemStoreFactory;
use crate::sync::SyncMessage;
use crate::testkit::{del, put, verdict, CounterProjection, KeyAuthority, KvProjection};
use crate::wire;
use autobase::NodeId;

fn seed(n: u8) -> SecretKey {
    SecretKey::from_seed(&[n; 32])
}

#[test]
fn wire_round_trips_every_message_including_a_real_block() {
    // Mint a genuine signed head + Merkle proof from a hypercore.
    let mut hc = Hypercore::new(seed(1), EntryCodec, MemoryStore::new());
    hc.append(&Entry::new(vec![], b"op-payload".to_vec())).unwrap();
    let writer = hc.public_key().to_bytes();
    let head = hc.head().unwrap().clone();
    let bytes = hc.block(0).unwrap().unwrap();
    let proof = hc.proof(0).unwrap();

    let msgs = [
        SyncMessage::Head { writer, head: head.clone() },
        SyncMessage::Have { writer, length: 7 },
        SyncMessage::Want { writer, start: 2, end: 9 },
        SyncMessage::Block { writer, head, index: 0, bytes, proof },
    ];
    for m in msgs {
        let encoded = wire::encode(&m);
        assert_eq!(wire::decode(&encoded).unwrap(), m, "wire round-trips {m:?}");
    }
    // A truncated buffer is a clean error, not a panic.
    assert!(wire::decode(&[0u8]).is_err(), "short buffer rejected");
}

#[test]
fn entry_round_trips_through_its_codec() {
    let e = Entry::new(
        vec![NodeId::new([7; 32], 3), NodeId::new([9; 32], 0)],
        b"payload-bytes".to_vec(),
    );
    let bytes = EntryCodec.encode(&e);
    assert_eq!(EntryCodec.decode(&bytes).unwrap(), e, "Entry survives encode/decode");
}

#[test]
fn local_append_is_reflected_in_the_live_snapshot() {
    let cfg = RoomConfig::original(seed(2), vec![]);
    let mut room = Room::open(cfg, MemStoreFactory, KvProjection::new()).unwrap();

    room.local_append(&put(b"k", b"v")).unwrap();
    assert_eq!(
        room.snapshot_live().get(b"k".as_slice()).map(Vec::as_slice),
        Some(b"v".as_slice()),
        "a just-appended PUT is visible optimistically"
    );

    room.local_append(&del(b"k")).unwrap();
    assert!(
        room.snapshot_live().get(b"k".as_slice()).is_none(),
        "a following DEL is visible optimistically"
    );
}

#[test]
fn without_indexers_nothing_finalizes_but_live_reflects_everything() {
    let cfg = RoomConfig::original(seed(3), vec![]);
    let mut room = Room::open(cfg, MemStoreFactory, KvProjection::new()).unwrap();

    room.local_append(&put(b"a", b"1")).unwrap();
    room.local_append(&put(b"b", b"2")).unwrap();

    assert_eq!(room.finalized_len(), 0, "no indexers ⇒ no quorum ⇒ nothing finalizes");
    assert!(room.snapshot_finalized().is_empty(), "finalized view is empty");
    assert_eq!(room.snapshot_live().len(), 2, "live view holds both ops");
    assert!(room.poll_finalized().is_empty(), "no finalized deltas to drain");
}

#[test]
fn finalized_deltas_are_per_mutation_and_contiguous() {
    // A single writer that is its own sole indexer finalizes a growing prefix.
    let a = seed(1);
    let ak = a.public().to_bytes();
    let cfg = RoomConfig::original(a, vec![ak]);
    let mut room = Room::open(cfg, MemStoreFactory, CounterProjection::default()).unwrap();

    let mut drained_versions = Vec::new();
    for i in 0..8u64 {
        room.local_append(&[i as u8]).unwrap();
        for f in room.poll_finalized() {
            drained_versions.push(f.version);
        }
    }

    let fin = room.finalized_len();
    assert!(fin >= 1, "a self-indexing writer must finalize a prefix (got {fin})");
    // Exactly one Finalized per finalized mutation, in order, never coalesced.
    let expected: Vec<u64> = (1..=fin as u64).collect();
    assert_eq!(drained_versions, expected, "one finalized delta per mutation, contiguous");
    // The counter projection folded exactly the finalized mutations.
    assert_eq!(*room.snapshot_finalized(), fin as u64, "finalized fold count matches");
}

/// The RELAY (homeserver) path, star topology: A and B never talk directly — every
/// frame goes through R. Proves the three relay primitives together:
///
/// 1. a fresh room's `announce()` is non-empty (the zero-length `Have` **hello** a
///    connection-oriented transport needs to register a silent joiner);
/// 2. `announce()` advertises REPLICATED writers (so a late joiner learns, from R
///    alone, that writer A exists);
/// 3. the `Want` arm re-serves a replicated writer's verified blocks (so B pulls
///    A's log *through* R, verifying against A's own signed head).
///
/// Plus the checkpoint regression: two Originals must not ping-pong checkpoints
/// forever (a peer's EMPTY checkpoint block is not itself checkpoint-worthy).
#[test]
fn late_joiner_converges_through_a_relay_it_never_shared_a_frame_with() {
    let (a, r, b) = (seed(11), seed(12), seed(13));
    let (ak, rk, bk) = (a.public().to_bytes(), r.public().to_bytes(), b.public().to_bytes());

    // Every participant is an Original self-indexer — exactly the browser/homeserver
    // shape (the node auto-hosts; each browser hosts its own session's room).
    let mut ra = Room::open(RoomConfig::original(a, vec![ak]), MemStoreFactory, KvProjection::new()).unwrap();
    let mut rr = Room::open(RoomConfig::original(r, vec![rk]), MemStoreFactory, KvProjection::new()).unwrap();
    let mut rb = Room::open(RoomConfig::original(b, vec![bk]), MemStoreFactory, KvProjection::new()).unwrap();

    // (1) A fresh, empty room still announces — the hello.
    let hello = rb.announce();
    assert!(
        !hello.is_empty(),
        "an empty room's announce must be non-empty (the hello a WS relay registers by)"
    );

    // A edits, then syncs with R ONLY (B is not even connected yet).
    ra.local_append(&put(b"riff", b"E5-A5-D5")).unwrap();
    let mut inbox_r: Vec<SyncMessage> = ra.announce().into_iter().map(|o| o.msg).collect();
    let mut inbox_a: Vec<SyncMessage> = Vec::new();
    for _ in 0..8 {
        let to_r = std::mem::take(&mut inbox_r);
        for m in to_r {
            for o in rr.on_inbound(ak, m).unwrap() {
                inbox_a.push(o.msg);
            }
        }
        let to_a = std::mem::take(&mut inbox_a);
        for m in to_a {
            for o in ra.on_inbound(rk, m).unwrap() {
                inbox_r.push(o.msg);
            }
        }
    }
    assert_eq!(
        rr.snapshot_live().get(b"riff".as_slice()).map(Vec::as_slice),
        Some(b"E5-A5-D5".as_slice()),
        "the relay replicated + folded A's op"
    );

    // (2) B joins LATE: R's announce must advertise writer A (a replicated writer).
    let adverts = rr.announce();
    assert!(
        adverts.iter().any(|o| matches!(o.msg, SyncMessage::Have { writer, length } if writer == ak && length == 1)),
        "the relay's announce advertises the replicated writer it can serve"
    );

    // (3) Deliver R's adverts to B; B Wants writer A FROM R; R re-serves A's block.
    let mut inbox_r2: Vec<SyncMessage> = Vec::new();
    for o in adverts {
        for reply in rb.on_inbound(rk, o.msg).unwrap() {
            inbox_r2.push(reply.msg);
        }
    }
    assert!(!inbox_r2.is_empty(), "B wants the advertised writer");
    let mut inbox_b: Vec<SyncMessage> = Vec::new();
    for m in inbox_r2 {
        for o in rr.on_inbound(bk, m).unwrap() {
            inbox_b.push(o.msg);
        }
    }
    for m in inbox_b {
        rb.on_inbound(rk, m).unwrap();
    }
    assert_eq!(
        rb.snapshot_live().get(b"riff".as_slice()).map(Vec::as_slice),
        Some(b"E5-A5-D5".as_slice()),
        "the late joiner converged on A's edit through the relay alone"
    );

    // Checkpoint regression: R (holding A's real op) may checkpoint once; but A,
    // whose only pending peer entries would be empty checkpoints, must NOT answer
    // with a checkpoint of its own (else the two Originals ping-pong forever).
    if rr.needs_checkpoint() {
        let outs = rr.checkpoint().unwrap();
        for o in outs {
            if let SyncMessage::Head { .. } | SyncMessage::Have { .. } = o.msg {
                for reply in ra.on_inbound(rk, o.msg.clone()).unwrap() {
                    // A pulls R's checkpoint block.
                    for served in rr.on_inbound(ak, reply.msg).unwrap() {
                        ra.on_inbound(rk, served.msg).unwrap();
                    }
                }
            }
        }
    }
    assert!(
        !ra.needs_checkpoint(),
        "a peer's empty checkpoint must not trigger a counter-checkpoint (ping-pong)"
    );
}

/// A homeserver must acknowledge the newest peer entry, then stop producing
/// reference-only checkpoints once the entire batch has finalized.
#[test]
fn hosted_indexer_settles_after_a_peer_batch() {
    let host = seed(71);
    let peer = seed(72);
    let hk = host.public().to_bytes();
    let pk = peer.public().to_bytes();
    let mut hosted = Room::open(
        RoomConfig::original(host, vec![hk]),
        MemStoreFactory,
        KvProjection::new(),
    ).unwrap();
    let mut client = Room::open(
        RoomConfig::original(peer, vec![hk]),
        MemStoreFactory,
        KvProjection::new(),
    ).unwrap();
    for value in 0..5 {
        client.local_append(&put(b"selected-beat", &[value])).unwrap();
    }
    let mut to_host: Vec<_> = client.announce().into_iter().map(|o| o.msg).collect();
    let mut to_peer = Vec::new();
    for _ in 0..8 {
        for msg in std::mem::take(&mut to_host) {
            to_peer.extend(hosted.on_inbound(pk, msg).unwrap().into_iter().map(|o| o.msg));
        }
        for msg in std::mem::take(&mut to_peer) {
            to_host.extend(client.on_inbound(hk, msg).unwrap().into_iter().map(|o| o.msg));
        }
    }
    assert_eq!(hosted.snapshot_live().get(b"selected-beat".as_slice()), Some(&vec![4]));
    for _ in 0..12 {
        hosted.checkpoint().unwrap();
    }
    assert!(!hosted.needs_checkpoint(),
        "a finite peer edit batch must not create an unbounded checkpoint stream");
    assert_eq!(hosted.snapshot_finalized().get(b"selected-beat".as_slice()), Some(&vec![4]),
        "the host must confirm the latest peer entry, not only its root");
}

#[test]
fn rejoined_writer_recovers_its_authenticated_missing_suffix_before_appending() {
    let identity = seed(81);
    let key = identity.public().to_bytes();
    let mut original = Room::open(
        RoomConfig::original(identity.clone(), vec![key]),
        MemStoreFactory,
        KvProjection::new(),
    )
    .unwrap();
    let mut rejoined = Room::open(
        RoomConfig::original(identity, vec![key]),
        MemStoreFactory,
        KvProjection::new(),
    )
    .unwrap();
    // Identical root represents the last persisted writer prefix, not a new fork.
    for room in [&mut original, &mut rejoined] {
        room.local_append(&put(b"beat", b"quarter")).unwrap();
    }
    let stale = rejoined.snapshot_feeds().unwrap()[0].head.clone();
    original.local_append(&put(b"beat", b"eighth")).unwrap();
    original
        .local_append(&put(b"second", b"sixteenth"))
        .unwrap();
    let head = original.snapshot_feeds().unwrap()[0].head.clone();
    let wants = rejoined
        .on_inbound(
            [82; 32],
            SyncMessage::Head {
                writer: key,
                head: head.clone(),
            },
        )
        .unwrap();
    // A peer's first frame is greeted with an advert addressed to it, so what is
    // asserted here is the `Want` among the outbounds, not how many there are.
    let wants: Vec<_> = wants
        .into_iter()
        .filter(|out| matches!(out.msg, SyncMessage::Want { .. }))
        .collect();
    assert_eq!(
        wants.len(),
        1,
        "same-identity rejoin must pull its missing signed suffix"
    );
    assert!(
        rejoined.local_append(&put(b"fork", b"forbidden")).is_err(),
        "cannot append while advertised own history is missing"
    );
    let mut blocks = original.on_inbound(key, wants[0].msg.clone()).unwrap();
    blocks.reverse(); // verified suffix delivery need not be in order
    rejoined
        .on_inbound(
            [82; 32],
            SyncMessage::Head {
                writer: key,
                head: stale.clone(),
            },
        )
        .unwrap();
    let mut tampered = blocks[0].msg.clone();
    if let SyncMessage::Block { bytes, .. } = &mut tampered {
        bytes[0] ^= 1;
    }
    assert!(rejoined.on_inbound([82; 32], tampered).is_err());
    assert_eq!(rejoined.writer_lengths()[&key], 1);
    let duplicate = blocks[0].msg.clone();
    rejoined.on_inbound([82; 32], duplicate.clone()).unwrap();
    rejoined.on_inbound([82; 32], duplicate).unwrap();
    assert!(
        rejoined.local_append(&[]).is_err(),
        "partial recovery remains gated"
    );
    for block in blocks {
        rejoined.on_inbound([82; 32], block.msg).unwrap();
    }
    assert_eq!(rejoined.snapshot_live(), original.snapshot_live());
    assert_eq!(
        rejoined.snapshot_feeds().unwrap()[0].blocks,
        original.snapshot_feeds().unwrap()[0].blocks,
        "signed bytes preserved"
    );
    assert_eq!(rejoined.snapshot_feeds().unwrap()[0].head, head);
    rejoined
        .on_inbound(
            [82; 32],
            SyncMessage::Head {
                writer: key,
                head: stale,
            },
        )
        .unwrap();
    rejoined.local_append(&put(b"continued", b"yes")).unwrap();
    assert_eq!(rejoined.writer_lengths()[&key], 4);
}

#[test]
fn own_feed_conflicting_prefix_never_promotes_or_reenables_writes() {
    let identity = seed(85);
    let key = identity.public().to_bytes();
    let mut trusted = Room::open(
        RoomConfig::original(identity.clone(), vec![key]),
        MemStoreFactory,
        KvProjection::new(),
    )
    .unwrap();
    let mut conflict = Room::open(
        RoomConfig::original(identity, vec![key]),
        MemStoreFactory,
        KvProjection::new(),
    )
    .unwrap();
    trusted.local_append(&put(b"beat", b"trusted")).unwrap();
    conflict.local_append(&put(b"beat", b"fork")).unwrap();
    let same_length = conflict.snapshot_feeds().unwrap()[0].head.clone();
    assert!(trusted
        .on_inbound(
            key,
            SyncMessage::Head {
                writer: key,
                head: same_length
            }
        )
        .is_err());
    let before = trusted.snapshot_feeds().unwrap();
    conflict.local_append(&put(b"beat", b"later")).unwrap();
    let head = conflict.snapshot_feeds().unwrap()[0].head.clone();
    let want = trusted
        .on_inbound(key, SyncMessage::Head { writer: key, head })
        .unwrap();
    let want = want
        .iter()
        .find(|out| matches!(out.msg, SyncMessage::Want { .. }))
        .expect("the trusted room asks for the conflicting suffix");
    // Only the blocks of the conflicting suffix are what must be refused; the
    // greeting that first contact also produces is not a block.
    let served = conflict.on_inbound(key, want.msg.clone()).unwrap();
    let blocks: Vec<_> = served
        .into_iter()
        .filter(|out| matches!(out.msg, SyncMessage::Block { .. }))
        .collect();
    assert!(!blocks.is_empty(), "the conflicting room serves the suffix it was asked for");
    for block in blocks {
        assert!(trusted.on_inbound(key, block.msg).is_err());
    }
    assert_eq!(trusted.snapshot_feeds().unwrap()[0].head, before[0].head);
    assert_eq!(
        trusted.snapshot_feeds().unwrap()[0].blocks,
        before[0].blocks
    );
    assert_eq!(
        trusted.snapshot_live().get(b"beat".as_slice()),
        Some(&b"trusted".to_vec())
    );
    assert!(trusted.local_append(&[]).is_err());
    assert!(!trusted.needs_checkpoint());
}

// ---- reconfiguration (ADR-0048) ---------------------------------------------

#[test]
fn after_a_handover_the_old_indexer_finalizes_nothing() {
    let a = seed(81);
    let ak = a.public().to_bytes();
    let bk = seed(82).public().to_bytes();
    let mut room = Room::open(RoomConfig::original(a, vec![ak]), MemStoreFactory, KvProjection::new()).unwrap();
    for value in 0..3 {
        room.local_append(&put(b"k", &[value])).unwrap();
    }
    let through = room.finalized_len();
    assert!(through >= 1);
    let reconfigured = room.reconfigure(through, vec![bk]).unwrap();
    assert_eq!((reconfigured.kept, reconfigured.dropped), (through, 0));
    room.local_append(&put(b"k", &[9])).unwrap();
    room.checkpoint().unwrap();
    assert_eq!(room.finalized_len(), through, "a's own entries no longer finalize: it is fenced");
    assert_eq!(room.snapshot_live().get(b"k".as_slice()), Some(&vec![9]), "but they stand in the live view");
    assert!(!room.needs_checkpoint(), "a fenced writer is no indexer: it does not checkpoint");
}

#[test]
fn a_reconfiguration_below_what_was_finalized_refolds_from_the_base() {
    let a = seed(83);
    let ak = a.public().to_bytes();
    let bk = seed(84).public().to_bytes();
    let mut room = Room::open(RoomConfig::original(a, vec![ak]), MemStoreFactory, KvProjection::new()).unwrap();
    for value in 0..6 {
        room.local_append(&put(&[b'k', value], &[value])).unwrap();
    }
    let finalized = room.finalized_len();
    assert!(finalized >= 4, "a self-indexing writer finalizes its prefix ({finalized})");
    // the anchor the new committee takes over from is behind what the old one finalized
    let reconfigured = room.reconfigure(2, vec![bk]).unwrap();
    assert_eq!(reconfigured, crate::room::Reconfigured { kept: 2, dropped: finalized - 2 });
    assert_eq!(room.finalized_len(), 2);
    assert_eq!(room.snapshot_finalized().len(), 2, "the finalized state is the base's, refolded");
    assert_eq!(room.snapshot_live().len(), 6, "every entry still stands in the live view");
    assert!(matches!(room.reconfigure(1, vec![bk]), Err(crate::room::Error::Reconfigure(autobase::ReconfigureError::BaseShrinks))));
}

#[test]
fn a_new_committee_takes_over_and_both_replicas_converge() {
    let host = seed(85);
    let next = seed(86);
    let (hk, nk) = (host.public().to_bytes(), next.public().to_bytes());
    let mut a = Room::open(RoomConfig::original(host, vec![hk]), MemStoreFactory, KvProjection::new()).unwrap();
    let mut b = Room::open(RoomConfig::original(next, vec![hk]), MemStoreFactory, KvProjection::new()).unwrap();
    let pump = |a: &mut Room<MemStoreFactory, KvProjection>, b: &mut Room<MemStoreFactory, KvProjection>| {
        let mut to_a: Vec<_> = b.announce().into_iter().map(|o| o.msg).collect();
        let mut to_b: Vec<_> = a.announce().into_iter().map(|o| o.msg).collect();
        for _ in 0..10 {
            for msg in std::mem::take(&mut to_a) {
                to_b.extend(a.on_inbound(nk, msg).unwrap().into_iter().map(|o| o.msg));
            }
            for msg in std::mem::take(&mut to_b) {
                to_a.extend(b.on_inbound(hk, msg).unwrap().into_iter().map(|o| o.msg));
            }
            for out in a.checkpoint().unwrap() {
                to_b.push(out.msg);
            }
            for out in b.checkpoint().unwrap() {
                to_a.push(out.msg);
            }
        }
    };
    // term 1: the host indexes; b writes
    for value in 0..3 {
        b.local_append(&put(b"k", &[value])).unwrap();
    }
    pump(&mut a, &mut b);
    let through = a.finalized_len();
    assert!(through >= 3, "the host confirmed b's entries ({through})");
    assert_eq!(b.finalized_len(), through, "b sees the host's confirmations");
    // term 2: b's committee; both reconfigure onto the anchored head
    a.reconfigure(through, vec![nk]).unwrap();
    b.reconfigure(through, vec![nk]).unwrap();
    a.local_append(&put(b"k", &[7])).unwrap();
    pump(&mut a, &mut b);
    assert!(a.finalized_len() > through, "the new committee confirmed the host's later entry");
    assert_eq!(a.snapshot_finalized(), b.snapshot_finalized(), "both replicas converge");
    assert_eq!(a.snapshot_finalized().get(b"k".as_slice()), Some(&vec![7]));
}


// ---- ported from an earlier branch: frontier linking and non-indexer finality ----

/// Deliver every network-bound Outbound between two rooms until quiescent.
/// `Fanout::Clients` is a local push, not network traffic.
fn pump2<P: crate::projection::Projection + Clone>(
    a: &mut Room<MemStoreFactory, P>,
    a_id: [u8; 32],
    b: &mut Room<MemStoreFactory, P>,
    b_id: [u8; 32],
    outs: Vec<(bool, Vec<crate::room::Outbound>)>,
) {
    use crate::room::Fanout;
    let mut pending = outs;
    while let Some((from_a, outs)) = pending.pop() {
        for out in outs {
            match out.to {
                Fanout::Clients => continue,
                Fanout::Gossip | Fanout::Peer(_) => {
                    let (target, source) = if from_a { (&mut *b, a_id) } else { (&mut *a, b_id) };
                    let more = target.on_inbound(source, out.msg).unwrap();
                    pending.push((!from_a, more));
                }
            }
        }
    }
}

#[test]
fn appends_after_sync_order_after_what_they_saw() {
    // "I replied after seeing your write" must hold in the linearized order for
    // BOTH replicas, regardless of which writer key sorts first: local appends
    // link the DAG frontier (upstream getHeads()), not the roots.
    let (a, b) = (seed(1), seed(2));
    let (ak, bk) = (a.public().to_bytes(), b.public().to_bytes());
    let indexers = vec![ak, bk];
    let mut ra = Room::open(RoomConfig::original(a, indexers.clone()), MemStoreFactory, KvProjection::new()).unwrap();
    let mut rb = Room::open(RoomConfig::original(b, indexers), MemStoreFactory, KvProjection::new()).unwrap();

    // Whoever has the LARGER key writes first — under root-linking, the other
    // side's later reply would have tiebroken *before* this write.
    let (first, first_id, second, second_id) =
        if ak > bk { (&mut ra, ak, &mut rb, bk) } else { (&mut rb, bk, &mut ra, ak) };

    let outs = first.local_append(&put(b"k", b"first")).unwrap();
    pump2(first, first_id, second, second_id, vec![(true, outs)]);

    // `second` has replicated the write; its overwrite is causally later.
    let outs = second.local_append(&put(b"k", b"second")).unwrap();
    pump2(first, first_id, second, second_id, vec![(false, outs)]);

    for room in [&*first, &*second] {
        assert_eq!(
            room.snapshot_live().get(b"k".as_slice()).map(Vec::as_slice),
            Some(b"second".as_slice()),
            "the causally-later overwrite wins on both replicas"
        );
    }
}

#[test]
fn non_indexer_writes_finalize_once_an_indexer_references_them() {
    // A non-indexing writer (e.g. a browser client) appends; the sole indexer
    // then appends something. The indexer's entry links the frontier, so it
    // causally sees — and thereby confirms — the client's entry.
    let (idx, client) = (seed(3), seed(4));
    let idx_key = idx.public().to_bytes();
    let indexers = vec![idx_key];
    let mut ri = Room::open(RoomConfig::original(idx, indexers.clone()), MemStoreFactory, KvProjection::new()).unwrap();
    let mut rc = Room::open(RoomConfig::original(client, indexers), MemStoreFactory, KvProjection::new()).unwrap();
    let client_key = rc.local_key();

    let outs = rc.local_append(&put(b"from-client", b"1")).unwrap();
    pump2(&mut ri, idx_key, &mut rc, client_key, vec![(false, outs)]);

    // Not yet confirmed: no indexer entry references it.
    assert!(ri.snapshot_finalized().get(b"from-client".as_slice()).is_none());

    let outs = ri.local_append(&put(b"from-indexer", b"2")).unwrap();
    pump2(&mut ri, idx_key, &mut rc, client_key, vec![(true, outs)]);

    for room in [&ri, &rc] {
        assert_eq!(
            room.snapshot_finalized().get(b"from-client".as_slice()).map(Vec::as_slice),
            Some(b"1".as_slice()),
            "the client's entry is finalized on both replicas"
        );
    }
}

/// A gated pair: `authority` is the sole indexer and the room's authority; `client`
/// is an ordinary writer. Returns `(authority room, its key, client room, its key)`.
fn gated_pair(
    authority: u8,
    client: u8,
) -> (Room<MemStoreFactory, KvProjection>, [u8; 32], Room<MemStoreFactory, KvProjection>, [u8; 32]) {
    let (s, c) = (seed(authority), seed(client));
    let sk = s.public().to_bytes();
    let gate = || Some(std::sync::Arc::new(KeyAuthority::new([sk])) as std::sync::Arc<dyn crate::Authority>);
    let mut rs = Room::open(RoomConfig::original(s, vec![sk]), MemStoreFactory, KvProjection::new()).unwrap();
    rs.set_authority(gate()).unwrap();
    let mut rc = Room::open(RoomConfig::original(c, vec![sk]), MemStoreFactory, KvProjection::new()).unwrap();
    rc.set_authority(gate()).unwrap();
    let ck = rc.local_key();
    (rs, sk, rc, ck)
}

fn value<'a>(state: &'a std::collections::BTreeMap<Vec<u8>, Vec<u8>>, key: &[u8]) -> Option<&'a [u8]> {
    state.get(key).map(Vec::as_slice)
}

#[test]
fn a_gated_entry_waits_for_the_authority_and_is_shown_optimistically() {
    let (mut rs, sk, mut rc, ck) = gated_pair(21, 22);

    let outs = rc.local_append(&put(b"k", b"from-client")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let entry = NodeId::new(ck, 0);

    // Unsettled: no effect on the finalized state anywhere, but the live view shows it.
    for room in [&rs, &rc] {
        assert!(value(room.snapshot_finalized(), b"k").is_none(), "an unsettled entry takes no finalized effect");
        assert_eq!(value(room.snapshot_live(), b"k"), Some(b"from-client".as_slice()), "it is shown optimistically");
    }

    // The authority accepts it: it takes effect on both replicas.
    let outs = rs.local_append(&verdict(&[entry], &[])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    for room in [&rs, &rc] {
        assert_eq!(value(room.snapshot_finalized(), b"k"), Some(b"from-client".as_slice()), "accepted entry is finalized");
        assert!(room.awaiting().is_empty(), "nothing is left waiting");
        assert!(!room.is_refused(&entry), "an accepted entry is not refused");
    }
}

#[test]
fn a_refused_entry_never_takes_effect_on_any_replica() {
    let (mut rs, sk, mut rc, ck) = gated_pair(23, 24);

    let outs = rc.local_append(&put(b"k", b"unwanted")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let entry = NodeId::new(ck, 0);
    assert_eq!(value(rc.snapshot_live(), b"k"), Some(b"unwanted".as_slice()), "shown optimistically before the verdict");

    let outs = rs.local_append(&verdict(&[], &[entry])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);

    for room in [&rs, &rc] {
        assert!(value(room.snapshot_finalized(), b"k").is_none(), "a refused entry takes no finalized effect");
        assert!(value(room.snapshot_live(), b"k").is_none(), "nor is it shown any more");
        assert!(room.is_refused(&entry), "the refusal is visible to the replica");
        assert!(room.awaiting().is_empty(), "a refused entry is settled");
    }

    // The first verdict stands: accepting it afterwards changes nothing.
    let outs = rs.local_append(&verdict(&[entry], &[])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    for room in [&rs, &rc] {
        assert!(value(room.snapshot_finalized(), b"k").is_none(), "a later verdict does not revive a refused entry");
    }
}

#[test]
fn accepted_entries_take_effect_in_the_order_the_verdict_lists_them() {
    let (mut rs, sk, mut rc, ck) = gated_pair(25, 26);

    let outs = rc.local_append(&put(b"k", b"first")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let outs = rc.local_append(&put(b"k", b"second")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let (first, second) = (NodeId::new(ck, 0), NodeId::new(ck, 1));

    // Listed second-then-first, so "first" is applied last and wins.
    let outs = rs.local_append(&verdict(&[second, first], &[])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    for room in [&rs, &rc] {
        assert_eq!(value(room.snapshot_finalized(), b"k"), Some(b"first".as_slice()), "the verdict's order decides");
    }
}

#[test]
fn an_authoritys_own_entries_need_no_verdict_and_only_it_can_settle() {
    let (mut rs, sk, mut rc, ck) = gated_pair(27, 28);

    // The authority's own op takes effect where it stands.
    let outs = rs.local_append(&put(b"own", b"1")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    let outs = rs.local_append(&put(b"own2", b"2")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    for room in [&rs, &rc] {
        assert_eq!(value(room.snapshot_finalized(), b"own"), Some(b"1".as_slice()), "an authority's op needs no verdict");
    }

    // A client cannot settle its own entry: its verdict-shaped op is just another
    // entry waiting for the authority.
    let outs = rc.local_append(&put(b"k", b"v")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let entry = NodeId::new(ck, 0);
    let outs = rc.local_append(&verdict(&[entry], &[])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let forged = NodeId::new(ck, 1);
    // An authority entry that is not a verdict confirms both without settling them.
    let outs = rs.local_append(&put(b"own3", b"3")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    let outs = rs.local_append(&put(b"own4", b"4")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    for room in [&rs, &rc] {
        assert!(value(room.snapshot_finalized(), b"k").is_none(), "a client's verdict settles nothing");
        assert_eq!(room.awaiting(), [entry, forged].as_slice(), "both client entries wait, in the confirmed order");
    }
}

#[test]
fn a_gated_log_refolds_to_the_same_settled_state() {
    let (mut rs, sk, mut rc, ck) = gated_pair(29, 30);
    let gate = || Some(std::sync::Arc::new(KeyAuthority::new([sk])) as std::sync::Arc<dyn crate::Authority>);

    let outs = rc.local_append(&put(b"kept", b"1")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let outs = rc.local_append(&put(b"dropped", b"2")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let outs = rs.local_append(&verdict(&[NodeId::new(ck, 0)], &[NodeId::new(ck, 1)])).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    let before = rs.snapshot_finalized().clone();
    assert_eq!(value(&before, b"kept"), Some(b"1".as_slice()));
    assert!(value(&before, b"dropped").is_none());

    // Refolding the same log from the start under the same gate — what a reopen
    // does — gives the same state, from the log alone.
    rs.set_authority(gate()).unwrap();
    assert_eq!(rs.snapshot_finalized(), &before, "a refold under the same gate is identical");
    assert!(rs.is_refused(&NodeId::new(ck, 1)), "the refusal is rebuilt from the log");

    // Lifting the gate gives the ungated fold: every entry takes effect where it stands.
    rs.set_authority(None).unwrap();
    assert_eq!(value(rs.snapshot_finalized(), b"dropped"), Some(b"2".as_slice()));
    assert!(!rs.is_gated());
}

#[test]
fn an_op_that_needs_no_verdict_takes_effect_where_it_stands() {
    let (s, c) = (seed(31), seed(32));
    let sk = s.public().to_bytes();
    let gate = || {
        Some(std::sync::Arc::new(KeyAuthority::new([sk]).dels_need_no_verdict()) as std::sync::Arc<dyn crate::Authority>)
    };
    let mut rs = Room::open(RoomConfig::original(s, vec![sk]), MemStoreFactory, KvProjection::new()).unwrap();
    rs.set_authority(gate()).unwrap();
    let mut rc = Room::open(RoomConfig::original(c, vec![sk]), MemStoreFactory, KvProjection::new()).unwrap();
    rc.set_authority(gate()).unwrap();
    let ck = rc.local_key();

    let outs = rs.local_append(&put(b"k", b"v")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    // The client's DEL needs no verdict; its PUT does.
    let outs = rc.local_append(&del(b"k")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    let outs = rc.local_append(&put(b"other", b"1")).unwrap();
    pump2(&mut rs, sk, &mut rc, ck, vec![(false, outs)]);
    // Two more authority entries confirm the client's, settling nothing.
    for key in [b"a".as_slice(), b"b".as_slice()] {
        let outs = rs.local_append(&put(key, b"1")).unwrap();
        pump2(&mut rs, sk, &mut rc, ck, vec![(true, outs)]);
    }
    for room in [&rs, &rc] {
        assert!(value(room.snapshot_finalized(), b"k").is_none(), "the DEL took effect without a verdict");
        assert!(value(room.snapshot_finalized(), b"other").is_none(), "the PUT still waits");
        assert_eq!(room.awaiting(), [NodeId::new(ck, 1)].as_slice(), "only the PUT is waiting");
    }
}

/// Everything `from` would send, delivered to `to`, and the answers back, until quiet.
fn exchange(a: &mut Room<MemStoreFactory, KvProjection>, b: &mut Room<MemStoreFactory, KvProjection>) {
    let (ka, kb) = (a.local_key(), b.local_key());
    let mut queue: std::collections::VecDeque<(bool, SyncMessage)> = a.announce().into_iter().map(|out| (true, out.msg)).collect();
    queue.extend(b.announce().into_iter().map(|out| (false, out.msg)));
    while let Some((to_b, msg)) = queue.pop_front() {
        let answered = if to_b { b.on_inbound(ka, msg) } else { a.on_inbound(kb, msg) };
        queue.extend(answered.unwrap_or_default().into_iter().map(|out| (!to_b, out.msg)));
    }
}

/// A host that lost its log and began again is told from one that went on, at every
/// length of the new log against the one held, and nothing of the new one is folded.
#[test]
fn a_writer_that_began_again_is_noticed_and_one_that_went_on_is_not() {
    let host = || Room::open(RoomConfig::original(seed(1), vec![]), MemStoreFactory, KvProjection::new()).unwrap();
    let key = seed(1).public().to_bytes();
    let client = || Room::open(RoomConfig::original(seed(2), vec![key]), MemStoreFactory, KvProjection::new()).unwrap();
    for held in 1..=9u8 {
        for again in 1..=20u8 {
            let mut first = host();
            for n in 0..held {
                first.local_append(&put(&[n], b"first")).unwrap();
            }
            let mut reader = client();
            exchange(&mut first, &mut reader);
            assert_eq!(reader.writer_lengths().get(&key), Some(&u64::from(held)));
            assert!(reader.restarted().is_empty());

            // It goes on: that is the same log.
            let mut went_on = first;
            went_on.local_append(&put(&[held], b"more")).unwrap();
            exchange(&mut went_on, &mut reader);
            assert!(reader.restarted().is_empty(), "{held} held");
            let before = reader.snapshot_live().clone();

            // Another one under the same key.
            let mut second = host();
            for n in 0..again {
                second.local_append(&put(&[n], b"second")).unwrap();
            }
            exchange(&mut second, &mut reader);
            assert_eq!(reader.restarted().iter().collect::<Vec<_>>(), [&key], "{held} held, {again} anew");
            assert_eq!(reader.snapshot_live(), &before, "{held} held, {again} anew: something of the new log was folded in");
        }
    }
}

/// A peer that was here before and missed something hears of it by asking, and not by
/// its hello, which was answered long ago.
#[test]
fn a_peer_that_came_back_hears_what_it_missed_by_asking() {
    let key = seed(1).public().to_bytes();
    let mut host = Room::open(RoomConfig::original(seed(1), vec![]), MemStoreFactory, KvProjection::new()).unwrap();
    let mut reader = Room::open(RoomConfig::original(seed(2), vec![key]), MemStoreFactory, KvProjection::new()).unwrap();
    let who = seed(2).public().to_bytes();
    host.local_append(&put(b"a", b"1")).unwrap();
    exchange(&mut host, &mut reader);
    // Written while the reader was away.
    host.local_append(&put(b"b", b"2")).unwrap();

    let hello: Vec<crate::Outbound> = reader.announce().into_iter().flat_map(|out| host.on_inbound(who, out.msg).unwrap()).collect();
    assert!(hello.is_empty(), "it was answered before");
    let answer: Vec<crate::Outbound> = reader.ask().into_iter().flat_map(|out| host.on_inbound(who, out.msg).unwrap()).collect();
    let wants: Vec<crate::Outbound> = answer.into_iter().flat_map(|out| reader.on_inbound(key, out.msg).unwrap()).collect();
    for block in wants.into_iter().flat_map(|out| host.on_inbound(who, out.msg).unwrap()).collect::<Vec<_>>() {
        reader.on_inbound(key, block.msg).unwrap();
    }
    assert_eq!(reader.snapshot_live(), host.snapshot_live());
}
