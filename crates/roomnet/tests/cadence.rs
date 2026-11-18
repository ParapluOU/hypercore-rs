//! Two drivers on a wire, with the periodic re-advert effectively switched off.
//!
//! This is the test that justifies ADR-0057. The driver used to shout every room's
//! head every few hundred milliseconds, and a late joiner depended on that shout:
//! its own hello is a zero-length `Have`, which asks nothing of anyone. If
//! answering the hello did not really work, this test would hang at an unconverged
//! joiner — with a keepalive of a million ticks there is no shout to fall back on.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use roomnet::testkit::{put, KvProjection};
use roomnet::{
    Driver, Fanout, Inbound, MemStoreFactory, Outbound, PeerId, RoomId, RoomServer, ServerConfig,
    Transport,
};

/// A keepalive long enough that nothing in this test is ever due: whatever
/// converges here converges because a hello was answered or a head changed.
const NEVER: u64 = 1_000_000;

const ROOM: RoomId = [7; 32];
const HOST: PeerId = [1; 32];
const JOINER: PeerId = [2; 32];

type Wire = Rc<RefCell<VecDeque<Inbound>>>;

/// One end of a two-node wire: what it dispatches arrives in the other's inbox.
struct End {
    me: PeerId,
    inbox: Wire,
    theirs: Wire,
}

impl Transport for End {
    type Error = ();

    fn dispatch(&mut self, room: RoomId, out: Outbound) -> Result<(), Self::Error> {
        match out.to {
            // Two nodes, so gossip and a targeted reply go to the same place. A
            // targeted reply to anyone else is dropped, as a relay would.
            Fanout::Gossip => {}
            Fanout::Peer(p) if p != self.me => {}
            Fanout::Peer(_) => return Ok(()),
            // Lane 1: local subscribers, no wire.
            Fanout::Clients => return Ok(()),
        }
        self.theirs.borrow_mut().push_back(Inbound { room, from: self.me, msg: out.msg });
        Ok(())
    }

    fn drain_inbound(&mut self) -> Vec<Inbound> {
        self.inbox.borrow_mut().drain(..).collect()
    }
}

fn server(seed: u8, indexers: Vec<[u8; 32]>) -> RoomServer<MemStoreFactory, KvProjection> {
    let cfg = ServerConfig {
        identity_seed: [seed; 32],
        indexers,
        replica_stale_after: None,
    };
    RoomServer::open(cfg, KvProjection::new(), |_room| MemStoreFactory)
}

#[test]
fn a_late_joiner_converges_with_no_periodic_readvertise() {
    let a: Wire = Rc::new(RefCell::new(VecDeque::new()));
    let b: Wire = Rc::new(RefCell::new(VecDeque::new()));

    // The host writes before anybody is listening — the case the periodic shout
    // used to be needed for.
    let mut host_server = server(1, vec![]);
    let host_key = host_server.host(ROOM).expect("the room opens").local_key();
    host_server
        .get_mut(ROOM)
        .expect("the room is there")
        .local_append(&put(b"play", b"the lost kite"))
        .expect("the append holds");

    let mut host = Driver::new(
        host_server,
        End { me: HOST, inbox: a.clone(), theirs: b.clone() },
        NEVER,
    );
    // The host's hello goes out, into nobody's ears.
    for _ in 0..5 {
        host.tick();
    }
    b.borrow_mut().clear();

    // Now somebody joins, agreeing with the host on who finalises.
    let mut joiner_server = server(2, vec![]);
    joiner_server
        .join_remote_with_indexers(ROOM, vec![host_key])
        .expect("the room is joined");
    let mut joiner = Driver::new(
        joiner_server,
        End { me: JOINER, inbox: b.clone(), theirs: a.clone() },
        NEVER,
    );

    // Neither side will ever re-advertise on a cadence. Converging is up to the
    // joiner's hello being answered.
    let mut saw = None;
    for _ in 0..40 {
        joiner.tick();
        host.tick();
        let held = joiner
            .server_mut()
            .get_mut(ROOM)
            .expect("the room is there")
            .snapshot_live()
            .get(b"play".as_slice())
            .map(Vec::clone);
        if held.is_some() {
            saw = held;
            break;
        }
    }

    assert_eq!(
        saw.as_deref(),
        Some(b"the lost kite".as_slice()),
        "a joiner that arrives after the writing converges because its hello is answered, \
         not because the room shouts on a timer"
    );
}

#[test]
fn and_then_hears_what_is_written_next() {
    let a: Wire = Rc::new(RefCell::new(VecDeque::new()));
    let b: Wire = Rc::new(RefCell::new(VecDeque::new()));

    let mut host_server = server(1, vec![]);
    let host_key = host_server.host(ROOM).expect("the room opens").local_key();
    let mut host = Driver::new(
        host_server,
        End { me: HOST, inbox: a.clone(), theirs: b.clone() },
        NEVER,
    );

    let mut joiner_server = server(2, vec![]);
    joiner_server
        .join_remote_with_indexers(ROOM, vec![host_key])
        .expect("the room is joined");
    let mut joiner = Driver::new(
        joiner_server,
        End { me: JOINER, inbox: b.clone(), theirs: a.clone() },
        NEVER,
    );

    // Introduce themselves to each other first.
    for _ in 0..5 {
        joiner.tick();
        host.tick();
    }

    // The host writes while the joiner is listening: the advert-on-change path.
    host.server_mut()
        .get_mut(ROOM)
        .expect("the room is there")
        .local_append(&put(b"scene", b"the harbour"))
        .expect("the append holds");

    let mut saw = None;
    for _ in 0..40 {
        host.tick();
        joiner.tick();
        let held = joiner
            .server_mut()
            .get_mut(ROOM)
            .expect("the room is there")
            .snapshot_live()
            .get(b"scene".as_slice())
            .map(Vec::clone);
        if held.is_some() {
            saw = held;
            break;
        }
    }

    assert_eq!(
        saw.as_deref(),
        Some(b"the harbour".as_slice()),
        "an edit reaches a peer already in the room, with no cadence to carry it"
    );
}
