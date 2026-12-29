//! The sans-IO orchestration core — the reusable driver shared by every runtime.
//!
//! A [`Driver`] owns a [`RoomServer`] and a [`Transport`] and turns the room
//! state machines' `on_inbound → outbound` cycle into a single synchronous
//! [`tick`](Driver::tick). It has **no async, no clock, no I/O**: it does not sleep,
//! and it hands finalized deltas back to the caller instead of writing them, so the
//! async sink lives in the runtime wrapper. The tokio/Iroh node
//! ([`run_server`](crate::run_server)) and a future wasm/WebRTC browser both build
//! on this one driver — the only difference is the [`Transport`] they pass and how
//! they schedule [`tick`](Driver::tick) + sink the returned deltas.

use std::collections::{BTreeMap, BTreeSet};

use autobase::WriterKey;

use crate::projection::Projection;
use crate::room::{Error, Finalized, Outbound, StoreErr};
use crate::server::{RoomId, RoomServer};
use crate::store::StoreFactory;
use crate::sync::SyncMessage;
use crate::transport::{Inbound, Transport};

/// The reusable, runtime-agnostic room-driving core. See the module docs.
pub struct Driver<F: StoreFactory, P: Projection, T: Transport> {
    server: RoomServer<F, P>,
    transport: T,
    announce_every_ticks: u64,
    tick: u64,
    /// What each room last advertised, so an advert that would say exactly what
    /// the last one said is not sent again (step (c) of [`tick`](Self::tick)).
    said: BTreeMap<RoomId, Vec<SyncMessage>>,
    /// The tick each room last advertised on, for the keepalive.
    said_on: BTreeMap<RoomId, u64>,
}

impl<F, P, T> Driver<F, P, T>
where
    F: StoreFactory,
    // `Clone` is required by `RoomServer`'s own `host`/`join_remote` API (the
    // projection template is cloned into each room); it is not an extra demand.
    P: Projection + Clone,
    T: Transport,
{
    /// Wrap a [`RoomServer`] and a [`Transport`]. A room is re-advertised as soon
    /// as what it would advertise **changes**, and otherwise at most once every
    /// `announce_every_ticks` ticks as a keepalive (0 disables the keepalive, not
    /// the advert on change).
    ///
    /// This is a change of meaning: `announce_every_ticks` used to be how often
    /// every room shouted its head regardless of whether anything had happened.
    /// See the ADR "A hello is answered" in `docs/DECISIONS.md`.
    pub fn new(server: RoomServer<F, P>, transport: T, announce_every_ticks: u64) -> Self {
        Self {
            server,
            transport,
            announce_every_ticks,
            tick: 0,
            said: BTreeMap::new(),
            said_on: BTreeMap::new(),
        }
    }

    /// The owned room server (read-only).
    pub fn server(&self) -> &RoomServer<F, P> {
        &self.server
    }

    /// The owned room server (mutable) — e.g. to read a snapshot or evict rooms.
    pub fn server_mut(&mut self) -> &mut RoomServer<F, P> {
        &mut self.server
    }

    /// The owned transport (read-only) — e.g. to read what it has sent.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// The owned transport (mutable) — e.g. to record peers on the concrete impl.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Host a room locally and advertise it.
    pub fn host(&mut self, room: RoomId) -> Result<(), Error<StoreErr<F>>> {
        self.server.host(room)?;
        self.announce(room);
        Ok(())
    }

    /// Replicate a remote room on demand and advertise it.
    pub fn join_remote(&mut self, room: RoomId) -> Result<(), Error<StoreErr<F>>> {
        self.server.join_remote(room)?;
        self.announce(room);
        Ok(())
    }

    /// Replicate a remote room with an explicit indexer set (use the origin's
    /// indexers so a replica agrees with the host on finality) and advertise it.
    pub fn join_remote_with_indexers(
        &mut self,
        room: RoomId,
        indexers: Vec<WriterKey>,
    ) -> Result<(), Error<StoreErr<F>>> {
        self.server.join_remote_with_indexers(room, indexers)?;
        self.announce(room);
        Ok(())
    }

    /// Author a local op into `room`: [`local_append`](crate::Room::local_append)
    /// then dispatch the outbounds.
    ///
    /// A room this endpoint does not hold is [`Error::NotHeld`] and **not** a no-op
    /// (ADR-0062). Hosting is still an explicit prior step; what changed is what
    /// happens when it was not taken — the op is an authored one, so answering `Ok`
    /// told the writer their work was in their log when nothing had been appended
    /// and nothing would be replicated.
    pub fn append(&mut self, room: RoomId, op: &[u8]) -> Result<(), Error<StoreErr<F>>> {
        let outs = match self.server.get_mut(room) {
            Some(r) => r.local_append(op)?,
            None => return Err(Error::NotHeld(room)),
        };
        for o in outs {
            self.dispatch(room, o);
        }
        Ok(())
    }

    /// ONE sans-IO tick. In order:
    ///  (a) drain transport inbound → each `room.on_inbound` → dispatch outbounds,
    ///  (b) per [`Original`](crate::Origin::Original) room: `room.checkpoint()` → dispatch,
    ///  (c) every `announce_every_ticks`: announce every room → dispatch,
    ///  (d) per room: `room.poll_finalized()` → collect.
    ///
    /// Returns the newly-finalized deltas per room for the CALLER to sink (the driver
    /// is sink-agnostic + synchronous, so async sinks live in the runtime wrapper).
    pub fn tick(&mut self) -> Vec<(RoomId, Vec<Finalized>)> {
        // (a) Inbound pump. `drain_inbound` returns owned frames, so the transport
        //     borrow ends before we route them.
        for Inbound { room, from, msg } in self.transport.drain_inbound() {
            let outs = match self.server.get_mut(room) {
                Some(r) => match r.on_inbound(from, msg) {
                    Ok(o) => o,
                    // A room-level error must not abort the whole tick; drop it and
                    // carry on (no `log` dep in the sans-IO build; wasm panics abort
                    // the module, so we never unwrap here).
                    Err(_e) => continue,
                },
                None => continue,
            };
            for o in outs {
                self.dispatch(room, o);
            }
        }

        // (b) Indexer checkpoints on hosted rooms with a pending peer op.
        let host_ids: Vec<RoomId> = self
            .server
            .rooms()
            .filter(|(_, r)| r.needs_checkpoint())
            .map(|(id, _)| *id)
            .collect();
        for id in host_ids {
            let outs = match self.server.get_mut(id) {
                Some(r) => match r.checkpoint() {
                    Ok(o) => o,
                    Err(_e) => continue,
                },
                None => continue,
            };
            for o in outs {
                self.dispatch(id, o);
            }
        }

        // (c) Re-advertise a room whose advert has *changed*, and otherwise at most
        //     every `announce_every_ticks` as a keepalive for a peer whose sync
        //     stalled. A peer that has only just connected does not wait for this:
        //     its hello is answered (`Room::on_inbound`).
        let ids: Vec<RoomId> = self.server.rooms().map(|(id, _)| *id).collect();
        for id in &ids {
            let Some(room) = self.server.get(*id) else { continue };
            let advert = room.advert();
            let changed = self.said.get(id) != Some(&advert);
            let due = self.announce_every_ticks != 0
                && match self.said_on.get(id) {
                    Some(then) => self.tick.wrapping_sub(*then) >= self.announce_every_ticks,
                    // A room that has never advertised says hello at once: on a
                    // connection-oriented transport that first frame is what
                    // registers us with the relay.
                    None => true,
                };
            if changed || due {
                self.said.insert(*id, advert);
                self.said_on.insert(*id, self.tick);
                self.announce(*id);
            }
        }
        // A room that is gone says nothing, and must not be remembered as having
        // said it — otherwise a room re-joined under the same id would be thought
        // to have already advertised what it holds now. Pruned against a set, not
        // the list: a host holding hundreds of rooms ticks this every tick.
        if self.said.len() > ids.len() {
            let live: BTreeSet<RoomId> = ids.iter().copied().collect();
            self.said.retain(|id, _| live.contains(id));
            self.said_on.retain(|id, _| live.contains(id));
        }
        self.tick = self.tick.wrapping_add(1);

        // (d) Drain newly-finalized deltas per room for the caller to sink.
        let ids: Vec<RoomId> = self.server.rooms().map(|(id, _)| *id).collect();
        let mut finalized = Vec::new();
        for id in ids {
            if let Some(r) = self.server.get_mut(id) {
                let deltas = r.poll_finalized();
                if !deltas.is_empty() {
                    finalized.push((id, deltas));
                }
            }
        }
        finalized
    }

    /// Ship one outbound frame for `room`, dropping (never panicking on) a transport
    /// error — the room re-advertises on the next announce tick.
    fn dispatch(&mut self, room: RoomId, out: Outbound) {
        if let Err(_e) = self.transport.dispatch(room, out) {
            // Transport errors are non-fatal to the room state machine. No `log`
            // dependency in the default (wasm-clean) build, so we drop the error
            // here rather than surface or panic on it.
        }
    }

    /// Tell the peers what every room holds and ask what they do: for a caller that
    /// has just replaced its connection ([`Room::ask`](crate::Room::ask)).
    pub fn greet_again(&mut self) {
        let ids: Vec<RoomId> = self.server.rooms().map(|(id, _)| *id).collect();
        for id in ids {
            self.announce(id);
            for out in self.server.get(id).map(|room| room.ask()).unwrap_or_default() {
                self.dispatch(id, out);
            }
        }
    }

    /// Advertise a room's head to peers (gossip).
    fn announce(&mut self, room: RoomId) {
        let outs = match self.server.get(room) {
            Some(r) => r.announce(),
            None => return,
        };
        for o in outs {
            self.dispatch(room, o);
        }
    }
}
