//! The `Room` — the shared, sans-IO room-replication unit (Tier 1).
//!
//! One `Room` = one autobase-linearized multiwriter log (one hypercore per
//! writer) + a rolling finalized/live [`Projection`] + the block-sync state
//! machine. It is a **pure state machine**: no async, no transport, no clock. A
//! driver feeds it inbound `(PeerId, SyncMessage)` and ships the [`Outbound`]s it
//! returns; the node and the browser share this exact code.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use autobase::{AddError, Linearizer, NodeId, WriterKey};
use codec::Codec;
use hypercore::{Hypercore, Replica, SignedHead};
use identity::PublicKey;
use storage::Store;

use crate::authority::Authority;
use crate::config::{Origin, RoomConfig};
use crate::entry::{Entry, EntryCodec};
use crate::projection::Projection;
use crate::store::StoreFactory;
use crate::sync::SyncMessage;

/// An opaque peer label the driver maps to a connection. Here it is a peer's
/// writer key, but the core treats it as an opaque routing tag.
pub type PeerId = [u8; 32];

/// The storage error type of a [`StoreFactory`]'s stores.
pub type StoreErr<F> = <<F as StoreFactory>::Store as Store>::Error;

/// A read-only archival snapshot of one writer's feed — its key, signed head, and
/// ordered raw block bytes (the exact bytes appended, i.e. `EntryCodec`-encoded
/// [`Entry`]s). Produced by [`Room::snapshot_feeds`] for a typed history archive that
/// reconstructs + re-authenticates the feed with no live peer.
#[derive(Clone, Debug)]
pub struct FeedSnapshot {
    pub writer: WriterKey,
    pub head: SignedHead,
    pub blocks: Vec<Vec<u8>>,
}

/// Where an [`Outbound`] message should be delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fanout {
    /// Broadcast advert to all room peers (gossip).
    Gossip,
    /// Targeted reply to one peer.
    Peer(PeerId),
    /// Fan out to locally-subscribed clients (Lane 1 — optimistic, immediate).
    Clients,
}

/// A message the driver should send, with its [`Fanout`].
#[derive(Clone, Debug)]
pub struct Outbound {
    pub msg: SyncMessage,
    pub to: Fanout,
}

/// A newly-finalized mutation, surfaced by [`Room::poll_finalized`] for Lane 3.
///
/// One is produced **per finalized mutation** (never coalesced); a throttled
/// driver drains them to the projection sink.
#[derive(Clone, Debug)]
pub struct Finalized {
    pub node: NodeId,
    pub payload: Vec<u8>,
    /// 1-based position of this mutation in the finalized order (its version).
    pub version: u64,
}

/// Errors surfaced by a [`Room`].
#[derive(Debug)]
pub enum Error<SE> {
    /// An error from an underlying hypercore/replica (storage, codec, corruption).
    Hypercore(hypercore::Error<SE>),
    /// A block's bytes did not decode as an [`Entry`].
    Codec(codec::Error),
    /// A writer key was not a valid ed25519 public key.
    BadWriterKey,
    /// An authenticated newer own feed must be recovered before signing again.
    RecoveringOwnFeed,
    /// Some of this writer's own entries wait on remote entries not delivered yet (a
    /// replica was lost or reopened shorter); a new entry would follow them out of order.
    OwnFeedPending,
    /// A [`StoreFactory`] failed to open a writer's store (rendered via `Debug`).
    StoreOpen(String),
    /// A reconfiguration of the indexers was refused (see [`Room::reconfigure`]).
    Reconfigure(autobase::ReconfigureError),
    /// An op was authored into a room this endpoint does not hold, naming it.
    ///
    /// Holding a room is an explicit prior step ([`Driver::host`](crate::Driver::host) /
    /// [`join_remote`](crate::Driver::join_remote)), so this is a mistake in the
    /// caller's sequence and never something the network can cause. It is an error
    /// rather than a silent no-op because the op is an **authored** one: the writer
    /// believes it is in their log, and the only thing that could tell them otherwise
    /// is this.
    NotHeld(crate::server::RoomId),
}

/// What a [`Room::reconfigure`] did to the finalized state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reconfigured {
    /// finalized entries kept (the pinned base, and what still extends it)
    pub kept: usize,
    /// entries the previous indexers had finalized past the base, finalized no more: they
    /// stay in the live view and the new indexers confirm them again
    pub dropped: usize,
}

impl<SE> From<hypercore::Error<SE>> for Error<SE> {
    fn from(e: hypercore::Error<SE>) -> Self {
        Error::Hypercore(e)
    }
}

/// Map a store-factory open error into a roomnet [`Error`] (via its `Debug`).
fn store_open<E: core::fmt::Debug, SE>(e: E) -> Error<SE> {
    Error::StoreOpen(format!("{e:?}"))
}

/// How many peers a room remembers having greeted before it forgets them all.
/// Bounded because the set is grown by whatever connects and a peer id is the
/// sender's own claim (see [`Room::on_inbound`]).
const GREETED_AT_MOST: usize = 4096;

/// A single room: an autobase-ordered multiwriter log with rolling projections.
pub struct Room<F: StoreFactory, P: Projection> {
    local_key: WriterKey,
    origin: Origin,

    /// The one writer this node owns and can *serve* proofs for.
    local: Hypercore<Entry, EntryCodec, F::Store>,
    own_recovery: Option<(SignedHead, BTreeMap<u64, Vec<u8>>)>,
    /// Verify-only replicas of every other writer we have seen.
    remotes: BTreeMap<WriterKey, Replica<Entry, EntryCodec, F::Store>>,
    /// Every peer we have heard from in this room. A peer's *first* frame is its
    /// hello, and is answered with an advert addressed to that peer, so a joiner
    /// converges at once instead of waiting for the driver's cadence
    /// ([`on_inbound`](Self::on_inbound)).
    greeted: BTreeSet<PeerId>,
    factory: F,

    /// The causal DAG + quorum machine.
    lin: Linearizer,
    /// Decoded op payload per delivered node (for projection folds without re-reads).
    payloads: BTreeMap<NodeId, Vec<u8>>,
    /// Blocks accepted into a replica but whose causal deps are not yet present.
    pending: Vec<(NodeId, Entry)>,

    /// Folds the *finalized* order; monotonic. Drives Lane 3 + the queryable snapshot.
    finalized_proj: P,
    /// Recomputed each mutation: finalized state + the speculative tail (optimistic).
    live_proj: P,
    /// How many nodes of `lin.finalized()` have been folded into `finalized_proj`.
    finalized_len: usize,
    /// Finalized mutations not yet drained by [`poll_finalized`].
    finalized_since_poll: Vec<Finalized>,
    /// The projection as the room opened (nothing folded): what a reconfiguration that
    /// drops finalized entries refolds the finalized state from.
    genesis_proj: P,

    /// Set when the room is gated (see [`authority`](crate::authority)).
    authority: Option<Arc<dyn Authority>>,
    /// Finalized entries no authority has settled yet, in the confirmed order.
    awaiting: Vec<NodeId>,
    /// Finalized entries an authority refused.
    refused: BTreeSet<NodeId>,

    /// Writers whose log is another one than we hold: see [`Self::restarted`].
    restarted: BTreeSet<WriterKey>,

    /// Monotone logical activity counter (bumped on every append/ingest). The
    /// driver reads it to time stale-eviction of replicated rooms.
    last_activity: u64,
}

impl<F, P> Room<F, P>
where
    F: StoreFactory,
    P: Projection + Clone,
{
    /// Open a room with this identity, indexer set, storage, and projection.
    ///
    /// Creates the local writer core (fresh here; durable re-open of a persisted
    /// local core and cross-writer resume-from-checkpoint are follow-ons). Remote
    /// writers are learned and pulled on demand as their adverts arrive.
    pub fn open(
        cfg: RoomConfig,
        mut factory: F,
        projection: P,
    ) -> Result<Self, Error<StoreErr<F>>> {
        let RoomConfig {
            identity,
            indexers,
            origin,
        } = cfg;
        let local_key = identity.public().to_bytes();

        // Local writer: reopen its persisted, signed history if present, else fresh.
        let local_store = factory.open(local_key).map_err(store_open)?;
        let local = match Hypercore::open(identity.clone(), EntryCodec, local_store) {
            Ok(core) => core,
            Err(hypercore::Error::NotPersisted) => {
                let store = factory.open(local_key).map_err(store_open)?;
                Hypercore::new(identity, EntryCodec, store)
            }
            Err(e) => return Err(Error::Hypercore(e)),
        };

        let lin = if indexers.is_empty() {
            Linearizer::new()
        } else {
            Linearizer::with_indexers(indexers.iter().copied())
        };

        let mut room = Room {
            local_key,
            origin,
            local,
            own_recovery: None,
            remotes: BTreeMap::new(),
            greeted: BTreeSet::new(),
            factory,
            lin,
            payloads: BTreeMap::new(),
            pending: Vec::new(),
            live_proj: projection.clone(),
            genesis_proj: projection.clone(),
            finalized_proj: projection,
            finalized_len: 0,
            finalized_since_poll: Vec::new(),
            authority: None,
            awaiting: Vec::new(),
            refused: BTreeSet::new(),
            restarted: BTreeSet::new(),
            last_activity: 0,
        };

        // Reopen every *other* persisted writer's replica from local storage — the
        // resume path: the room comes back from disk, no peers required.
        for writer in room.factory.known_writers() {
            if writer == local_key {
                continue;
            }
            let public = PublicKey::from_bytes(&writer).ok_or(Error::BadWriterKey)?;
            let store = room.factory.open(writer).map_err(store_open)?;
            match Replica::open(public, EntryCodec, store) {
                Ok(rep) => {
                    room.remotes.insert(writer, rep);
                }
                Err(hypercore::Error::NotPersisted) => {} // no persisted state yet
                Err(e) => return Err(Error::Hypercore(e)),
            }
        }

        // Rebuild the DAG + projections deterministically from the reopened cores.
        room.replay()?;
        Ok(room)
    }

    /// Gate the room on `authority`'s verdicts (see [`authority`](crate::authority)),
    /// or lift the gate with `None`. The finalized state is refolded from the start
    /// under the new rule, so call this straight after [`open`](Self::open), before
    /// draining [`poll_finalized`](Self::poll_finalized): deltas not yet drained are
    /// dropped, as on a reopen. Every replica of a room must be gated alike.
    pub fn set_authority(&mut self, authority: Option<Arc<dyn Authority>>) -> Result<(), Error<StoreErr<F>>> {
        self.authority = authority;
        self.finalized_proj = self.genesis_proj.clone();
        self.finalized_len = 0;
        self.awaiting.clear();
        self.refused.clear();
        self.advance()?;
        self.finalized_since_poll.clear();
        Ok(())
    }

    /// Is the room gated on an authority's verdicts?
    pub fn is_gated(&self) -> bool {
        self.authority.is_some()
    }

    /// In a gated room: the finalized entries no authority has settled yet, in the
    /// confirmed order — what an authority has left to decide, and what a client may
    /// show as pending. Always empty in a room that is not gated.
    pub fn awaiting(&self) -> &[NodeId] {
        &self.awaiting
    }

    /// In a gated room: did an authority refuse the finalized entry `node`?
    pub fn is_refused(&self, node: &NodeId) -> bool {
        self.refused.contains(node)
    }

    /// This node's writer key.
    pub fn local_key(&self) -> WriterKey {
        self.local_key
    }

    /// Configured confirmation authority, distinct from the set of writers.
    pub fn indexers(&self) -> Vec<WriterKey> {
        self.lin.indexers().into_iter().flatten().copied().collect()
    }

    /// Read-only synchronization counters, without copying blocks or the DAG.
    pub fn writer_lengths(&self) -> BTreeMap<WriterKey, u64> {
        std::iter::once((self.local_key, self.local.len()))
            .chain(
                self.remotes
                    .iter()
                    .map(|(key, replica)| (*key, replica.len())),
            )
            .collect()
    }

    pub fn checkpoint_count(&self) -> usize {
        self.payloads
            .values()
            .filter(|payload| payload.is_empty())
            .count()
    }

    /// The room's provenance/GC policy.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// Logical activity counter — bumped on every local append and remote ingest.
    /// The driver diffs it over time to evict cold *replicated* rooms.
    pub fn last_activity(&self) -> u64 {
        self.last_activity
    }

    /// Number of mutations in the finalized order.
    pub fn finalized_len(&self) -> usize {
        self.finalized_len
    }

    /// The current deterministic linear order of all delivered nodes.
    pub fn order(&self) -> Vec<NodeId> {
        let order = crate::metrics::timing_order(|| self.lin.order());
        crate::metrics::order(order.len() as u64);
        order
    }

    /// The authoritative (finalized) materialized snapshot — what the node API
    /// serves and what Lane 3 persists.
    pub fn snapshot_finalized(&self) -> &P::State {
        self.finalized_proj.snapshot()
    }

    /// The optimistic (live) snapshot — finalized state plus the unconfirmed tail.
    /// What a client renders immediately.
    pub fn snapshot_live(&self) -> &P::State {
        self.live_proj.snapshot()
    }

    /// Append a local op. Signs a new head (durable via the local store — Lane 2),
    /// feeds the linearizer, and returns the outbounds: a gossip [`Head`] advert
    /// and a client fanout of the new block (Lane 1).
    pub fn local_append(&mut self, op: &[u8]) -> Result<Vec<Outbound>, Error<StoreErr<F>>> {
        if self.own_recovery.is_some() {
            return Err(Error::RecoveringOwnFeed);
        }
        let seq = self.local.len();
        if seq > 0 && !self.lin.contains(&NodeId::new(self.local_key, seq - 1)) {
            return Err(Error::OwnFeedPending);
        }
        let heads: Vec<NodeId> = crate::metrics::timing_heads(|| self.lin.heads().into_iter().collect());
        crate::metrics::heads(self.lin.len() as u64);
        let entry = Entry::new(heads.clone(), op.to_vec());
        self.local.append(&entry)?;
        crate::metrics::persist();
        crate::metrics::timing_persist(|| self.local.persist())?; // durable — the local writer survives a restart

        let node = NodeId::new(self.local_key, seq);
        match self.lin.add(node, &heads) {
            Ok(()) | Err(AddError::Duplicate(_)) => {}
            // A local append references only already-delivered heads, so a gap or
            // missing head would be a bug in this room, not a network condition.
            Err(_) => debug_assert!(false, "local append violated causal delivery"),
        }
        self.payloads.insert(node, op.to_vec());
        self.touch();
        self.advance()?;

        let head = self
            .local
            .head()
            .cloned()
            .expect("head exists after append");
        let bytes = self.local.block(seq)?.expect("block exists after append");
        let proof = self.local.proof(seq).expect("proof exists after append");
        Ok(vec![
            Outbound {
                msg: SyncMessage::Head {
                    writer: self.local_key,
                    head: head.clone(),
                },
                to: Fanout::Gossip,
            },
            Outbound {
                msg: SyncMessage::Block {
                    writer: self.local_key,
                    head,
                    index: seq,
                    bytes,
                    proof,
                },
                to: Fanout::Clients,
            },
        ])
    }

    /// Handle one inbound message from `from`. Returns any outbounds to send.
    ///
    /// The **first** frame from a peer is its hello, and is answered with an advert
    /// addressed to it. Without that answer a joiner could only learn what this
    /// room holds from a periodic re-advert — its own zero-length `Have` asks
    /// nothing of anyone (`0 > writer_len` is never true) — which is why the
    /// cadence had to be fast. The answer makes the cadence a safety net instead
    /// of the means of convergence (ADR: "A hello is answered").
    ///
    /// It terminates: our answer is this peer's first frame *from us* only if it
    /// has not heard from us before, so an exchange is at most two rounds.
    ///
    /// Who has been greeted is remembered up to [`GREETED_AT_MOST`] peers and then
    /// forgotten wholesale. The set is grown by whatever connects — a relay sees
    /// every browser that ever reloads — and a peer id in a frame is the sender's
    /// own claim, so it must not be a place a stranger can make the room keep
    /// memory for ever. Forgetting costs one advert per peer that speaks again,
    /// which is the same frame this answers with anyway.
    pub fn on_inbound(
        &mut self,
        from: PeerId,
        msg: SyncMessage,
    ) -> Result<Vec<Outbound>, Error<StoreErr<F>>> {
        let mut out = Vec::new();
        if self.greeted.insert(from) {
            out.extend(self.adverts(Fanout::Peer(from)));
            if self.greeted.len() > GREETED_AT_MOST {
                self.greeted.clear();
                self.greeted.insert(from);
            }
        }
        match msg {
            SyncMessage::Head { writer, head } => {
                if writer == self.local_key {
                    if head.length > self.local.len() {
                        self.begin_own_recovery(&head)?;
                    } else if head.length == self.local.len()
                        && self.local.head().is_some_and(|local| local != &head)
                        && hypercore::verify_signed_head(&self.local.public_key(), &head)
                    {
                        return Err(Error::Hypercore(hypercore::Error::Corrupt));
                    }
                }
                if self.remotes.get(&writer).is_some_and(|held| held.head_of_another_log(&head)) {
                    self.restarted.insert(writer);
                }
                if head.length > self.writer_len(writer) {
                    out.push(Outbound {
                        msg: SyncMessage::Want {
                            writer,
                            start: self.writer_len(writer),
                            end: head.length,
                        },
                        to: Fanout::Peer(from),
                    });
                }
            }
            SyncMessage::Have { writer, length } => {
                if length > self.writer_len(writer) {
                    out.push(Outbound {
                        msg: SyncMessage::Want {
                            writer,
                            start: self.writer_len(writer),
                            end: length,
                        },
                        to: Fanout::Peer(from),
                    });
                }
            }
            SyncMessage::Want { writer, start, end } => {
                // Asked by a peer that came back ([`Room::ask`]) and is not new here,
                // so nothing above has told it what there is.
                if end == u64::MAX && out.is_empty() {
                    out.extend(self.adverts(Fanout::Peer(from)));
                }
                if writer == self.local_key {
                    // Our own log: serve from the local hypercore.
                    if let Some(head) = self.local.head().cloned() {
                        let hi = end.min(self.local.len());
                        for i in start..hi {
                            if let (Some(bytes), Some(proof)) =
                                (self.local.block(i)?, self.local.proof(i))
                            {
                                out.push(Outbound {
                                    msg: SyncMessage::Block {
                                        writer,
                                        head: head.clone(),
                                        index: i,
                                        bytes,
                                        proof,
                                    },
                                    to: Fanout::Peer(from),
                                });
                            }
                        }
                    }
                } else if let Some(rep) = self.remotes.get(&writer) {
                    // A REPLICATED writer's log: re-serve the verified blocks with the
                    // writer's own signed head + our replica-tree proofs — the relay
                    // role (a homeserver forwarding one client's log to another). The
                    // requester verifies against the writer's signature, so the relay
                    // adds no trust. Serve only the fully verified prefix (the head).
                    if let Some(head) = rep.verified_head().cloned() {
                        let hi = end.min(head.length);
                        for i in start..hi {
                            if let (Some(bytes), Some(proof)) = (rep.block(i)?, rep.proof(i)) {
                                out.push(Outbound {
                                    msg: SyncMessage::Block {
                                        writer,
                                        head: head.clone(),
                                        index: i,
                                        bytes,
                                        proof,
                                    },
                                    to: Fanout::Peer(from),
                                });
                            }
                        }
                    }
                }
            }
            SyncMessage::Block {
                writer,
                head,
                index,
                bytes,
                proof,
            } => {
                if writer == self.local_key {
                    self.recover_own_block(&head, index, &bytes, &proof)?;
                } else if self.ingest_remote_block(writer, &head, index, &bytes, &proof)? {
                    self.drain_pending();
                    self.advance()?;
                    // Immediately fan the verified block out to local clients (Lane 1).
                    out.push(Outbound {
                        msg: SyncMessage::Block {
                            writer,
                            head,
                            index,
                            bytes,
                            proof,
                        },
                        to: Fanout::Clients,
                    });
                }
            }
        }
        Ok(out)
    }

    fn begin_own_recovery(&mut self, head: &SignedHead) -> Result<(), Error<StoreErr<F>>> {
        if !hypercore::verify_signed_head(&self.local.public_key(), head)
            || head.fork != self.local.fork()
        {
            return Err(Error::Hypercore(hypercore::Error::Corrupt));
        }
        if let Some((target, _)) = &self.own_recovery {
            if head.length < target.length {
                return Ok(());
            }
            if head.length == target.length {
                return if head == target {
                    Ok(())
                } else {
                    Err(Error::Hypercore(hypercore::Error::Corrupt))
                };
            }
        }
        self.own_recovery = Some((head.clone(), BTreeMap::new()));
        Ok(())
    }

    fn recover_own_block(
        &mut self,
        head: &SignedHead,
        index: u64,
        bytes: &[u8],
        proof: &merkle::Proof,
    ) -> Result<(), Error<StoreErr<F>>> {
        if head.length <= self.local.len() {
            return Ok(());
        }
        if index >= head.length
            || !hypercore::verify_block(&self.local.public_key(), head, index, bytes, proof)
        {
            return Err(Error::Hypercore(hypercore::Error::Corrupt));
        }
        self.begin_own_recovery(head)?;
        let (target, blocks) = self.own_recovery.as_mut().expect("authenticated recovery");
        if head != target || index < self.local.len() {
            return Ok(());
        }
        blocks.insert(index, bytes.to_vec());
        let start = self.local.len();
        if (start..target.length).any(|index| !blocks.contains_key(&index)) {
            return Ok(());
        }
        let suffix: Vec<_> = (start..target.length)
            .map(|index| blocks[&index].clone())
            .collect();
        self.local.recover_signed_suffix(target, &suffix)?;
        self.own_recovery = None;
        for index in start..self.local.len() {
            let entry = self
                .local
                .get(index)?
                .ok_or(Error::Hypercore(hypercore::Error::Corrupt))?;
            self.try_add_node(NodeId::new(self.local_key, index), entry);
        }
        self.drain_pending();
        self.touch();
        self.advance()?;
        Ok(())
    }

    /// A gossip advert of everything this room can serve (sent on connect and on
    /// the driver's announce cadence): the local writer's head, plus a `Have` for
    /// every replicated writer we hold — so a late joiner can pull writers it has
    /// never heard of *through us* (the relay/homeserver role).
    ///
    /// A fresh room with no head and no replicas still emits a zero-length `Have`
    /// for the local writer: a universal no-op for receivers (`0 > writer_len` is
    /// never true), but it is the **hello** that lets a connection-oriented
    /// transport (e.g. a WS relay, which learns a connection's peer id from its
    /// first frame) register us — a silent joiner would otherwise never be
    /// addressed by anyone.
    pub fn announce(&self) -> Vec<Outbound> {
        self.adverts(Fanout::Gossip)
    }

    /// How many peers this room currently remembers having greeted. For the test
    /// that the memory is bounded; nothing else needs it.
    #[cfg(test)]
    pub(crate) fn greeted_len(&self) -> usize {
        self.greeted.len()
    }

    /// The same advert, addressed to one peer: the answer to that peer's hello.
    pub fn announce_to(&self, peer: PeerId) -> Vec<Outbound> {
        self.adverts(Fanout::Peer(peer))
    }

    /// Ask the peers what they hold: what to send after a connection was replaced.
    ///
    /// A peer that knows this one already answers its hello with nothing, so without
    /// this it hears what it missed when something changes or at the next keepalive.
    /// It is a `Want` for everything past this room's own log, which a peer that does
    /// not know the question has nothing to answer to.
    pub fn ask(&self) -> Vec<Outbound> {
        vec![Outbound { msg: SyncMessage::Want { writer: self.local_key, start: self.local.len(), end: u64::MAX }, to: Fanout::Gossip }]
    }

    /// What this room would advertise, with no fanout attached: what the driver
    /// compares to decide whether anything is worth saying
    /// ([`Driver::tick`](crate::Driver::tick) step (c)).
    pub fn advert(&self) -> Vec<SyncMessage> {
        self.adverts(Fanout::Gossip).into_iter().map(|out| out.msg).collect()
    }

    /// The advert itself; `announce`, `announce_to` and `advert` differ only in
    /// where it goes.
    fn adverts(&self, to: Fanout) -> Vec<Outbound> {
        let mut out = Vec::new();
        match self.local.head().cloned() {
            Some(head) => out.push(Outbound {
                msg: SyncMessage::Head {
                    writer: self.local_key,
                    head,
                },
                to,
            }),
            None => out.push(Outbound {
                msg: SyncMessage::Have {
                    writer: self.local_key,
                    length: 0,
                },
                to,
            }),
        }
        for (writer, rep) in &self.remotes {
            // Only advertise what we can actually serve: fully verified prefixes
            // (serving requires the verified head — see the `Want` arm).
            if let Some(head) = rep.verified_head() {
                if head.length > 0 {
                    out.push(Outbound {
                        msg: SyncMessage::Have {
                            writer: *writer,
                            length: head.length,
                        },
                        to,
                    });
                }
            }
        }
        out
    }

    /// **Reconfigure** the room's indexers (a new committee's term): pin the first
    /// `through` entries of the confirmed order as the base (a length a ledger
    /// anchored) and confirm what follows with `indexers` alone; the previous
    /// indexers are fenced (ADR-0048). If they had finalized past `through`, those
    /// entries are finalized no more: the finalized state is refolded from the base
    /// and they stay in the live view until the new indexers confirm them again.
    pub fn reconfigure(&mut self, through: usize, indexers: Vec<WriterKey>) -> Result<Reconfigured, Error<StoreErr<F>>> {
        let before = self.lin.finalized();
        self.lin.reconfigure(through, indexers).map_err(Error::Reconfigure)?;
        let after = self.lin.finalized();
        let kept = before.iter().zip(&after).take_while(|(a, b)| a == b).count();
        let dropped = self.finalized_len.saturating_sub(kept);
        if dropped > 0 {
            // refold the finalized state up to what still stands
            self.finalized_proj = self.genesis_proj.clone();
            self.awaiting.clear();
            self.refused.clear();
            for node in &after[..kept] {
                let payload = self.payloads.get(node).cloned().unwrap_or_default();
                if !payload.is_empty() {
                    // a refused op takes no effect (see `advance`)
                    fold(
                        self.authority.as_deref(),
                        &mut self.finalized_proj,
                        &self.payloads,
                        &mut self.awaiting,
                        &mut self.refused,
                        *node,
                        &payload,
                    );
                }
            }
            self.finalized_len = kept;
        }
        self.advance()?;
        Ok(Reconfigured { kept, dropped })
    }

    /// The decoded op payload of delivered node `node` (empty for a checkpoint).
    pub fn payload(&self, node: &NodeId) -> Option<&[u8]> {
        self.payloads.get(node).map(Vec::as_slice)
    }

    /// The writers whose log is **another one** than the one held here, by what they
    /// signed themselves: they lost theirs and began again under the same key, as a
    /// host does that keeps its rooms in memory.
    ///
    /// The two cannot be joined and nothing of the new one is taken in, so a room
    /// where this names an indexer has stopped: it hears nothing, and what is
    /// appended to it settles nowhere. What to do is the caller's to say. Usually it
    /// is to take what is unsettled out of this room, drop it and join it again.
    pub fn restarted(&self) -> &BTreeSet<WriterKey> {
        &self.restarted
    }

    /// Drain the finalized mutations produced since the last call (Lane 3). One
    /// entry per finalized mutation — never coalesced.
    pub fn poll_finalized(&mut self) -> Vec<Finalized> {
        std::mem::take(&mut self.finalized_since_poll)
    }

    /// True if this room is an [`Original`](Origin::Original) (host/indexer) with an
    /// unfinalized op from SOME OTHER writer pending — meaning a sole indexer must
    /// reference it (append) for it to finalise.
    ///
    /// A passive indexer never references peers' ops, so autobase never finalises
    /// them; extending our own head to cover the pending peer op lets the normal
    /// (monotone) finality confirm it on the next advance.
    ///
    /// EMPTY payloads (peer checkpoints — the reference-only no-op convention, see
    /// [`checkpoint`](Self::checkpoint)) are ignored: they carry nothing worth
    /// finalising, and answering a peer's checkpoint with our own would ping-pong
    /// forever between two Originals (each side's checkpoint is the other's next
    /// pending peer op).
    pub fn needs_checkpoint(&self) -> bool {
        // an indexer references peers' pending ops so they confirm: the host of a
        // hosted room, every member of a committee
        let indexing = match self.lin.indexers() {
            Some(indexers) => indexers.contains(&self.local_key),
            None => matches!(self.origin(), Origin::Original),
        };
        // a checkpoint references every head; when the only head is our own latest
        // entry, we already reference everything — another would add nothing (and with
        // confirmation stalled, a checkpoint per poll swells the DAG without end)
        let latest = self.local.len().checked_sub(1).map(|seq| NodeId::new(self.local_key, seq));
        let heads = crate::metrics::timing_heads(|| self.lin.heads());
        crate::metrics::heads(self.lin.len() as u64);
        let referenced = latest.is_some_and(|latest| heads.len() == 1 && heads.contains(&latest));
        self.own_recovery.is_none()
            && indexing
            && !referenced
            && self
                .order()
                .into_iter()
                .skip(self.finalized_len())
                .any(|n| {
                    n.key != self.local_key()
                        && self.payloads.get(&n).is_some_and(|p| !p.is_empty())
                })
    }

    /// If [`needs_checkpoint`](Self::needs_checkpoint), append a reference-only empty
    /// block so peers' pending ops finalise, returning the outbound frames to
    /// dispatch. Returns an empty vec (no append) when no checkpoint is needed.
    ///
    /// An empty payload is the checkpoint no-op convention — the consumer's
    /// projection skips empty payloads.
    pub fn checkpoint(&mut self) -> Result<Vec<Outbound>, Error<StoreErr<F>>> {
        if self.needs_checkpoint() {
            self.local_append(&[])
        } else {
            Ok(Vec::new())
        }
    }

    /// The decoded entries of `writer` in `[start, end)` (a hypercore-logs query).
    pub fn logs(
        &self,
        writer: WriterKey,
        start: u64,
        end: u64,
    ) -> Result<Vec<Entry>, Error<StoreErr<F>>> {
        let hi = end.min(self.writer_len(writer));
        let mut v = Vec::new();
        for i in start..hi {
            let e = if writer == self.local_key {
                self.local.get(i)?
            } else {
                match self.remotes.get(&writer) {
                    Some(r) => r.get(i)?,
                    None => None,
                }
            };
            if let Some(e) = e {
                v.push(e);
            }
        }
        Ok(v)
    }

    /// A read-only archival snapshot of every writer's feed (local + verified
    /// remotes): each writer's key, its `SignedHead`, and all raw block bytes in
    /// order — enough to reconstruct + re-authenticate the feeds offline (the typed
    /// history archive). Writers with no signed head yet are skipped.
    pub fn snapshot_feeds(&self) -> Result<Vec<FeedSnapshot>, Error<StoreErr<F>>> {
        let mut out = Vec::new();
        if let Some(head) = self.local.head() {
            let mut blocks = Vec::with_capacity(self.local.len() as usize);
            for i in 0..self.local.len() {
                if let Some(b) = self.local.block(i)? {
                    blocks.push(b);
                }
            }
            out.push(FeedSnapshot {
                writer: self.local_key,
                head: head.clone(),
                blocks,
            });
        }
        for (writer, replica) in &self.remotes {
            if let Some(head) = replica.verified_head() {
                let mut blocks = Vec::with_capacity(replica.len() as usize);
                for i in 0..replica.len() {
                    if let Some(b) = replica.block(i)? {
                        blocks.push(b);
                    }
                }
                out.push(FeedSnapshot {
                    writer: *writer,
                    head: head.clone(),
                    blocks,
                });
            }
        }
        Ok(out)
    }

    // ---- internals -------------------------------------------------------

    fn writer_len(&self, writer: WriterKey) -> u64 {
        if writer == self.local_key {
            self.local.len()
        } else {
            self.remotes.get(&writer).map(|r| r.len()).unwrap_or(0)
        }
    }

    fn touch(&mut self) {
        self.last_activity = self.last_activity.wrapping_add(1);
    }

    /// Verify + store one remote block, then attempt to deliver it to the DAG.
    /// Returns whether the block was accepted by the replica.
    fn ingest_remote_block(
        &mut self,
        writer: WriterKey,
        head: &SignedHead,
        index: u64,
        bytes: &[u8],
        proof: &merkle::Proof,
    ) -> Result<bool, Error<StoreErr<F>>> {
        if !self.remotes.contains_key(&writer) {
            let public = PublicKey::from_bytes(&writer).ok_or(Error::BadWriterKey)?;
            let store = self.factory.open(writer).map_err(store_open)?;
            self.remotes
                .insert(writer, Replica::new(public, EntryCodec, store));
        }
        let replica = self.remotes.get_mut(&writer).expect("just inserted");
        if replica.head_of_another_log(head) || replica.block_of_another_log(head, index, bytes, proof) {
            self.restarted.insert(writer);
            return Ok(false);
        }
        if !replica.add_block(head, index, bytes, proof)? {
            return Ok(false);
        }
        replica.persist()?; // durable — this remote writer survives a restart
        let entry = EntryCodec.decode(bytes).map_err(Error::Codec)?;
        self.try_add_node(NodeId::new(writer, index), entry);
        self.touch();
        Ok(true)
    }

    /// Try to add one node to the DAG; buffer it if its causal deps are missing.
    fn try_add_node(&mut self, node: NodeId, entry: Entry) {
        match self.lin.add(node, &entry.heads) {
            Ok(()) => {
                self.payloads.insert(node, entry.payload);
            }
            Err(AddError::Duplicate(_)) => {}
            Err(AddError::MissingHead(_)) | Err(AddError::Gap { .. }) => {
                self.pending.push((node, entry));
            }
        }
    }

    /// Retry buffered blocks until no further progress (a dep may have just arrived).
    fn drain_pending(&mut self) {
        loop {
            let mut progressed = false;
            let mut still = Vec::new();
            for (node, entry) in std::mem::take(&mut self.pending) {
                match self.lin.add(node, &entry.heads) {
                    Ok(()) => {
                        self.payloads.insert(node, entry.payload);
                        progressed = true;
                    }
                    Err(AddError::Duplicate(_)) => progressed = true,
                    Err(_) => still.push((node, entry)),
                }
            }
            self.pending = still;
            if !progressed {
                break;
            }
        }
    }

    /// Rebuild the DAG + projections from the reopened writer cores (the resume
    /// path). Feeds every writer's entries into the linearizer — per-writer in
    /// order; cross-writer causal deps buffer via `pending` — then folds the
    /// projections. The finalized deltas produced here were already persisted
    /// before the restart, so the delta queue is cleared, not re-emitted to Lane 3.
    fn replay(&mut self) -> Result<(), Error<StoreErr<F>>> {
        let local_len = self.local.len();
        for i in 0..local_len {
            if let Some(entry) = self.local.get(i)? {
                self.try_add_node(NodeId::new(self.local_key, i), entry);
            }
        }
        let writers: Vec<WriterKey> = self.remotes.keys().copied().collect();
        for w in writers {
            let len = self.remotes.get(&w).map(|r| r.len()).unwrap_or(0);
            for i in 0..len {
                let entry = self.remotes.get(&w).expect("writer present").get(i)?;
                if let Some(entry) = entry {
                    self.try_add_node(NodeId::new(w, i), entry);
                }
            }
        }
        self.drain_pending();
        self.advance()?;
        self.finalized_since_poll.clear();
        Ok(())
    }

    /// Recompute derived state: extend the finalized fold, then rebuild the live
    /// fold as finalized-state + the speculative tail.
    ///
    /// EMPTY payloads (checkpoints — reference-only no-ops, see
    /// [`checkpoint`](Self::checkpoint)) are never handed to the [`Projection`]:
    /// the no-op convention is enforced HERE, once, rather than by every domain
    /// fold. They still surface as [`Finalized`] deltas (a version bump the
    /// driver's sink may care about), just with an empty payload.
    fn advance(&mut self) -> Result<(), Error<StoreErr<F>>> {
        crate::metrics::advance();
        // 1. Finalized prefix grows monotonically — fold only the new suffix.
        let fin = crate::metrics::timing_order(|| self.lin.finalized());
        if fin.len() > self.finalized_len {
            let _timing = crate::metrics::FinalFoldTiming::start();
            for i in self.finalized_len..fin.len() {
                let node = fin[i];
                let payload = self.payloads.get(&node).cloned().unwrap_or_default();
                if !payload.is_empty() {
                    // An op the domain refuses (malformed, or breaking an invariant) takes
                    // no effect: it stays in the confirmed order, which cannot change, and
                    // every replica skips it alike. Failing here instead would let one bad
                    // entry from any writer stop the room from finalizing — or reopening.
                    fold(
                        self.authority.as_deref(),
                        &mut self.finalized_proj,
                        &self.payloads,
                        &mut self.awaiting,
                        &mut self.refused,
                        node,
                        &payload,
                    );
                }
                self.finalized_since_poll.push(Finalized {
                    node,
                    payload,
                    version: (i as u64) + 1,
                });
            }
            crate::metrics::finalized_folds((fin.len() - self.finalized_len) as u64);
            self.finalized_len = fin.len();
        }

        // 2. Live view = finalized checkpoint + the unconfirmed tail (optimistic).
        //    finalized() is a true prefix of order(), so the tail is order[finalized_len..].
        crate::metrics::live_reset();
        crate::metrics::timing_reset(|| self.live_proj.reset_to(self.finalized_proj.snapshot()));
        let order = crate::metrics::timing_order(|| self.lin.order());
        crate::metrics::order(order.len() as u64);
        crate::metrics::live_folds(order.len().saturating_sub(self.finalized_len) as u64);
        let _live_timing = crate::metrics::LiveFoldTiming::start();
        debug_assert!(
            order.len() >= self.finalized_len,
            "finalized must be a prefix of order"
        );
        // In a gated room the live view settles the tail by the verdicts already in
        // it, then shows whatever is still waiting as if it were accepted next.
        let mut awaiting = self.awaiting.clone();
        let mut refused = BTreeSet::new();
        for node in &order[self.finalized_len..] {
            let payload = self.payloads.get(node).cloned().unwrap_or_default();
            if payload.is_empty() {
                continue;
            }
            // Live is best-effort/optimistic; a tail apply error must not abort ingest.
            fold(
                self.authority.as_deref(),
                &mut self.live_proj,
                &self.payloads,
                &mut awaiting,
                &mut refused,
                *node,
                &payload,
            );
        }
        for node in awaiting {
            if let Some(payload) = self.payloads.get(&node) {
                let _ = self.live_proj.apply(node, payload);
            }
        }
        Ok(())
    }
}

/// Fold one non-empty entry at its place in the order.
///
/// Without an authority the projection decides alone: an op it refuses takes no
/// effect and the fold goes on. With one the room is gated: an authority's verdict
/// settles the entries it names — the accepted ones take effect here, in the order
/// the verdict lists them — an authority's other entries take effect where they
/// stand, and anyone else's entry waits in `awaiting` for a verdict — unless the
/// authority says its kind needs none, in which case it too takes effect here.
fn fold<P: Projection>(
    authority: Option<&dyn Authority>,
    proj: &mut P,
    payloads: &BTreeMap<NodeId, Vec<u8>>,
    awaiting: &mut Vec<NodeId>,
    refused: &mut BTreeSet<NodeId>,
    node: NodeId,
    payload: &[u8],
) {
    let Some(authority) = authority else {
        let _ = proj.apply(node, payload);
        return;
    };
    if !authority.is_authority(&node.key) {
        if authority.needs_verdict(payload) {
            awaiting.push(node);
        } else {
            let _ = proj.apply(node, payload);
        }
        return;
    }
    let Some(verdict) = authority.verdict(payload) else {
        let _ = proj.apply(node, payload);
        return;
    };
    for id in verdict.accept {
        if let Some(at) = awaiting.iter().position(|waiting| *waiting == id) {
            awaiting.remove(at);
            if let Some(accepted) = payloads.get(&id) {
                let _ = proj.apply(id, accepted);
            }
        }
    }
    for id in verdict.refuse {
        if let Some(at) = awaiting.iter().position(|waiting| *waiting == id) {
            awaiting.remove(at);
            refused.insert(id);
        }
    }
}
