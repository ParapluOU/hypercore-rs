//! A WebSocket realisation of the [`Transport`] seam — the browser's (and any
//! WS-relay client's) counterpart to the native [`IrohTransport`](crate::native::IrohTransport).
//!
//! [`WsTransport`] is **one WebSocket connection** to a peer/relay (e.g. a homeserver).
//! It compiles on native *and* `wasm32` via [`tokio_tungstenite_wasm`], so a browser
//! session drives its [`Room`](crate::Room) over it identically to how the node drives
//! Iroh. A client that replicates one room from several homeservers wraps N of these in
//! a [`CompositeTransport`](crate::CompositeTransport).
//!
//! The seam is synchronous ([`dispatch`](Transport::dispatch) /
//! [`drain_inbound`](Transport::drain_inbound)) but a socket is async, so `connect`
//! spawns two background pump tasks — a reader (socket → inbound queue) and a writer
//! (outbound queue → socket) — bridged by unbounded channels. `dispatch` enqueues
//! (best-effort, never blocks or panics — a dead socket is dropped and the driver
//! re-announces); `drain_inbound` drains what the reader has parsed so far.
//!
//! ## A dropped socket is reconnected, and the clock is the caller's ticks
//!
//! A connection dies for reasons that have nothing to do with either end being
//! wrong — a laptop sleeps, a wifi hands over, a proxy times an idle socket out —
//! and before this it died **once and for ever**: `connect` opened one socket, the
//! reader task ended when it closed, and nothing opened another. A client went on
//! appending to its own log, saw none of anybody else's work and showed no sign of
//! it.
//!
//! The queues the driver talks to are therefore **stable** and the socket is not:
//! [`WsTransport`]'s own channels are made once in `connect` and each socket's
//! pumps are attached to them, so `dispatch` and `drain_inbound` never learn that
//! a socket was replaced and nothing above this file holds a handle that goes
//! stale. [`Attached`] is what the two pumps and the reconnector share; the writer
//! **parks the outbound receiver back** when its socket ends, so the next socket's
//! writer resumes the very queue the last one left rather than a fresh one whose
//! sender is already closed.
//!
//! **Backoff is counted in the caller's ticks, not slept.** There is no timer here
//! and no dependency on one: `wasm32` has no tokio clock, and a transport that
//! reached for a browser timer would be a second notion of time beside the tick
//! loop that already drives every room. So [`drain_inbound`] — which a driver calls
//! once a tick — is where an outage is noticed and where an attempt is made, and
//! how long the wait is depends on how fast the caller ticks, which is the honest
//! answer: this layer does not know what a tick is worth.
//!
//! What a client **buffers** while it is away is its own log, which is the whole
//! reason reconnecting is enough: an entry appended with no socket is in the log,
//! the log is the room's advert, and the first sync after the socket is back hands
//! the peer what it lacks. The frames that piled up in the outbound queue during
//! the outage are therefore **discarded** when a socket attaches, not flushed: an
//! advert is a statement about *now*, a ten-minute outage would otherwise flush
//! hundreds of stale ones at once, and the next tick says the same thing again
//! anyway.
//!
//! ## Wire frame
//! `[room: 32][from: 32][wire::encode(SyncMessage)]`. Unlike the Iroh transport (whose
//! `from` is the authenticated QUIC peer key), a WS frame carries the sender's declared
//! id — that only routes `Want`/`Have` replies; trust comes from the signed autobase
//! blocks inside, not from this hint.
//!
//! The same socket carries [`Presence`] frames — `[room: 32][from: 32][presence::encode]`
//! — told from sync frames by their body's first tag. Presence is ephemeral: the server
//! keeps only what each client in a room shows now and relays it to the room's other
//! clients ([`PresenceHub`]); it never reaches a [`Room`](crate::Room) or its log.
//!
//! And [`Signal`] frames: a direct peer's signal to another direct peer in the room
//! (an offer, an answer — to connect directly, e.g. over a WebRTC data channel), which
//! the server routes to that one peer (through the node relaying it, for another
//! node's) and keeps nothing of; and the server's [`Signal::Config`], told to every
//! client coming into a room when the operator set one. See [`frame`](crate::frame).

use core::convert::Infallible;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use std::sync::Arc;
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite_wasm::Message;

use crate::frame::{parse, presence_frame, signal_frame, sync_frame, Frame};
use crate::presence::Presence;
use crate::room::{Fanout, Outbound, PeerId};
use crate::server::RoomId;
use crate::signal::Signal;
use crate::transport::{Inbound, Transport};

/// Spawn a pump task on the ambient runtime (tokio natively, the browser event loop
/// on wasm) — roomnet stays independent of any app-level runtime wrapper.
#[cfg(not(target_arch = "wasm32"))]
fn spawn<F: core::future::Future<Output = ()> + Send + 'static>(f: F) {
    tokio::spawn(f);
}
#[cfg(target_arch = "wasm32")]
fn spawn<F: core::future::Future<Output = ()> + 'static>(f: F) {
    wasm_bindgen_futures::spawn_local(f);
}

/// What a socket's two pumps and the reconnector share.
///
/// Three facts and no channel: whether a socket is pumping right now, how many
/// attempts to open one have failed in a row, and whether an attempt is in
/// flight. Everything a frame travels down is stable and lives on
/// [`WsTransport`] itself — which is the point: a socket is replaceable and the
/// queues the driver drains are not.
#[derive(Debug, Default)]
struct Attached {
    /// A socket is attached and its pumps are running.
    ///
    /// Set by whichever pump notices its socket end, so it is true of the
    /// **socket** and not of a send that has not been tried yet — which is what
    /// `is_open` used to answer and why it was too weak to reconnect on: an
    /// `UnboundedSender` only closes once its receiver is gone, so a laptop that
    /// slept looked connected until something was sent.
    live: AtomicBool,
    /// Attempts that failed since the last one that worked. The wait before the
    /// next is counted from it, and it is reset by the attempt that succeeds —
    /// in the task, because only the task knows.
    failures: AtomicU32,
    /// An attempt is already running, so a tick does not start a second.
    trying: AtomicBool,
}

/// The outbound receiver between sockets.
///
/// It is **parked rather than dropped** when a socket's writer ends, so the next
/// socket's writer resumes the same queue: dropping it would close the
/// `outbound` sender for good, and every `dispatch` after the first outage would
/// go nowhere while `is_open` said nothing was wrong.
type Parked = Arc<futures::lock::Mutex<Option<UnboundedReceiver<Vec<u8>>>>>;

/// One WebSocket connection as a [`Transport`]. See the module docs.
pub struct WsTransport {
    local_id: PeerId,
    /// Where to reconnect to. Kept because a socket is replaceable; `None` turns
    /// reconnection off, which is what a test of one connection's own behaviour
    /// wants and what [`WsTransport::connect_once`] gives it.
    url: Option<String>,
    outbound: UnboundedSender<Vec<u8>>,
    inbound: UnboundedReceiver<Inbound>,
    presence: UnboundedReceiver<(RoomId, Presence)>,
    signals: UnboundedReceiver<(RoomId, Signal)>,
    /// The senders a new socket's reader is wired to: the same queues the driver
    /// is already draining, so a reconnection is invisible above this file.
    into: Pumps,
    attached: Arc<Attached>,
    parked: Parked,
    /// Ticks since the last attempt was made.
    since: u32,
}

/// The three queues a socket's reader feeds. Cloned per socket; the receiving
/// ends never move.
#[derive(Clone)]
struct Pumps {
    sync: UnboundedSender<Inbound>,
    presence: UnboundedSender<(RoomId, Presence)>,
    signals: UnboundedSender<(RoomId, Signal)>,
}

/// How many ticks to wait before the `n`th attempt after a failure.
///
/// Doubling, capped: 1, 2, 4 … 64 ticks. The cap is there because an outage can
/// outlast any schedule and a client that has backed off to minutes is a client
/// that will not notice the network coming back; 64 ticks is long enough not to
/// hammer a server that is down and short enough that a laptop waking up
/// reconnects while its owner is still looking at it.
///
/// **Ticks and not seconds.** What one is worth is the caller's business: this
/// layer has no clock on either target and acquiring one would be a second
/// notion of time beside the loop that already drives every room.
fn wait_ticks(failures: u32) -> u32 {
    const CAP: u32 = 64;
    match failures {
        0 => 1,
        n if n >= 6 => CAP,
        n => 1u32 << n,
    }
}

/// Attach one socket's two pump tasks to the transport's stable queues.
///
/// Free rather than a method because it is what both the first connection and
/// every reconnection do, and the reconnection does it from inside a spawned
/// task that holds no `&mut WsTransport`.
fn attach(socket: tokio_tungstenite_wasm::WebSocketStream, into: Pumps, attached: Arc<Attached>, parked: Parked, mut out_rx: UnboundedReceiver<Vec<u8>>) {
    let (mut sink, mut stream) = socket.split();
    attached.live.store(true, Ordering::Release);

    // **What piled up while there was no socket is dropped here**, before the
    // first send: an advert is a statement about now, so a flush of a long
    // outage's worth of them would be hundreds of frames all saying something
    // the next tick says again. The log is what buffers an author's work; this
    // queue is not.
    while let Ok(Some(_stale)) = out_rx.try_next() {}

    let reading = attached.clone();
    // Reader: socket → inbound (sync), presence or signal queue. Ends when the
    // socket closes/errors, and says so, which is what a reconnection waits on.
    spawn(async move {
        while let Some(Ok(msg)) = stream.next().await {
            if let Message::Binary(data) = msg {
                // Receiver dropped ⇒ the transport is gone; stop reading.
                let gone = match parse(&data) {
                    Some(Frame::Sync(inb)) => into.sync.unbounded_send(inb).is_err(),
                    Some(Frame::Presence { room, presence, .. }) => into.presence.unbounded_send((room, presence)).is_err(),
                    Some(Frame::Signal { room, signal, .. }) => into.signals.unbounded_send((room, signal)).is_err(),
                    None => false,
                };
                if gone {
                    break;
                }
            }
        }
        reading.live.store(false, Ordering::Release);
    });

    // Writer: outbound queue → socket. Ends when the transport (out_tx) drops or
    // the socket errors; a dropped transport closes the socket, so the server
    // sees the client go (the read half alone would keep it open).
    //
    // However it ends it **parks the receiver back**, so the next socket's
    // writer picks up this queue rather than a new one whose sender is already
    // closed — which is what would make every `dispatch` after the first outage
    // go nowhere.
    spawn(async move {
        let mut broke = false;
        while let Some(frame) = out_rx.next().await {
            if sink.send(frame.into()).await.is_err() {
                broke = true;
                break;
            }
        }
        if !broke {
            let _ = sink.close().await;
        }
        attached.live.store(false, Ordering::Release);
        *parked.lock().await = Some(out_rx);
    });
}

impl WsTransport {
    /// Open a WebSocket to `url` and start pumping. `local_id` is this endpoint's id,
    /// stamped as the `from` on every outbound frame so the peer can address replies.
    ///
    /// The socket is **reconnected** if it drops: see the module docs for why the
    /// clock is the caller's ticks. [`connect_once`](Self::connect_once) is the
    /// same connection without that.
    pub async fn connect(url: &str, local_id: PeerId) -> Result<Self, tokio_tungstenite_wasm::Error> {
        Self::opened(url, local_id, true).await
    }

    /// Open a WebSocket that is **not** reconnected when it drops.
    ///
    /// For a caller that is asserting on what one connection does — that a
    /// server sees a client go, say — where a transport quietly opening another
    /// would make the claim untestable. A product client wants
    /// [`connect`](Self::connect).
    pub async fn connect_once(url: &str, local_id: PeerId) -> Result<Self, tokio_tungstenite_wasm::Error> {
        Self::opened(url, local_id, false).await
    }

    async fn opened(url: &str, local_id: PeerId, again: bool) -> Result<Self, tokio_tungstenite_wasm::Error> {
        let socket = tokio_tungstenite_wasm::connect(url).await?;

        let (out_tx, out_rx) = mpsc::unbounded::<Vec<u8>>();
        let (in_tx, in_rx) = mpsc::unbounded::<Inbound>();
        let (presence_tx, presence_rx) = mpsc::unbounded::<(RoomId, Presence)>();
        let (signal_tx, signal_rx) = mpsc::unbounded::<(RoomId, Signal)>();

        let into = Pumps { sync: in_tx, presence: presence_tx, signals: signal_tx };
        let attached = Arc::new(Attached::default());
        let parked: Parked = Arc::new(futures::lock::Mutex::new(None));
        attach(socket, into.clone(), attached.clone(), parked.clone(), out_rx);

        Ok(Self {
            local_id,
            url: again.then(|| url.to_string()),
            outbound: out_tx,
            inbound: in_rx,
            presence: presence_rx,
            signals: signal_rx,
            into,
            attached,
            parked,
            since: 0,
        })
    }

    /// Open another socket if the one we had is gone and enough ticks have
    /// passed, and nothing otherwise.
    ///
    /// Called from [`drain_inbound`](Transport::drain_inbound), which a driver
    /// calls once a tick: this is where an outage is noticed and where the wait
    /// between attempts is counted, because there is no clock here on either
    /// target. Cheap when nothing is wrong — two atomic loads.
    fn keep_connected(&mut self) {
        let Some(url) = self.url.clone() else { return };
        if self.attached.live.load(Ordering::Acquire) {
            self.since = 0;
            return;
        }
        if self.attached.trying.load(Ordering::Acquire) {
            return;
        }
        self.since += 1;
        if self.since < wait_ticks(self.attached.failures.load(Ordering::Acquire)) {
            return;
        }
        self.since = 0;
        self.attached.trying.store(true, Ordering::Release);
        let (into, attached, parked) = (self.into.clone(), self.attached.clone(), self.parked.clone());
        spawn(async move {
            // The writer of the socket that just died parks the queue as it
            // ends, which may not have happened yet. Nothing can be sent down a
            // socket without it, so this attempt stands down and the next tick
            // tries again — **and it is not counted as a failure**, because
            // nothing was attempted: counting it would back the client off for
            // a race inside this file.
            let Some(out_rx) = parked.lock().await.take() else {
                attached.trying.store(false, Ordering::Release);
                return;
            };
            match tokio_tungstenite_wasm::connect(&url).await {
                Ok(socket) => {
                    attached.failures.store(0, Ordering::Release);
                    attach(socket, into, attached.clone(), parked, out_rx);
                }
                Err(_) => {
                    // Put it back for the next attempt, and count this one.
                    *parked.lock().await = Some(out_rx);
                    attached.failures.fetch_add(1, Ordering::AcqRel);
                }
            }
            attached.trying.store(false, Ordering::Release);
        });
    }

    /// Tell the server what this client shows in `room` now (or that a peer of it left).
    /// Best-effort like [`dispatch`](Transport::dispatch); the server relays it to the
    /// room's other clients and keeps nothing once this connection closes.
    pub fn send_presence(&mut self, room: RoomId, presence: &Presence) {
        let _ = self.outbound.unbounded_send(presence_frame(&room, &self.local_id, presence));
    }

    /// The presence of the room's other peers received since the last call, in order.
    pub fn drain_presence(&mut self) -> Vec<(RoomId, Presence)> {
        let mut v = Vec::new();
        while let Ok(p) = self.presence.try_recv() {
            v.push(p);
        }
        v
    }

    /// Signal another direct peer in `room` through the server (best-effort; the server
    /// drops it unless both peers are direct and in the room).
    pub fn send_signal(&mut self, room: RoomId, signal: &Signal) {
        let _ = self.outbound.unbounded_send(signal_frame(&room, &self.local_id, signal));
    }

    /// The signals received since the last call, in order: other peers' to this
    /// client's, and the server's [`Signal::Config`].
    pub fn drain_signals(&mut self) -> Vec<(RoomId, Signal)> {
        let mut v = Vec::new();
        while let Ok(s) = self.signals.try_recv() {
            v.push(s);
        }
        v
    }

    /// Whether a socket is attached and pumping **right now**.
    ///
    /// This used to be `!outbound.is_closed()`, which is a different and weaker
    /// question: an `UnboundedSender` closes only once its receiver is gone, and
    /// the receiver is held by the writer pump, so the answer was "nothing has
    /// failed to send yet" and a laptop that had slept read as connected. It is
    /// the socket's own state now, set by whichever pump sees its socket end,
    /// which is what makes it usable as the signal to reconnect on — and what a
    /// frame can honestly show an author.
    pub fn is_open(&self) -> bool {
        self.attached.live.load(Ordering::Acquire)
    }

    /// How many attempts to reopen the socket have failed since the last one
    /// that worked.
    ///
    /// Nought while all is well **and** while the first attempt after a drop is
    /// still outstanding, so it is "this connection is in trouble" and not "this
    /// connection is down" — [`is_open`](Self::is_open) is that one. A frame
    /// showing both can tell a blip from an outage, which is the distinction an
    /// author cares about.
    pub fn failed_attempts(&self) -> u32 {
        self.attached.failures.load(Ordering::Acquire)
    }

    /// Whether this transport reopens its socket when it drops.
    pub fn reconnects(&self) -> bool {
        self.url.is_some()
    }
}

/// Parse a `[room][from][wire msg]` sync frame (`None` for presence, signals or malformed).
#[cfg(test)]
fn parse_frame(buf: &[u8]) -> Option<Inbound> {
    match parse(buf)? {
        Frame::Sync(inb) => Some(inb),
        _ => None,
    }
}

impl Transport for WsTransport {
    // Dispatch is best-effort (enqueue onto the writer task): a dead socket just drops
    // the frame, so it never fails from the caller's view.
    type Error = Infallible;

    fn dispatch(&mut self, room: RoomId, out: Outbound) -> Result<(), Self::Error> {
        // A single WS connection has one upstream; every non-local fanout goes over it.
        if let Fanout::Clients = out.to {
            return Ok(());
        }
        let frame = sync_frame(&room, &self.local_id, &out.msg);
        let _ = self.outbound.unbounded_send(frame);
        Ok(())
    }

    fn drain_inbound(&mut self) -> Vec<Inbound> {
        // **The tick is the clock.** A driver calls this once a tick, so this is
        // where a dropped socket is noticed and where the wait between attempts
        // to reopen it is counted — there being no timer on either target. It
        // costs two atomic loads when nothing is wrong.
        self.keep_connected();
        let mut v = Vec::new();
        // `try_next`: Ok(Some) = a frame, Ok(None) = closed, Err = empty-for-now.
        while let Ok(Some(inb)) = self.inbound.try_next() {
            v.push(inb);
        }
        v
    }
}

/// The SERVER side of the WS transport — a native acceptor that relays roomnet frames
/// between many client (browser) connections and the local `RoomServer`. The
/// counterpart to [`WsTransport`]: a node runs one of these to bridge browser clients
/// into its [`Driver`](crate::Driver), typically composed with `IrohTransport` for the
/// node↔node path. Native-only (browsers don't accept connections).
///
/// Each client stamps its own `from` id on every frame (see the module wire format), so
/// the server learns a connection's peer id from its first frame and registers that
/// connection's outbound channel under it. `dispatch` routes `Fanout::Peer` to that one
/// connection; `Fanout::Gossip` AND `Fanout::Clients` both go to every client connected
/// in THAT room (one that has framed to it) — a homeserver's WS clients ARE its local
/// clients, so a block the room relays from one writer (emitted to `Clients` on ingest)
/// reaches that writer's co-editors here, and a client hears nothing of rooms it is not in.
/// (This is the opposite of `IrohTransport`, whose peers are nodes, not clients — it
/// skips `Clients`.) Outbound frames are stamped with the server's own `local_id` so
/// clients address their replies back to the node.
#[cfg(not(target_arch = "wasm32"))]
mod server {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_hdr_async;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::StatusCode;
    use tokio_tungstenite::tungstenite::Message as TMessage;

    use crate::admission::{Access, Admission, ConnectRequest, Grant};
    use crate::sync::SyncMessage;
    use crate::frame::{parse, presence_frame, signal_frame, sync_frame, Frame};
    use crate::presence::Presence;
    use crate::signal::Signal;
    use crate::room::{Fanout, Outbound, PeerId};
    use crate::server::RoomId;
    use crate::transport::{Inbound, Transport};
    use core::convert::Infallible;

    type Conns = Arc<Mutex<HashMap<PeerId, UnboundedSender<Vec<u8>>>>>;
    /// Every room id a client has ever framed to this server. A homeserver polls this
    /// (via [`seen_rooms`](WsServerTransport::seen_rooms)) to host + relay rooms its
    /// browser clients announce, without an out-of-band "host this room" signal.
    type Seen = Arc<Mutex<HashSet<RoomId>>>;
    /// The clients connected now, by the rooms they have framed to this server.
    type Present = Arc<Mutex<HashMap<RoomId, HashSet<PeerId>>>>;
    /// One accepted connection (two may share a peer id: one identity, two pages).
    type ConnId = u64;

    /// A change in who is in a room on this server, for the node to relay to the other
    /// nodes hosting it (see [`PresenceHub`]).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PresenceEvent {
        /// The room's first client here came in: its presence elsewhere is wanted now.
        Entered(RoomId),
        /// A client here changed what it shows in the room (or left it).
        Changed(RoomId, Presence),
        /// The room's last client here went: nobody here wants its presence any more.
        Emptied(RoomId),
        /// A direct client here signals a direct peer of node `node` in the room: the
        /// node relays it there.
        Signal { room: RoomId, node: [u8; 32], signal: Signal },
    }

    /// What one peer shows in a room, and who said it (a connection here, or the node
    /// that relayed it).
    #[derive(Clone)]
    struct Shown<By> {
        by: By,
        state: Vec<u8>,
        direct: bool,
    }

    impl<By> Shown<By> {
        fn here(&self, peer: &[u8]) -> Presence {
            Presence::Here { peer: peer.to_vec(), state: self.state.clone(), direct: self.direct }
        }

        fn same(&self, p: &Presence) -> bool {
            matches!(p, Presence::Here { state, direct, .. } if *state == self.state && *direct == self.direct)
        }
    }

    #[derive(Default)]
    struct Hub {
        /// the connections in each room (that have framed to it)
        rooms: HashMap<RoomId, HashMap<ConnId, UnboundedSender<Vec<u8>>>>,
        /// what each client here shows, by room and peer, with the connection that said it
        local: HashMap<RoomId, HashMap<Vec<u8>, Shown<ConnId>>>,
        /// what other nodes' clients show, by room and peer, with the node that relayed it
        remote: HashMap<RoomId, HashMap<Vec<u8>, Shown<[u8; 32]>>>,
        /// what this server tells its clients about connecting directly ([`Signal::Config`])
        config: Option<Vec<u8>>,
        events: Option<UnboundedSender<PresenceEvent>>,
    }

    impl Hub {
        fn event(&mut self, event: PresenceEvent) {
            if let Some(tx) = &self.events {
                if tx.unbounded_send(event).is_err() {
                    self.events = None;
                }
            }
        }

        /// Send `p` to the room's connections, but `except`.
        fn fan(&self, local_id: &PeerId, room: &RoomId, p: &Presence, except: Option<ConnId>) {
            let frame = presence_frame(room, local_id, p);
            for (conn, tx) in self.rooms.get(room).into_iter().flatten() {
                if Some(*conn) != except {
                    let _ = tx.unbounded_send(frame.clone());
                }
            }
        }
    }

    /// Who is in each room on this server, and on the other nodes that relay theirs here.
    ///
    /// A client's presence frames are kept (the latest per peer) only while its
    /// connection is open and are relayed to the room's other clients; a client coming
    /// into a room is first told everyone already there. Nothing is persisted, and no
    /// presence reaches the room's log. The node relays [`PresenceEvent`]s to the other
    /// nodes hosting a room and hands what they relay back to [`relay`](Self::relay):
    /// a client only ever talks to this server. Cheap to clone; shared with the
    /// transport's connection tasks.
    #[derive(Clone)]
    pub struct PresenceHub {
        local_id: PeerId,
        hub: Arc<Mutex<Hub>>,
    }

    impl PresenceHub {
        /// The changes from now on, until the returned receiver is dropped (one
        /// listener: a later call replaces an earlier one).
        pub fn events(&self) -> UnboundedReceiver<PresenceEvent> {
            let (tx, rx) = mpsc::unbounded();
            self.hub.lock().unwrap().events = Some(tx);
            rx
        }

        /// What the clients here show in `room` now.
        pub fn local(&self, room: RoomId) -> Vec<Presence> {
            let hub = self.hub.lock().unwrap();
            hub.local
                .get(&room)
                .into_iter()
                .flatten()
                .map(|(peer, shown)| shown.here(peer))
                .collect()
        }

        /// Tell every client coming into a room `config` about connecting directly
        /// ([`Signal::Config`]: opaque here, the operator's choice); `None` tells nothing.
        pub fn set_direct_config(&self, config: Option<Vec<u8>>) {
            self.hub.lock().unwrap().config = config.filter(|c| Signal::Config { data: c.clone() }.fits());
        }

        /// Node `node` relays a signal from one of its direct clients in `room` to one
        /// here: delivered when the sender is a direct peer that node relays and the
        /// addressee a direct client here, else dropped.
        pub fn signal(&self, room: RoomId, node: [u8; 32], signal: Signal) {
            let Signal::Peer { from, to, .. } = &signal else { return };
            if !signal.fits() {
                return;
            }
            let hub = self.hub.lock().unwrap();
            if !hub.remote.get(&room).and_then(|r| r.get(from)).is_some_and(|s| s.by == node && s.direct) {
                return;
            }
            let Some(target) = hub.local.get(&room).and_then(|l| l.get(to)).filter(|s| s.direct) else { return };
            if let Some(tx) = hub.rooms.get(&room).and_then(|conns| conns.get(&target.by)) {
                let _ = tx.unbounded_send(signal_frame(&room, &self.local_id, &signal));
            }
        }

        /// Whether a client here is in `room` now.
        pub fn has_clients(&self, room: RoomId) -> bool {
            self.hub.lock().unwrap().rooms.get(&room).is_some_and(|conns| !conns.is_empty())
        }

        /// The rooms a client here is in now.
        pub fn rooms(&self) -> Vec<RoomId> {
            self.hub.lock().unwrap().rooms.keys().copied().collect()
        }

        /// Node `node` relays changes of its clients' presence in `room`: tell the
        /// room's clients here. Ignored when nobody here is in the room, and for a peer
        /// a client here shows (a node does not speak for this server's clients).
        pub fn relay(&self, room: RoomId, node: [u8; 32], changes: Vec<Presence>) {
            let mut hub = self.hub.lock().unwrap();
            if !hub.rooms.contains_key(&room) {
                return;
            }
            for p in changes {
                if !p.fits() || hub.local.get(&room).is_some_and(|local| local.contains_key(p.peer())) {
                    continue;
                }
                let remote = hub.remote.entry(room).or_default();
                match &p {
                    Presence::Here { peer, state, direct } => {
                        if remote.get(peer).is_some_and(|shown| shown.same(&p)) {
                            continue;
                        }
                        remote.insert(peer.clone(), Shown { by: node, state: state.clone(), direct: *direct });
                    }
                    Presence::Gone { peer } => {
                        if !remote.get(peer).is_some_and(|shown| shown.by == node) {
                            continue;
                        }
                        remote.remove(peer);
                    }
                }
                hub.fan(&self.local_id, &room, &p, None);
            }
        }

        /// Node `node`'s clients in `room` are `now` (a node's whole list, as it
        /// answers when asked): the ones it relayed before and no longer lists left.
        pub fn replace(&self, room: RoomId, node: [u8; 32], now: Vec<Presence>) {
            let listed: HashSet<Vec<u8>> = now.iter().map(|p| p.peer().to_vec()).collect();
            let gone: Vec<Presence> = {
                let hub = self.hub.lock().unwrap();
                hub.remote
                    .get(&room)
                    .into_iter()
                    .flatten()
                    .filter(|(peer, shown)| shown.by == node && !listed.contains(*peer))
                    .map(|(peer, _)| Presence::Gone { peer: peer.clone() })
                    .collect()
            };
            let here = now.into_iter().filter(|p| matches!(p, Presence::Here { .. }));
            self.relay(room, node, gone.into_iter().chain(here).collect());
        }

        /// Node `node` relays nobody in `room` any more (it went, or its clients did).
        pub fn drop_node(&self, room: RoomId, node: [u8; 32]) {
            self.replace(room, node, Vec::new());
        }

        /// Connection `conn` came into `room` (its first frame there): tell it who is
        /// here already.
        fn enter(&self, conn: ConnId, tx: &UnboundedSender<Vec<u8>>, room: RoomId) {
            let mut hub = self.hub.lock().unwrap();
            let conns = hub.rooms.entry(room).or_default();
            let first = conns.is_empty();
            conns.insert(conn, tx.clone());
            if let Some(config) = &hub.config {
                let _ = tx.unbounded_send(signal_frame(&room, &self.local_id, &Signal::Config { data: config.clone() }));
            }
            let local = hub.local.get(&room).into_iter().flatten().map(|(peer, shown)| shown.here(peer));
            let remote = hub.remote.get(&room).into_iter().flatten().map(|(peer, shown)| shown.here(peer));
            for p in local.chain(remote) {
                let _ = tx.unbounded_send(presence_frame(&room, &self.local_id, &p));
            }
            if first {
                hub.event(PresenceEvent::Entered(room));
            }
        }

        /// Connection `conn` says `p` in `room`.
        fn said(&self, conn: ConnId, room: RoomId, p: Presence) {
            if !p.fits() {
                return;
            }
            let mut hub = self.hub.lock().unwrap();
            let local = hub.local.entry(room).or_default();
            match &p {
                Presence::Here { peer, state, direct } => {
                    if local.get(peer).is_some_and(|shown| shown.by == conn && shown.same(&p)) {
                        return;
                    }
                    local.insert(peer.clone(), Shown { by: conn, state: state.clone(), direct: *direct });
                }
                Presence::Gone { peer } => {
                    if !local.get(peer).is_some_and(|shown| shown.by == conn) {
                        return;
                    }
                    local.remove(peer);
                }
            }
            hub.fan(&self.local_id, &room, &p, Some(conn));
            hub.event(PresenceEvent::Changed(room, p));
        }

        /// Connection `conn` signals in `room`: routed to the one peer addressed, here
        /// or through the node relaying it, when the sender is a direct peer this
        /// connection shows in the room and the addressee a direct peer in it too; else
        /// dropped. Nothing is kept.
        fn signalled(&self, conn: ConnId, room: RoomId, signal: Signal) {
            let Signal::Peer { from, to, .. } = &signal else { return };
            if !signal.fits() {
                return;
            }
            let mut hub = self.hub.lock().unwrap();
            if !hub.local.get(&room).and_then(|l| l.get(from)).is_some_and(|s| s.by == conn && s.direct) {
                return;
            }
            if let Some(target) = hub.local.get(&room).and_then(|l| l.get(to)) {
                if target.direct {
                    if let Some(tx) = hub.rooms.get(&room).and_then(|conns| conns.get(&target.by)) {
                        let _ = tx.unbounded_send(signal_frame(&room, &self.local_id, &signal));
                    }
                }
                return;
            }
            let node = match hub.remote.get(&room).and_then(|r| r.get(to)) {
                Some(target) if target.direct => target.by,
                _ => return,
            };
            hub.event(PresenceEvent::Signal { room, node, signal });
        }

        /// Connection `conn` closed: the peers it showed left its `rooms`.
        fn left(&self, conn: ConnId, rooms: &HashSet<RoomId>) {
            let mut hub = self.hub.lock().unwrap();
            for room in rooms {
                if let Some(conns) = hub.rooms.get_mut(room) {
                    conns.remove(&conn);
                }
                let gone: Vec<Vec<u8>> = hub
                    .local
                    .get(room)
                    .into_iter()
                    .flatten()
                    .filter(|(_, shown)| shown.by == conn)
                    .map(|(peer, _)| peer.clone())
                    .collect();
                for peer in gone {
                    if let Some(local) = hub.local.get_mut(room) {
                        local.remove(&peer);
                    }
                    let p = Presence::Gone { peer };
                    hub.fan(&self.local_id, room, &p, None);
                    hub.event(PresenceEvent::Changed(*room, p));
                }
                if hub.rooms.get(room).is_some_and(|conns| conns.is_empty()) {
                    hub.rooms.remove(room);
                    hub.local.remove(room);
                    hub.remote.remove(room);
                    hub.event(PresenceEvent::Emptied(*room));
                }
            }
        }
    }

    /// What a client presented in its opening request, for [`Admission::connect`].
    fn connect_request(req: &Request) -> ConnectRequest {
        ConnectRequest {
            target: req.uri().path_and_query().map(|t| t.as_str().to_string()).unwrap_or_default(),
            headers: req
                .headers()
                .iter()
                .filter_map(|(name, value)| Some((name.as_str().to_ascii_lowercase(), value.to_str().ok()?.to_string())))
                .collect(),
        }
    }

    /// May a connection with `access` to a frame's room have that frame handled?
    /// A reader's blocks and head adverts are dropped; everything else it sends —
    /// what it holds, what it wants, presence, signals — is how it follows the room.
    pub(crate) fn admits(access: Access, frame: &Frame) -> bool {
        match access {
            Access::None => false,
            Access::Write => true,
            Access::Read => !matches!(
                frame,
                Frame::Sync(Inbound { msg: SyncMessage::Block { .. } | SyncMessage::Head { .. }, .. })
            ),
        }
    }

    /// Everything a server needs to serve ONE connection, minus the connection: the
    /// table of who is reachable down which outbound queue, the rooms seen, who is
    /// present, the presence hub, and the inbound sender into the driver.
    ///
    /// Cheap to clone and `Send`, so an acceptor loop — whoever owns it — can hand each
    /// socket it accepts to [`attach`](Self::attach) without roomnet owning the
    /// listener. That is the whole point of the type: see the note on
    /// [`WsServerTransport::new`].
    #[derive(Clone)]
    pub struct Connections {
        conns: Conns,
        seen: Seen,
        present: Present,
        presence: PresenceHub,
        inbound: UnboundedSender<Inbound>,
        next_conn: Arc<AtomicU64>,
    }

    impl Connections {
        /// Serve one already-upgraded socket, as a pair of background tasks: its
        /// outbound queue into the sink, and its frames out of the stream.
        ///
        /// The seam is `Vec<u8>` and NOT a WebSocket library's message type, which is
        /// deliberate and is the reason this is usable at all. roomnet is the log
        /// substrate; which library performed the upgrade is not its business, and a
        /// message-typed seam would bind every caller to the exact `tungstenite`
        /// version this crate happens to resolve — an incompatibility that surfaces as
        /// two identically-named `Message` types and an error that reads like nonsense.
        /// Frames are already bytes on the wire (`[room: 32][from: 32]...`), so nothing
        /// is lost by saying so.
        pub fn attach<S>(&self, socket: S)
        where
            S: futures::Sink<Vec<u8>> + futures::Stream<Item = Vec<u8>> + Send + Unpin + 'static,
            <S as futures::Sink<Vec<u8>>>::Error: Send,
        {
            self.attach_with(socket, None)
        }

        /// [`attach`](Self::attach), with the connection's admission: what the holder
        /// of `grant` may do is asked once per room, the first time the connection
        /// frames to it (see [`admission`](crate::admission)). `None` admits
        /// everything, which is what a host that gates its own route wants — it has
        /// already decided, at the upgrade, who this is.
        pub fn attach_with<S>(&self, socket: S, admitted: Option<(Arc<dyn Admission>, Grant)>)
        where
            S: futures::Sink<Vec<u8>> + futures::Stream<Item = Vec<u8>> + Send + Unpin + 'static,
            <S as futures::Sink<Vec<u8>>>::Error: Send,
        {
            let (mut sink, mut stream) = socket.split();
            let (out_tx, mut out_rx) = mpsc::unbounded::<Vec<u8>>();
            let conn: ConnId = self.next_conn.fetch_add(1, Ordering::Relaxed);

            // Writer: this connection's outbound queue → socket.
            tokio::spawn(async move {
                while let Some(frame) = out_rx.next().await {
                    if sink.send(frame).await.is_err() {
                        break;
                    }
                }
            });

            // Reader: socket → learn the peer id (first frame) → register this
            // connection's outbound channel → record the room → forward the frame
            // (sync to the driver; presence to the hub).
            let conns_conn = self.conns.clone();
            let seen_conn = self.seen.clone();
            let present_conn = self.present.clone();
            let presence_conn = self.presence.clone();
            let in_tx_conn = self.inbound.clone();
            tokio::spawn(async move {
                let mut registered: Option<PeerId> = None;
                let mut rooms: HashSet<RoomId> = HashSet::new();
                let mut access: HashMap<RoomId, Access> = HashMap::new();
                while let Some(data) = stream.next().await {
                    let Some(frame) = parse(&data) else { continue };
                    let (room, from) = match &frame {
                        Frame::Sync(inb) => (inb.room, inb.from),
                        Frame::Presence { room, from, .. } | Frame::Signal { room, from, .. } => (*room, *from),
                    };
                    // What this connection may do in the room, decided once.
                    if let Some((admission, grant)) = &admitted {
                        let access = *access.entry(room).or_insert_with(|| admission.access(grant, &room));
                        if !admits(access, &frame) {
                            if access == Access::None {
                                continue;
                            }
                            // A reader's block or advert: dropped, but it is in the room.
                            if registered.is_none() {
                                conns_conn.lock().unwrap().insert(from, out_tx.clone());
                                registered = Some(from);
                            }
                            if rooms.insert(room) {
                                present_conn.lock().unwrap().entry(room).or_default().insert(from);
                                presence_conn.enter(conn, &out_tx, room);
                            }
                            continue;
                        }
                    }
                    if registered.is_none() {
                        conns_conn.lock().unwrap().insert(from, out_tx.clone());
                        registered = Some(from);
                    }
                    if rooms.insert(room) {
                        present_conn.lock().unwrap().entry(room).or_default().insert(from);
                        presence_conn.enter(conn, &out_tx, room);
                    }
                    match frame {
                        Frame::Sync(inb) => {
                            // Record the room BEFORE forwarding, so a homeserver
                            // polling `seen_rooms()` can host it before the driver
                            // drains (and would otherwise drop) this frame.
                            seen_conn.lock().unwrap().insert(room);
                            if in_tx_conn.unbounded_send(inb).is_err() {
                                break;
                            }
                        }
                        Frame::Presence { presence, .. } => presence_conn.said(conn, room, presence),
                        Frame::Signal { signal, .. } => presence_conn.signalled(conn, room, signal),
                    }
                }
                // Gone: no longer a client to relay to, nor present in its rooms.
                presence_conn.left(conn, &rooms);
                if let Some(peer) = registered {
                    let mut conns = conns_conn.lock().unwrap();
                    if conns.get(&peer).is_some_and(|tx| tx.same_receiver(&out_tx)) {
                        conns.remove(&peer);
                    }
                    let mut present = present_conn.lock().unwrap();
                    for room in rooms {
                        if let Some(peers) = present.get_mut(&room) {
                            peers.remove(&peer);
                            if peers.is_empty() {
                                present.remove(&room);
                            }
                        }
                    }
                }
            });
        }
    }

    /// Adapt a `tokio-tungstenite` socket to [`Connections::attach`]'s byte seam:
    /// binary messages through, everything else (text, ping, pong, close) dropped, as
    /// the reader did when it owned the message type.
    pub fn ws_bytes<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> impl futures::Sink<Vec<u8>, Error = tokio_tungstenite::tungstenite::Error> + futures::Stream<Item = Vec<u8>> + Send + Unpin
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        ws.with(|frame: Vec<u8>| std::future::ready(Ok(TMessage::Binary(frame.into()))))
            .filter_map(|msg| std::future::ready(match msg {
                Ok(TMessage::Binary(data)) => Some(data.to_vec()),
                _ => None,
            }))
    }

    /// A native WebSocket server transport. See the type-level docs above the module.
    pub struct WsServerTransport {
        local_id: PeerId,
        local_addr: Option<std::net::SocketAddr>,
        conns: Conns,
        seen: Seen,
        present: Present,
        presence: PresenceHub,
        inbound: UnboundedReceiver<Inbound>,
        connections: Connections,
    }

    impl WsServerTransport {
        /// A server that accepts nothing by itself. Take [`connections`](Self::connections)
        /// and hand it every socket you accept.
        ///
        /// This exists because acquiring a connection and speaking roomnet over one are
        /// different jobs with different owners. A node that already runs an HTTP server
        /// wants the upgrade to happen on a route it controls — same port, same
        /// authentication, same deployment — and a transport that insists on binding its
        /// own `TcpListener` forces that node to proxy itself, which is a second socket
        /// and an extra encode/decode per frame per direction for nothing.
        /// [`bind`](Self::bind) is this plus a listener, and stays for the case where
        /// there is no host to mount on.
        pub fn new(local_id: PeerId) -> Self {
            Self::at(local_id, None)
        }

        fn at(local_id: PeerId, local_addr: Option<std::net::SocketAddr>) -> Self {
            let conns: Conns = Arc::new(Mutex::new(HashMap::new()));
            let seen: Seen = Arc::new(Mutex::new(HashSet::new()));
            let present: Present = Arc::new(Mutex::new(HashMap::new()));
            let presence = PresenceHub { local_id, hub: Arc::new(Mutex::new(Hub::default())) };
            let (in_tx, in_rx) = mpsc::unbounded::<Inbound>();
            let connections = Connections {
                conns: conns.clone(),
                seen: seen.clone(),
                present: present.clone(),
                presence: presence.clone(),
                inbound: in_tx,
                next_conn: Arc::new(AtomicU64::new(0)),
            };
            Self { local_id, local_addr, conns, seen, present, presence, inbound: in_rx, connections }
        }

        /// The handle an acceptor hands each accepted socket to. Clone it freely.
        pub fn connections(&self) -> Connections {
            self.connections.clone()
        }

        /// Bind `addr` and start accepting client connections in the background.
        /// `local_id` is this node's id, stamped as `from` on every outbound frame.
        /// Pass a `:0` port to bind an ephemeral one; read it back via [`local_addr`](Self::local_addr).
        pub async fn bind(addr: std::net::SocketAddr, local_id: PeerId) -> std::io::Result<Self> {
            Self::bind_inner(addr, local_id, None).await
        }

        /// Like [`bind`](Self::bind), but `admission` decides who may connect and what
        /// each connection may do in a room (see [`admission`](crate::admission)).
        pub async fn bind_with_admission(
            addr: std::net::SocketAddr,
            local_id: PeerId,
            admission: Arc<dyn Admission>,
        ) -> std::io::Result<Self> {
            Self::bind_inner(addr, local_id, Some(admission)).await
        }

        async fn bind_inner(
            addr: std::net::SocketAddr,
            local_id: PeerId,
            admission: Option<Arc<dyn Admission>>,
        ) -> std::io::Result<Self> {
            let listener = TcpListener::bind(addr).await?;
            let local_addr = listener.local_addr()?;
            let server = Self::at(local_id, Some(local_addr));
            let connections = server.connections();
            tokio::spawn(async move {
                loop {
                    let Ok((tcp, _)) = listener.accept().await else { break };
                    // Admission at the handshake: a refused client never gets a socket.
                    let mut grant: Option<Grant> = None;
                    let admit = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                        let Some(admission) = &admission else { return Ok(resp) };
                        match admission.connect(&connect_request(req)) {
                            Some(g) => {
                                grant = Some(g);
                                Ok(resp)
                            }
                            None => {
                                let mut refused = ErrorResponse::new(None);
                                *refused.status_mut() = StatusCode::FORBIDDEN;
                                Err(refused)
                            }
                        }
                    };
                    let Ok(ws) = accept_hdr_async(tcp, admit).await else { continue };
                    let admitted = admission.clone().zip(grant);
                    connections.attach_with(ws_bytes(ws), admitted);
                }
            });
            Ok(server)
        }

        /// The address the server is bound to (resolves a `:0` request to a real port),
        /// or `None` for one built with [`new`](Self::new), which binds nothing and is
        /// reached through whatever its host mounted it on.
        pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
            self.local_addr
        }

        /// Who is in each room here (see [`PresenceHub`]), apart from the transport.
        pub fn presence(&self) -> PresenceHub {
            self.presence.clone()
        }

        /// Every room id a client has framed to this server so far. A homeserver polls
        /// this to host + relay rooms its clients announce (see the type docs). The set
        /// only grows; hosting is idempotent, so re-seeing a room is harmless.
        pub fn seen_rooms(&self) -> Vec<RoomId> {
            self.seen.lock().unwrap().iter().copied().collect()
        }

        /// How many clients are connected now in each room they have framed to
        /// this server (rooms with none are absent).
        pub fn clients_by_room(&self) -> HashMap<RoomId, usize> {
            self.present.lock().unwrap().iter().map(|(room, peers)| (*room, peers.len())).collect()
        }
    }

    impl Transport for WsServerTransport {
        // Enqueue-only, like the client: a dead connection is dropped, never fails.
        type Error = Infallible;

        fn dispatch(&mut self, room: RoomId, out: Outbound) -> Result<(), Infallible> {
            let frame = sync_frame(&room, &self.local_id, &out.msg);
            let conns = self.conns.lock().unwrap();
            match out.to {
                Fanout::Peer(p) => {
                    if let Some(tx) = conns.get(&p) {
                        let _ = tx.unbounded_send(frame);
                    }
                }
                // A homeserver's WS clients ARE its local clients, so BOTH peer gossip
                // (head adverts) AND `Fanout::Clients` go to the clients in this room:
                // the ones that framed to it (a joiner's first frame is its hello). A
                // client in other rooms only would otherwise hear every hosted room's
                // periodic adverts — traffic it cannot use, and what the node hosts.
                // The room emits a verified REMOTE writer's block to `Clients` on ingest
                // (room.rs on_inbound), so routing `Clients` here is exactly what relays
                // one browser's edit to its co-editors on the same homeserver. (The
                // origin re-receives its own block and ignores it — writer == its own
                // key. The client `WsTransport` still skips `Clients`: a browser has no
                // clients of its own.)
                Fanout::Gossip | Fanout::Clients => {
                    let present = self.present.lock().unwrap();
                    for peer in present.get(&room).into_iter().flatten() {
                        if let Some(tx) = conns.get(peer) {
                            let _ = tx.unbounded_send(frame.clone());
                        }
                    }
                }
            }
            Ok(())
        }

        fn drain_inbound(&mut self) -> Vec<Inbound> {
            let mut v = Vec::new();
            while let Ok(Some(inb)) = self.inbound.try_next() {
                v.push(inb);
            }
            v
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use server::{ws_bytes, Connections, PresenceEvent, PresenceHub, WsServerTransport};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::sync::SyncMessage;
    use futures::{SinkExt as _, StreamExt as _};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    /// The wire frame round-trips through the real `sync_frame`/`parse_frame` code
    /// path. Sandbox-safe (no socket), so it always runs — this is what guarantees the
    /// framing even where the WebSocket test below can't bind a port.
    #[test]
    fn frame_codec_round_trips() {
        let room: RoomId = [9u8; 32];
        let from: PeerId = [1u8; 32];
        let frame = sync_frame(&room, &from, &SyncMessage::Have { writer: [3u8; 32], length: 7 });

        let inb = parse_frame(&frame).expect("a well-formed frame parses");
        assert_eq!(inb.room, room, "room id survives encode→parse");
        assert_eq!(inb.from, from, "sender id survives encode→parse");
        match inb.msg {
            SyncMessage::Have { writer, length } => {
                assert_eq!(writer, [3u8; 32]);
                assert_eq!(length, 7);
            }
            other => panic!("wrong message decoded: {other:?}"),
        }

        // Truncated frames are rejected, not panicked on.
        assert!(parse_frame(&[0u8; 10]).is_none(), "a frame shorter than the header is dropped");
        assert!(parse_frame(&frame[..70]).is_none(), "a frame with a truncated body is dropped");
    }

    /// A minimal relay: accept two WS clients, forward every binary frame from each to
    /// the other. Stands in for a homeserver bridging two roomnet peers.
    async fn relay_two(listener: TcpListener) {
        let (a, _) = listener.accept().await.unwrap();
        // The caller awaits A's WebSocket handshake before opening B.
        let a = accept_async(a).await.unwrap();
        let (b, _) = listener.accept().await.unwrap();
        let b = accept_async(b).await.unwrap();
        let (mut a_tx, mut a_rx) = a.split();
        let (mut b_tx, mut b_rx) = b.split();
        loop {
            tokio::select! {
                m = a_rx.next() => match m {
                    Some(Ok(msg)) if msg.is_binary() => { let _ = b_tx.send(msg).await; }
                    Some(Ok(_)) => {}
                    _ => break,
                },
                m = b_rx.next() => match m {
                    Some(Ok(msg)) if msg.is_binary() => { let _ = a_tx.send(msg).await; }
                    Some(Ok(_)) => {}
                    _ => break,
                },
            }
        }
    }

    /// The wait between attempts to reopen a socket: doubling, and capped.
    ///
    /// A pure test and so one that **always runs**, which matters in a file
    /// whose socket tests are all `#[ignore]`d for the sandbox: without it
    /// nothing would assert anything about reconnection in an ordinary
    /// `cargo test`, and a schedule nobody checks is a schedule that can be
    /// changed to nonsense by a typo.
    #[test]
    fn the_wait_between_attempts_doubles_and_is_capped() {
        // The first attempt after a drop is made on the **next tick**, not after
        // a wait: a socket most often dies and comes straight back (a wifi
        // handover), and making the common case wait is what a backoff is for
        // avoiding, not for imposing.
        assert_eq!(wait_ticks(0), 1);
        assert_eq!(wait_ticks(1), 2);
        assert_eq!(wait_ticks(2), 4);
        assert_eq!(wait_ticks(3), 8);
        assert_eq!(wait_ticks(4), 16);
        assert_eq!(wait_ticks(5), 32);
        // Capped from here on, and it must **stay** capped however long the
        // outage: a client backed off to hours is a client that will not notice
        // the network coming back, and `1 << n` overflows at 32 — this is the
        // assertion that the cap is a cap and not merely a large number.
        assert_eq!(wait_ticks(6), 64);
        assert_eq!(wait_ticks(7), 64);
        assert_eq!(wait_ticks(1_000), 64);
        assert_eq!(wait_ticks(u32::MAX), 64, "no overflow, however long it has been down");
    }

    /// **A dropped socket is reopened, and the queue survives it.**
    ///
    /// Before this a connection died once and for ever: `connect` opened one
    /// socket, the reader ended when it closed, and nothing opened another — so
    /// a laptop that slept went on appending to its own log, saw nobody else's
    /// work and showed no sign of it.
    ///
    /// The test kills the relay under a connected client, ticks until the client
    /// knows (which is the half `is_open` could not answer before: an
    /// `UnboundedSender` closes only when its receiver is gone, so the old
    /// answer was "nothing has failed to send yet"), brings a relay back on the
    /// **same address**, and ticks until a frame flows again. The last part is
    /// the one that matters: it is what proves the outbound receiver was
    /// **parked and not dropped** — had it been dropped, `outbound` would be
    /// closed for good and every `dispatch` after the outage would go nowhere
    /// while everything else about the transport looked mended.
    ///
    /// `#[ignore]`d for the same reason as every other socket test in this file:
    /// it binds a local TCP port, which a restricted sandbox denies. It is not
    /// hiding a gap — it is run and green outside one.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn a_dropped_socket_is_reopened_and_the_queue_survives_it() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");

        // One relay, two clients: the second is how we see a frame arrive.
        let first = tokio::spawn(relay_two(listener));
        let mut a = WsTransport::connect(&url, [1u8; 32]).await.unwrap();
        let mut b = WsTransport::connect(&url, [2u8; 32]).await.unwrap();
        assert!(a.is_open(), "a fresh socket is open");
        assert!(a.reconnects(), "and `connect` reconnects");

        let room: RoomId = [9u8; 32];
        let have = |n| Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer: [1u8; 32], length: n } };
        a.dispatch(room, have(7)).unwrap();
        assert_eq!(wait_for_inbound(&mut b).await.len(), 1, "the first socket carries a frame");

        // Kill the relay. Both clients' sockets end; `b` is dropped with it,
        // since what is being asserted is `a`'s own recovery.
        first.abort();
        drop(b);
        for _ in 0..200 {
            a.drain_inbound();
            if !a.is_open() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!a.is_open(), "the client knows its socket is gone");

        // Anything written while it is away is enqueued and then **discarded**
        // when a socket attaches: an advert is a statement about now. What
        // carries an author's work across an outage is the log, not this queue.
        a.dispatch(room, have(11)).unwrap();

        // A relay comes back on the same address.
        let again = TcpListener::bind(addr).await.expect("the address is free again");
        let second = tokio::spawn(relay_two(again));
        let mut c = WsTransport::connect(&url, [3u8; 32]).await.unwrap();

        for _ in 0..400 {
            a.drain_inbound();
            if a.is_open() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(a.is_open(), "the socket was reopened without anybody asking");
        assert_eq!(a.failed_attempts(), 0, "and the failure count is back to nought");

        // **The claim the whole thing rests on**: `dispatch` still reaches the
        // wire. The sender was never replaced, so this only works because the
        // receiver was parked for the next writer rather than dropped.
        a.dispatch(room, have(13)).unwrap();
        let got = wait_for_inbound(&mut c).await;
        assert_eq!(got.len(), 1, "exactly one frame — the stale one was discarded, not flushed");
        match &got[0].msg {
            SyncMessage::Have { length, .. } => assert_eq!(*length, 13, "and it is the one written after the socket came back"),
            other => panic!("wrong message decoded: {other:?}"),
        }
        second.abort();
    }

    /// `connect_once` does **not** reopen its socket, which is what a test of one
    /// connection's own behaviour needs: a transport quietly opening another
    /// would make "the server sees the client go" untestable.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn a_connection_opened_once_is_not_reopened() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}");
        let relay = tokio::spawn(relay_two(listener));
        let mut a = WsTransport::connect_once(&url, [1u8; 32]).await.unwrap();
        let b = WsTransport::connect_once(&url, [2u8; 32]).await.unwrap();
        assert!(!a.reconnects(), "`connect_once` says so of itself");

        relay.abort();
        drop(b);
        for _ in 0..200 {
            a.drain_inbound();
            if !a.is_open() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!a.is_open(), "the socket is gone");

        // A relay comes back and nothing happens, however long it is ticked.
        let again = TcpListener::bind(addr).await.unwrap();
        let second = tokio::spawn(relay_two(again));
        for _ in 0..100 {
            a.drain_inbound();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!a.is_open(), "and it stays gone: nothing reopened it");
        second.abort();
    }

    async fn wait_for_inbound(t: &mut WsTransport) -> Vec<Inbound> {
        for _ in 0..100 {
            let v = t.drain_inbound();
            if !v.is_empty() {
                return v;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        Vec::new()
    }

    /// A connection the server never accepted still reaches the driver: `new` binds no
    /// listener, and a socket handed to `attach` is served exactly as an accepted one is.
    ///
    /// Not `#[ignore]`d, and that is the point — it binds nothing, so the capability this
    /// whole split exists for is the one piece of the server path a restricted sandbox
    /// CAN prove. There is no WebSocket here either: the seam is bytes, so a pair of
    /// channels is a complete client.
    #[tokio::test]
    async fn a_socket_the_server_never_accepted_is_served_all_the_same() {
        use futures::channel::mpsc;

        let mut server = WsServerTransport::new([7u8; 32]);
        assert!(server.local_addr().is_none(), "new() binds nothing to have an address of");

        // The two halves of one socket, from the server's point of view: what it reads,
        // and what it writes. No listener, no upgrade, no tungstenite.
        let (mut client_writes, server_reads) = mpsc::unbounded::<Vec<u8>>();
        let (server_writes, mut client_reads) = mpsc::unbounded::<Vec<u8>>();
        let socket = server_writes.sink_map_err(|e| -> std::io::Error { std::io::Error::other(e) }).with(|frame: Vec<u8>| std::future::ready(Ok::<_, std::io::Error>(frame)));
        server.connections().attach(DuplexOf { sink: Box::pin(socket), stream: Box::pin(server_reads) });

        let room: RoomId = [4u8; 32];
        client_writes
            .send(sync_frame(&room, &[1u8; 32], &SyncMessage::Have { writer: [1u8; 32], length: 3 }))
            .await
            .unwrap();

        // It arrives in the driver's inbound queue, with its room and sender intact.
        let mut got = Vec::new();
        for _ in 0..100 {
            got = server.drain_inbound();
            if !got.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(got.len(), 1, "the frame reached the driver through an attached socket");
        assert_eq!(got[0].room, room, "room id survives");
        assert_eq!(got[0].from, [1u8; 32], "sender id survives");

        // And the reverse: a dispatch reaches that connection, so the socket is a full
        // member of the server's connection table rather than read-only.
        server
            .dispatch(room, Outbound { to: Fanout::Peer([1u8; 32]), msg: SyncMessage::Have { writer: [7u8; 32], length: 1 } })
            .unwrap();
        let back = tokio::time::timeout(std::time::Duration::from_secs(5), client_reads.next())
            .await
            .expect("the server wrote back within the timeout")
            .expect("the socket is still open");
        let frame = parse(&back).expect("what came back is a roomnet frame");
        match frame {
            Frame::Sync(inb) => assert_eq!(inb.from, [7u8; 32], "stamped with the server's own id"),
            other => panic!("wrong frame kind came back: {other:?}"),
        }
    }

    /// A `Sink` and a `Stream` that were never one object, made into the single duplex
    /// [`Connections::attach`] asks for. Exists only here: real callers hand over a
    /// socket that is already both.
    struct DuplexOf {
        sink: std::pin::Pin<Box<dyn futures::Sink<Vec<u8>, Error = std::io::Error> + Send>>,
        stream: std::pin::Pin<Box<dyn futures::Stream<Item = Vec<u8>> + Send>>,
    }

    impl futures::Sink<Vec<u8>> for DuplexOf {
        type Error = std::io::Error;
        fn poll_ready(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.as_mut().poll_ready(cx)
        }
        fn start_send(mut self: std::pin::Pin<&mut Self>, item: Vec<u8>) -> Result<(), Self::Error> {
            self.sink.as_mut().start_send(item)
        }
        fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.as_mut().poll_flush(cx)
        }
        fn poll_close(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.sink.as_mut().poll_close(cx)
        }
    }

    impl futures::Stream for DuplexOf {
        type Item = Vec<u8>;
        fn poll_next(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
            self.stream.as_mut().poll_next(cx)
        }
    }

    /// A frame dispatched on one `WsTransport` arrives, intact (room + from + message),
    /// on another connected to the same relay — the browser↔homeserver round trip over a
    /// REAL WebSocket.
    ///
    /// `#[ignore]`d because the relay binds a local TCP port, which a restricted sandbox
    /// denies (`bind: Operation not permitted`). It is NOT hiding a failure — the framing
    /// it exercises is covered sandbox-safe by `frame_codec_round_trips`; this adds the
    /// real socket path. Run it where TCP is allowed:
    /// `cargo test -p roomnet --features ws frames_round_trip_over_websocket -- --ignored`
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn frames_round_trip_over_websocket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(relay_two(listener));

        let url = format!("ws://{addr}");
        let mut a = tokio::time::timeout(std::time::Duration::from_secs(5),
            WsTransport::connect(&url, [1u8; 32])).await.unwrap().unwrap();
        let mut b = tokio::time::timeout(std::time::Duration::from_secs(5),
            WsTransport::connect(&url, [2u8; 32])).await.unwrap().unwrap();

        let room: RoomId = [9u8; 32];
        a.dispatch(
            room,
            Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer: [1u8; 32], length: 7 } },
        )
        .unwrap();

        let got = wait_for_inbound(&mut b).await;
        assert_eq!(got.len(), 1, "exactly one frame delivered over the socket");
        assert_eq!(got[0].room, room, "room id survives the round trip");
        assert_eq!(got[0].from, [1u8; 32], "sender id survives the round trip");
        match &got[0].msg {
            SyncMessage::Have { writer, length } => {
                assert_eq!(*writer, [1u8; 32], "message writer preserved");
                assert_eq!(*length, 7, "message length preserved");
            }
            other => panic!("wrong message decoded: {other:?}"),
        }
    }

    /// The server accepts two clients, learns each connection's peer id from its frames,
    /// then routes a `Fanout::Peer` frame to ONLY that client (stamped with the server's
    /// id) — the node-relay path a browser client rides.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn server_routes_a_peer_frame_to_only_that_client() {
        let a_id: PeerId = [1u8; 32];
        let b_id: PeerId = [2u8; 32];
        let srv_id: PeerId = [9u8; 32];

        let mut server =
            WsServerTransport::bind("127.0.0.1:0".parse().unwrap(), srv_id).await.unwrap();
        let url = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let mut a = WsTransport::connect(&url, a_id).await.unwrap();
        let mut b = WsTransport::connect(&url, b_id).await.unwrap();

        let room: RoomId = [7u8; 32];
        // Both clients announce so the server learns which connection is which peer.
        a.dispatch(room, Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer: a_id, length: 1 } }).unwrap();
        b.dispatch(room, Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer: b_id, length: 1 } }).unwrap();

        // Wait until the server has ingested both announces ⇒ both connections registered.
        let mut seen = 0usize;
        for _ in 0..100 {
            seen += server.drain_inbound().len();
            if seen >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(seen >= 2, "server ingested both clients' announces (registered both)");

        // Server sends a frame addressed to B only.
        server
            .dispatch(room, Outbound { to: Fanout::Peer(b_id), msg: SyncMessage::Want { writer: a_id, start: 0, end: 1 } })
            .unwrap();

        let got_b = wait_for_inbound(&mut b).await;
        assert_eq!(got_b.len(), 1, "B receives the server's peer-addressed frame");
        assert_eq!(got_b[0].from, srv_id, "frame stamped with the server's id");
        match got_b[0].msg {
            SyncMessage::Want { start, end, .. } => {
                assert_eq!(start, 0);
                assert_eq!(end, 1);
            }
            ref other => panic!("wrong message: {other:?}"),
        }

        // A must NOT receive B's peer-addressed frame.
        assert!(a.drain_inbound().is_empty(), "A does not receive a frame addressed to B");
    }

    /// Gossip for a room reaches only the clients in that room: a client in another
    /// room hears nothing of it.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn server_gossips_a_room_only_to_its_clients() {
        let (a_id, b_id): (PeerId, PeerId) = ([1u8; 32], [2u8; 32]);
        let mut server = WsServerTransport::bind("127.0.0.1:0".parse().unwrap(), [9u8; 32]).await.unwrap();
        let url = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let mut a = WsTransport::connect(&url, a_id).await.unwrap();
        let mut b = WsTransport::connect(&url, b_id).await.unwrap();
        let (room, other): (RoomId, RoomId) = ([7u8; 32], [8u8; 32]);
        let have = |writer| Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer, length: 1 } };
        a.dispatch(room, have(a_id)).unwrap();
        b.dispatch(other, have(b_id)).unwrap();
        let mut seen = 0usize;
        for _ in 0..100 {
            seen += server.drain_inbound().len();
            if seen >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(seen >= 2, "both clients registered");

        server.dispatch(room, have([5u8; 32])).unwrap();
        let got_a = wait_for_inbound(&mut a).await;
        assert_eq!(got_a.len(), 1, "A, in the room, hears its gossip");
        assert_eq!(got_a[0].room, room);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(b.drain_inbound().is_empty(), "B, in another room only, hears nothing of it");
    }

    /// The server counts the clients connected now per room they framed to it, and
    /// forgets a client once its connection closes.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn server_counts_the_clients_in_each_room() {
        let mut server = WsServerTransport::bind("127.0.0.1:0".parse().unwrap(), [9u8; 32]).await.unwrap();
        let url = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let (room, other): (RoomId, RoomId) = ([7u8; 32], [8u8; 32]);
        let mut a = WsTransport::connect(&url, [1u8; 32]).await.unwrap();
        let mut b = WsTransport::connect(&url, [2u8; 32]).await.unwrap();
        let have = |writer| Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer, length: 1 } };
        a.dispatch(room, have([1u8; 32])).unwrap();
        b.dispatch(room, have([2u8; 32])).unwrap();
        b.dispatch(other, have([2u8; 32])).unwrap();
        let counts = |server: &mut WsServerTransport| {
            server.drain_inbound();
            server.clients_by_room()
        };
        let mut now = std::collections::HashMap::new();
        for _ in 0..100 {
            now = counts(&mut server);
            if now.get(&room) == Some(&2) && now.get(&other) == Some(&1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!((now.get(&room), now.get(&other)), (Some(&2), Some(&1)));

        drop(b);
        for _ in 0..100 {
            now = counts(&mut server);
            if now.get(&room) == Some(&1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!((now.get(&room), now.get(&other)), (Some(&1), None), "a closed client is gone from its rooms");
    }

    async fn wait_for_presence(t: &mut WsTransport, n: usize) -> Vec<(RoomId, Presence)> {
        let mut v = Vec::new();
        for _ in 0..100 {
            v.extend(t.drain_presence());
            if v.len() >= n {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        v
    }

    fn here(peer: &str, state: &str) -> Presence {
        Presence::Here { peer: peer.as_bytes().to_vec(), state: state.as_bytes().to_vec(), direct: false }
    }

    /// Presence reaches only the clients in its room (a newcomer is told who is there
    /// first), leaves with its connection, never reaches the driver (so never the
    /// room's log), and what other nodes relay reaches the room's clients here.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn server_relays_presence_within_a_room_and_never_into_the_log() {
        let node: [u8; 32] = [4u8; 32];
        let mut server = WsServerTransport::bind("127.0.0.1:0".parse().unwrap(), [9u8; 32]).await.unwrap();
        let hub = server.presence();
        let mut events = hub.events();
        let url = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let (room, other): (RoomId, RoomId) = ([7u8; 32], [8u8; 32]);
        let have = |writer| Outbound { to: Fanout::Gossip, msg: SyncMessage::Have { writer, length: 1 } };
        let mut a = WsTransport::connect(&url, [1u8; 32]).await.unwrap();
        let mut b = WsTransport::connect(&url, [2u8; 32]).await.unwrap();
        let mut c = WsTransport::connect(&url, [3u8; 32]).await.unwrap();
        a.dispatch(room, have([1u8; 32])).unwrap();
        b.dispatch(room, have([2u8; 32])).unwrap();
        c.dispatch(other, have([3u8; 32])).unwrap();
        let mut synced = Vec::new();
        for _ in 0..100 {
            synced.extend(server.drain_inbound());
            if synced.len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(synced.len(), 3, "all three clients came in");

        a.send_presence(room, &here("a", "cursor 1"));
        let got = wait_for_presence(&mut b, 1).await;
        assert_eq!(got, vec![(room, here("a", "cursor 1"))], "B, in the room, sees A");

        // A newcomer is told who is here before anything else.
        let mut d = WsTransport::connect(&url, [5u8; 32]).await.unwrap();
        d.send_presence(room, &here("d", "cursor 2"));
        assert_eq!(wait_for_presence(&mut d, 1).await, vec![(room, here("a", "cursor 1"))], "D is told A is here");
        assert_eq!(wait_for_presence(&mut b, 1).await, vec![(room, here("d", "cursor 2"))], "B sees D come");

        // What another node relays reaches this room's clients, and is not this node's own.
        hub.relay(room, node, vec![here("x", "elsewhere")]);
        assert_eq!(wait_for_presence(&mut b, 1).await, vec![(room, here("x", "elsewhere"))]);
        assert_eq!(wait_for_presence(&mut d, 1).await, vec![(room, here("x", "elsewhere"))]);
        let mut local = hub.local(room);
        local.sort_by(|p, q| p.peer().cmp(q.peer()));
        assert_eq!(local, vec![here("a", "cursor 1"), here("d", "cursor 2")], "the node lists only its own clients");

        // A leaves: the others see it go.
        drop(a);
        let gone = Presence::Gone { peer: b"a".to_vec() };
        assert_eq!(wait_for_presence(&mut b, 1).await, vec![(room, gone.clone())], "B sees A leave");
        assert_eq!(wait_for_presence(&mut d, 1).await, vec![(room, gone.clone())], "D sees A leave");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(c.drain_presence().is_empty(), "C, in another room only, hears nothing of it");
        assert!(server.drain_inbound().is_empty(), "presence never reaches the driver, nor the room's log");

        drop(b);
        drop(d);
        let mut seen = Vec::new();
        for _ in 0..100 {
            while let Ok(event) = events.try_recv() {
                seen.push(event);
            }
            if seen.contains(&PresenceEvent::Emptied(room)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        for event in [
            PresenceEvent::Entered(room),
            PresenceEvent::Entered(other),
            PresenceEvent::Changed(room, here("a", "cursor 1")),
            PresenceEvent::Changed(room, here("d", "cursor 2")),
            PresenceEvent::Changed(room, gone),
            PresenceEvent::Emptied(room),
        ] {
            assert!(seen.contains(&event), "the node hears {event:?}: {seen:?}");
        }
        assert_eq!(seen.iter().filter(|e| **e == PresenceEvent::Entered(room)).count(), 1, "a room is entered once");
        assert!(!seen.iter().any(|e| matches!(e, PresenceEvent::Changed(_, p) if p.peer() == b"x")), "relayed presence is not echoed back out");
        assert!(!hub.has_clients(room), "nobody is left in the room");
    }

    async fn wait_for_signals(t: &mut WsTransport, n: usize) -> Vec<(RoomId, Signal)> {
        let mut v = Vec::new();
        for _ in 0..100 {
            v.extend(t.drain_signals());
            if v.len() >= n {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        v
    }

    fn direct(peer: &str) -> Presence {
        Presence::Here { peer: peer.as_bytes().to_vec(), state: vec![], direct: true }
    }

    fn signal(from: &str, to: &str, data: &str) -> Signal {
        Signal::Peer { from: from.as_bytes().to_vec(), to: to.as_bytes().to_vec(), data: data.as_bytes().to_vec() }
    }

    /// Signals reach only the one peer addressed, within the room, and only between
    /// two direct peers: a relay-only peer is never signalled and signals nobody, a
    /// sender cannot speak for a peer another connection shows, nothing reaches the
    /// driver, and a signal for another node's peer goes to that node (and theirs
    /// comes back only from the node relaying the sender). A newcomer is told the
    /// server's direct configuration first.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn server_routes_signals_only_between_direct_peers_in_a_room() {
        let node: [u8; 32] = [4u8; 32];
        let mut server = WsServerTransport::bind("127.0.0.1:0".parse().unwrap(), [9u8; 32]).await.unwrap();
        let hub = server.presence();
        hub.set_direct_config(Some(b"ice".to_vec()));
        let mut events = hub.events();
        let url = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let (room, other): (RoomId, RoomId) = ([7u8; 32], [8u8; 32]);
        let mut a = WsTransport::connect(&url, [1u8; 32]).await.unwrap();
        let mut b = WsTransport::connect(&url, [2u8; 32]).await.unwrap();
        let mut c = WsTransport::connect(&url, [3u8; 32]).await.unwrap();
        let mut d = WsTransport::connect(&url, [5u8; 32]).await.unwrap();
        a.send_presence(room, &direct("a"));
        b.send_presence(room, &direct("b"));
        c.send_presence(room, &here("c", "relay only"));
        d.send_presence(other, &direct("d"));
        // everyone is told the configuration, then who is there
        for t in [&mut a, &mut b, &mut c, &mut d] {
            let got = wait_for_signals(t, 1).await;
            assert!(matches!(&got[..], [(_, Signal::Config { data })] if data == b"ice"), "told the config: {got:?}");
        }
        assert_eq!(wait_for_presence(&mut c, 2).await.len(), 2, "C sees A and B");

        // A to B: B alone hears it
        a.send_signal(room, &signal("a", "b", "offer"));
        assert_eq!(wait_for_signals(&mut b, 1).await, vec![(room, signal("a", "b", "offer"))]);
        // to a relay-only peer, from one, for a peer in another room, or as someone else: dropped
        a.send_signal(room, &signal("a", "c", "offer"));
        c.send_signal(room, &signal("c", "a", "offer"));
        a.send_signal(room, &signal("a", "d", "offer"));
        a.send_signal(other, &signal("a", "d", "offer"));
        c.send_signal(room, &signal("b", "a", "spoofed"));
        b.send_signal(room, &signal("b", "a", "answer"));
        // (A framing to the other room entered it: it is told the config there)
        let peers_only = |v: Vec<(RoomId, Signal)>| v.into_iter().filter(|(_, s)| matches!(s, Signal::Peer { .. })).collect::<Vec<_>>();
        assert_eq!(peers_only(wait_for_signals(&mut a, 2).await), vec![(room, signal("b", "a", "answer"))], "A hears B's answer only");
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        for t in [&mut a, &mut b, &mut c, &mut d] {
            assert!(peers_only(t.drain_signals()).is_empty(), "nothing else was delivered");
        }
        assert!(server.drain_inbound().is_empty(), "signals never reach the driver, nor the room's log");

        // another node's peers: relayed out to that node, and back in only from it
        hub.relay(room, node, vec![direct("x"), here("y", "relay only")]);
        a.send_signal(room, &signal("a", "x", "offer"));
        a.send_signal(room, &signal("a", "y", "offer"));
        let mut relayed = Vec::new();
        for _ in 0..100 {
            while let Ok(event) = events.try_recv() {
                if let PresenceEvent::Signal { .. } = event {
                    relayed.push(event);
                }
            }
            if !relayed.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        while let Ok(event) = events.try_recv() {
            if let PresenceEvent::Signal { .. } = event {
                relayed.push(event);
            }
        }
        assert_eq!(relayed, vec![PresenceEvent::Signal { room, node, signal: signal("a", "x", "offer") }], "only the direct peer's signal goes out, to its node");
        hub.signal(room, [6u8; 32], signal("x", "a", "not its node"));
        hub.signal(room, node, signal("y", "a", "relay only"));
        hub.signal(room, node, signal("x", "c", "to relay only"));
        hub.signal(room, node, signal("x", "a", "answer"));
        assert_eq!(wait_for_signals(&mut a, 1).await, vec![(room, signal("x", "a", "answer"))]);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(a.drain_signals().is_empty() && c.drain_signals().is_empty(), "the rest was dropped");

        // A turns relay-only: it is signalled no more
        a.send_presence(room, &here("a", "relay only now"));
        assert!(!wait_for_presence(&mut b, 3).await.is_empty());
        b.send_signal(room, &signal("b", "a", "offer"));
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(a.drain_signals().is_empty(), "a relay-only peer is not signalled");
    }

    /// A toy admission: the token in the query names what the connection may do in
    /// room `[7; 32]`; it may do nothing anywhere else, and no token is no connection.
    struct TokenAdmission;

    impl crate::admission::Admission for TokenAdmission {
        fn connect(&self, request: &crate::admission::ConnectRequest) -> Option<Vec<u8>> {
            let token = request.target.split_once("token=")?.1;
            matches!(token, "reader" | "writer").then(|| token.as_bytes().to_vec())
        }

        fn access(&self, grant: &Vec<u8>, room: &RoomId) -> crate::admission::Access {
            use crate::admission::Access;
            match (room == &[7u8; 32], grant.as_slice()) {
                (true, b"writer") => Access::Write,
                (true, b"reader") => Access::Read,
                _ => Access::None,
            }
        }
    }

    /// A genuine signed block frame's message, for the gate to judge.
    fn a_block() -> SyncMessage {
        use crate::entry::{Entry, EntryCodec};
        let mut hc = hypercore::Hypercore::new(identity::SecretKey::from_seed(&[5u8; 32]), EntryCodec, storage::MemoryStore::new());
        hc.append(&Entry::new(vec![], b"op".to_vec())).unwrap();
        SyncMessage::Block {
            writer: hc.public_key().to_bytes(),
            head: hc.head().unwrap().clone(),
            index: 0,
            bytes: hc.block(0).unwrap().unwrap(),
            proof: hc.proof(0).unwrap(),
        }
    }

    /// What each level of access lets through. Sandbox-safe (no socket).
    #[test]
    fn access_decides_which_frames_are_handled() {
        use crate::admission::Access;
        use crate::frame::Frame;
        let (room, from): (RoomId, PeerId) = ([7u8; 32], [1u8; 32]);
        let sync = |msg| Frame::Sync(Inbound { room, from, msg });
        let block = a_block();
        let SyncMessage::Block { writer, head, .. } = block.clone() else { unreachable!() };
        let frames = [
            (sync(SyncMessage::Have { writer, length: 0 }), true),
            (sync(SyncMessage::Want { writer, start: 0, end: 1 }), true),
            (sync(SyncMessage::Head { writer, head }), false),
            (sync(block), false),
            (Frame::Presence { room, from, presence: Presence::Gone { peer: vec![1] } }, true),
        ];
        for (frame, a_reader_may) in &frames {
            assert!(!server::admits(Access::None, frame), "no access handles nothing: {frame:?}");
            assert!(server::admits(Access::Write, frame), "a writer's every frame is handled: {frame:?}");
            assert_eq!(server::admits(Access::Read, frame), *a_reader_may, "a reader follows but does not write: {frame:?}");
        }
    }

    /// A client the admission refuses gets no connection; one it admits does.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn admission_refuses_a_connection_at_the_handshake() {
        let server = WsServerTransport::bind_with_admission("127.0.0.1:0".parse().unwrap(), [9u8; 32], std::sync::Arc::new(TokenAdmission))
            .await
            .unwrap();
        let base = format!("ws://{}", server.local_addr().expect("bind() binds"));
        assert!(WsTransport::connect(&base, [1u8; 32]).await.is_err(), "no token, no connection");
        assert!(WsTransport::connect(&format!("{base}/?token=stranger"), [1u8; 32]).await.is_err(), "an unknown token is refused");
        assert!(WsTransport::connect(&format!("{base}/?token=reader"), [1u8; 32]).await.is_ok(), "a known token is admitted");
    }

    /// Over a real WebSocket: a writer's block reaches the driver, a reader's does not
    /// though the reader still hears the room, and a room a connection has no access
    /// to neither takes its frames nor tells it anything.
    #[tokio::test]
    #[ignore = "binds a local TCP port; run outside a restricted sandbox"]
    async fn admission_limits_what_a_connection_does_in_a_room() {
        let mut server = WsServerTransport::bind_with_admission("127.0.0.1:0".parse().unwrap(), [9u8; 32], std::sync::Arc::new(TokenAdmission))
            .await
            .unwrap();
        let base = format!("ws://{}", server.local_addr().expect("bind() binds"));
        let (room, closed): (RoomId, RoomId) = ([7u8; 32], [8u8; 32]);
        let mut writer = WsTransport::connect(&format!("{base}/?token=writer"), [1u8; 32]).await.unwrap();
        let mut reader = WsTransport::connect(&format!("{base}/?token=reader"), [2u8; 32]).await.unwrap();
        let gossip = |msg| Outbound { to: Fanout::Gossip, msg };

        // The reader's block is dropped; its `Have` and the writer's block get through.
        reader.dispatch(room, gossip(a_block())).unwrap();
        reader.dispatch(room, gossip(SyncMessage::Have { writer: [2u8; 32], length: 0 })).unwrap();
        writer.dispatch(room, gossip(a_block())).unwrap();
        // Neither may do anything in the closed room.
        writer.dispatch(closed, gossip(SyncMessage::Have { writer: [1u8; 32], length: 0 })).unwrap();
        let mut got = Vec::new();
        for _ in 0..100 {
            got.extend(server.drain_inbound());
            if got.len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        got.extend(server.drain_inbound());
        assert_eq!(got.len(), 2, "only the reader's Have and the writer's block reach the driver");
        assert!(got.iter().all(|inb| inb.room == room), "nothing for the closed room gets through");
        let blocks: Vec<_> = got.iter().filter(|inb| matches!(inb.msg, SyncMessage::Block { .. })).collect();
        assert_eq!(blocks.len(), 1, "exactly one block was taken in");
        assert_eq!(blocks[0].from, [1u8; 32], "and it is the writer's");
        assert!(!server.seen_rooms().contains(&closed), "a room nobody may enter is never seen");

        // Both are in the room, so both hear its gossip; the closed room tells no one.
        server.dispatch(room, gossip(SyncMessage::Have { writer: [5u8; 32], length: 1 })).unwrap();
        assert_eq!(wait_for_inbound(&mut reader).await.len(), 1, "the reader hears the room");
        assert_eq!(wait_for_inbound(&mut writer).await.len(), 1, "the writer hears the room");
        server.dispatch(closed, gossip(SyncMessage::Have { writer: [5u8; 32], length: 1 })).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(writer.drain_inbound().is_empty(), "nothing of the closed room reaches a client");
    }
}
