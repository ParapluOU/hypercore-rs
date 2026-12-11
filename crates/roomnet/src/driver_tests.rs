//! Unit tests for the driver's advert cadence (step (c) of [`Driver::tick`]).
//!
//! What is asserted here is the shape of the gossip a quiet room produces. Before
//! the advert became conditional, every room shouted its head every
//! `announce_every_ticks` ticks whether or not anything had happened, and a joiner
//! depended on that shout to converge. These tests pin both halves of the change:
//! a quiet room is quiet, and a hello is answered.

use crate::driver::Driver;
use crate::config::ServerConfig;
use crate::room::{Fanout, Outbound, PeerId};
use crate::server::{RoomId, RoomServer};
use crate::store::MemStoreFactory;
use crate::sync::SyncMessage;
use crate::testkit::{put, KvProjection};
use crate::transport::{Inbound, Transport};


/// A transport that keeps what it was asked to send and hands back what it is
/// told to deliver. No sockets, no clock.
#[derive(Default)]
struct Recorder {
    sent: Vec<(RoomId, Outbound)>,
    inbox: Vec<Inbound>,
}

impl Recorder {
    /// The adverts sent for `room`: a `Head` or a `Have`, as `announce` emits.
    fn adverts(&self, room: RoomId) -> Vec<&SyncMessage> {
        self.sent
            .iter()
            .filter(|(id, out)| *id == room && out.to == Fanout::Gossip)
            .map(|(_, out)| &out.msg)
            .filter(|msg| matches!(msg, SyncMessage::Head { .. } | SyncMessage::Have { .. }))
            .collect()
    }
}

impl Transport for Recorder {
    type Error = ();

    fn dispatch(&mut self, room: RoomId, out: Outbound) -> Result<(), Self::Error> {
        self.sent.push((room, out));
        Ok(())
    }

    fn drain_inbound(&mut self) -> Vec<Inbound> {
        core::mem::take(&mut self.inbox)
    }
}

const ROOM: RoomId = [4; 32];

fn server() -> RoomServer<MemStoreFactory, KvProjection> {
    let cfg = ServerConfig {
        identity_seed: [1; 32],
        indexers: vec![],
        replica_stale_after: None,
    };
    RoomServer::open(cfg, KvProjection::new(), |_room| MemStoreFactory)
}

fn one_room(keepalive: u64) -> Driver<MemStoreFactory, KvProjection, Recorder> {
    let mut server = server();
    server.host(ROOM).expect("the room opens");
    Driver::new(server, Recorder::default(), keepalive)
}

#[test]
fn a_room_says_hello_once_and_then_holds_its_tongue() {
    // A long keepalive: nothing but the hello is due in this window.
    let mut driver = one_room(1_000);
    for _ in 0..200 {
        driver.tick();
    }
    assert_eq!(
        driver.transport().adverts(ROOM).len(),
        1,
        "a quiet room advertises once — its hello — not once every cadence"
    );
}

#[test]
fn an_advert_follows_a_change_at_once() {
    let mut driver = one_room(1_000);
    driver.tick();
    let after_hello = driver.transport().adverts(ROOM).len();

    driver
        .server_mut()
        .get_mut(ROOM)
        .expect("the room is there")
        .local_append(&put(b"k", b"v"))
        .expect("the append holds");
    driver.tick();

    let adverts = driver.transport().adverts(ROOM);
    assert_eq!(
        adverts.len(),
        after_hello + 1,
        "an append is advertised on the very next tick, not at the next cadence"
    );
    assert!(
        matches!(adverts.last(), Some(SyncMessage::Head { .. })),
        "and what it advertises is the new head: {:?}",
        adverts.last()
    );
}

#[test]
fn nothing_further_is_said_while_nothing_further_happens() {
    let mut driver = one_room(1_000);
    driver
        .server_mut()
        .get_mut(ROOM)
        .expect("the room is there")
        .local_append(&put(b"k", b"v"))
        .expect("the append holds");
    for _ in 0..100 {
        driver.tick();
    }
    let settled = driver.transport().adverts(ROOM).len();
    for _ in 0..100 {
        driver.tick();
    }
    assert_eq!(
        driver.transport().adverts(ROOM).len(),
        settled,
        "a room whose head has not moved repeats itself only for the keepalive"
    );
}

#[test]
fn the_keepalive_still_speaks_for_a_peer_whose_sync_stalled() {
    let mut driver = one_room(10);
    for _ in 0..100 {
        driver.tick();
    }
    let said = driver.transport().adverts(ROOM).len();
    assert!(
        said >= 9 && said <= 11,
        "a keepalive of ten ticks over a hundred ticks speaks about ten times, not once and not every tick: {said}"
    );
}

#[test]
fn a_keepalive_of_zero_leaves_only_the_advert_on_change() {
    let mut driver = one_room(0);
    for _ in 0..100 {
        driver.tick();
    }
    assert_eq!(
        driver.transport().adverts(ROOM).len(),
        1,
        "zero disables the keepalive; the hello that registers us with a relay stays"
    );

    driver
        .server_mut()
        .get_mut(ROOM)
        .expect("the room is there")
        .local_append(&put(b"k", b"v"))
        .expect("the append holds");
    driver.tick();
    assert_eq!(
        driver.transport().adverts(ROOM).len(),
        2,
        "and a change is still advertised with the keepalive off"
    );
}

#[test]
fn a_peers_hello_is_answered_once() {
    let mut server = server();
    let room = server.host(ROOM).expect("the room opens");
    room.local_append(&put(b"k", b"v")).expect("the append holds");

    let newcomer: PeerId = [9; 32];
    let hello = SyncMessage::Have { writer: [0; 32], length: 0 };

    let answer = room.on_inbound(newcomer, hello.clone()).expect("the hello is handled");
    let addressed: Vec<_> = answer
        .iter()
        .filter(|out| out.to == Fanout::Peer(newcomer))
        .map(|out| &out.msg)
        .collect();
    assert!(
        addressed.iter().any(|msg| matches!(msg, SyncMessage::Head { .. })),
        "a newcomer's hello is answered with what this room holds, addressed to it: {answer:?}"
    );

    let again = room.on_inbound(newcomer, hello).expect("the second frame is handled");
    assert!(
        !again.iter().any(|out| out.to == Fanout::Peer(newcomer)
            && matches!(out.msg, SyncMessage::Head { .. })),
        "and only its first frame is a hello — the answer is not repeated: {again:?}"
    );
}

#[test]
fn a_hello_from_a_room_with_nothing_in_it_is_still_answered() {
    let mut server = server();
    let room = server.host(ROOM).expect("the room opens");

    let newcomer: PeerId = [8; 32];
    let answer = room
        .on_inbound(newcomer, SyncMessage::Have { writer: [0; 32], length: 0 })
        .expect("the hello is handled");
    assert!(
        answer.iter().any(|out| out.to == Fanout::Peer(newcomer)
            && matches!(out.msg, SyncMessage::Have { length: 0, .. })),
        "an empty room answers with its own zero-length Have, which is what registers it: {answer:?}"
    );
}

#[test]
fn remembering_who_was_greeted_is_bounded() {
    let mut server = server();
    let room = server.host(ROOM).expect("the room opens");
    room.local_append(&put(b"k", b"v")).expect("the append holds");

    // Far more strangers than the room will remember. Each is greeted once; what
    // is asserted is that the room does not grow a record per stranger for ever.
    let mut greetings = 0;
    for n in 0..6000u32 {
        let mut peer: PeerId = [0; 32];
        peer[..4].copy_from_slice(&n.to_be_bytes());
        let answer = room
            .on_inbound(peer, SyncMessage::Have { writer: [0; 32], length: 0 })
            .expect("the hello is handled");
        if answer.iter().any(|out| out.to == Fanout::Peer(peer)) {
            greetings += 1;
        }
    }
    assert_eq!(greetings, 6000, "every stranger is greeted");
    assert!(
        room.greeted_len() <= 4096,
        "but the room remembers at most its bound, not one record per stranger: {}",
        room.greeted_len()
    );
}

/// An op authored into a room this endpoint does not hold is refused, naming the
/// room (ADR-0061). It answered `Ok(())` until then, which told the writer their
/// work was in their log when nothing had been appended and nothing would ever be
/// replicated — the one thing that could tell them otherwise is this error.
#[test]
fn an_op_into_a_room_that_is_not_held_is_refused_by_name() {
    let mut driver = one_room(1_000);
    const STRANGER: RoomId = [9; 32];

    let refused = driver.append(STRANGER, &put(b"k", b"v"));

    match refused {
        Err(crate::room::Error::NotHeld(named)) => assert_eq!(
            named, STRANGER,
            "the refusal names the room that was not held, not the one that was"
        ),
        other => panic!("an unheld room must be refused by name, got {other:?}"),
    }
    assert!(
        driver.transport().sent.is_empty(),
        "and nothing was put on the wire for a room with no log to append to"
    );
}

/// The control for the refusal above, so that test cannot pass by refusing
/// everything: the room this driver *does* hold still takes an op and advertises it.
#[test]
fn a_room_that_is_held_still_takes_an_op() {
    let mut driver = one_room(1_000);

    driver.append(ROOM, &put(b"k", b"v")).expect("the held room takes the op");
    driver.tick();

    assert!(
        matches!(driver.transport().adverts(ROOM).last(), Some(SyncMessage::Head { .. })),
        "and the head it now holds is advertised"
    );
}
