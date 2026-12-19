//! `roomnet` — a pluggable, sans-IO room-replication layer over the L1 substrate.
//!
//! # Two tiers
//!
//! - **[`Room`] (Tier 1, shared, sans-IO).** One room = one autobase-linearized
//!   multiwriter log (a [`hypercore`] per writer) + a rolling finalized/live
//!   [`Projection`] + the block-sync state machine. No async, no I/O, no transport
//!   → it compiles to `wasm32` and runs identically on the node and in the browser.
//! - **[`RoomServer`] (Tier 2, node).** Owns many rooms and replicates remote ones
//!   on demand (IPFS-like). A browser client skips this and holds one [`Room`] per
//!   session.
//!
//! # Three pluggable seams
//!
//! - **[`Transport`]** — how [`Outbound`]s move (native: Iroh; browser: WebSocket to its homeserver).
//! - **[`StoreFactory`]/[`storage::Store`]** — where each writer's blocks live.
//! - **[`ProjectionSink`]** — where finalized projection versions are persisted.
//!
//! # Three lanes per verified ingest
//!
//! 1. **immediate** — fan the block out to clients ([`Fanout::Clients`]).
//! 2. **immediate** — durably store the block (the sync [`storage::Store`]).
//! 3. **deferred** — on autobase finality, fold the [`Projection`] and surface each
//!    finalized mutation via [`Room::poll_finalized`] (Lane 3, throttled by the driver).

pub mod admission;
pub mod authority;
pub mod config;
pub mod driver;
pub mod entry;
pub mod frame;
pub mod presence;
pub mod projection;
pub mod room;
pub mod server;
pub mod signal;
pub mod store;
pub mod sync;
pub mod testkit;
pub mod transport;
pub mod wire;

/// The real Iroh transport + tokio driver (native). Behind `iroh` so the default
/// build stays wasm-clean.
#[cfg(feature = "iroh")]
pub mod native;

/// A WebSocket [`Transport`] (browser + native WS-relay client). Behind `ws`; unlike
/// `iroh` it compiles for both native and `wasm32`.
#[cfg(feature = "ws")]
pub mod ws;

pub mod metrics;

pub use autobase::{NodeId, WriterKey};
/// The linearizer's work counters — what a room's ordering cost, countable from a
/// consumer's own benchmark (see [`autobase::metrics`]).
pub use autobase::metrics as order_metrics;
pub use admission::{Access, Admission, ConnectRequest, Grant};
pub use authority::{Authority, Verdict};
pub use config::{Origin, RoomConfig, ServerConfig};
pub use driver::Driver;
pub use entry::{Entry, EntryCodec};
pub use presence::Presence;
pub use signal::Signal;
pub use projection::Projection;
pub use room::{Error, Fanout, FeedSnapshot, Finalized, Outbound, PeerId, Reconfigured, Room, StoreErr};
pub use server::{AuthorityProvider, RoomId, RoomServer};
pub use store::{MemStoreFactory, StoreFactory};
#[cfg(unix)]
pub use store::{CachedFactory, CachedOpenError, DiskStoreFactory};
pub use sync::SyncMessage;
pub use transport::{Both, CompositeTransport, Inbound, ProjectionSink, Transport};

#[cfg(feature = "iroh")]
pub use native::{run_server, Answer, Command, DriverOpts, IrohConfig, IrohTransport, Requester, RoomPeers, Service};

#[cfg(feature = "ws")]
pub use ws::WsTransport;

#[cfg(all(feature = "ws", not(target_arch = "wasm32")))]
pub use ws::{ws_bytes, Connections, PresenceEvent, PresenceHub, WsServerTransport};

#[cfg(test)]
mod driver_tests;
#[cfg(test)]
mod tests;
