//! A bus that hands over to its next instance, which serves its clients on, on the same
//! connections, as if nothing happened.
#![cfg(all(feature = "testing", target_os = "linux"))]

use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    pin::pin,
    ptr,
    rc::Rc,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, Context};
use busd::{
    bus::{Bus, Handover, STOP_TIMEOUT},
    config::Config,
    peers::Peers,
    policy::{Ids, Policy},
    testing::{self, call_bus, init_tracing, unix_address, within, WAIT},
    user::Resources,
};
use futures_util::{
    future::{select, Either},
    StreamExt,
};
use ntest::timeout;
use zbus::{
    connection,
    fdo::{self, DBusProxy, MonitoringProxy, RequestNameFlags},
    message,
    names::BusName,
    proxy::CacheProperties,
    wire::Fd,
    Connection, MatchRule, Message, MessageStream,
};
use zoter::Save;
use zruntime::SharedRuntime;

/// The clients keep their unique names and the names that they own, and a client that connects
/// once the next instance runs gets the number after theirs.
#[test]
#[timeout(30000)]
fn smoke() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;

        let service = connection::Builder::address(address.as_str())
            .name(SERVICE)
            .build()
            .await
            .unwrap();
        let client = connect(&address).await;
        let dbus = DBusProxy::new(&client).await.unwrap();
        let owner = dbus
            .get_name_owner(BusName::try_from(SERVICE).unwrap())
            .await
            .unwrap();
        assert_eq!(owner.as_str(), service.unique_name().unwrap().as_str());

        let handover = bus.hand_over().await;
        assert_eq!(handover.clients().len(), 2);
        let bus = Running::take_over(handover).await;

        let owner = dbus
            .get_name_owner(BusName::try_from(SERVICE).unwrap())
            .await
            .unwrap();
        assert_eq!(owner.as_str(), service.unique_name().unwrap().as_str());
        // A client that connects now gets a number after those of the others.
        let late = connect(&address).await;
        assert_eq!(late.unique_name().unwrap().as_str(), ":busd.3");

        bus.finish().await;
    });
}

/// The next instance tells the credentials of a client that it took over, as the previous one did.
/// They are the credentials that the client's socket reports.
#[test]
#[timeout(30000)]
fn credentials_of_a_client_that_was_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let client = connect(&address).await;
        let name = BusName::from(client.unique_name().unwrap().clone());
        check_credentials(&DBusProxy::new(&client).await.unwrap(), name.clone()).await;
        let bus = bus.restart().await;

        let asker = connect(&address).await;
        let dbus = DBusProxy::new(&asker).await.unwrap();
        let uid = dbus.get_connection_unix_user(name.clone()).await.unwrap();
        assert_eq!(uid, busd::process::getuid());
        let pid = dbus
            .get_connection_unix_process_id(name.clone())
            .await
            .unwrap();
        assert_eq!(pid, std::process::id());
        check_credentials(&dbus, name).await;

        bus.finish().await;
    });
}

/// A method call that is still waiting for its reply as the bus hands over gets the reply from the
/// next instance: the service only answers once the bus has changed hands.
#[test]
#[timeout(30000)]
fn pending_call_gets_its_reply() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let service = connect(&address).await;
        request_name(&service, SERVICE).await;
        let mut calls = MessageStream::from(&service);
        let caller = connect(&address).await;

        // The call has reached the service by the time the bus hands over, so the bus has noted
        // that it waits for a reply.
        let call = zruntime::spawn({
            let caller = caller.clone();
            async move {
                caller
                    .call_method(Some(SERVICE), PATH, Some(INTERFACE), "Ping", &())
                    .await
            }
        });
        let ping = next_message(&mut calls, |msg| is_call(msg, "Ping")).await;
        let bus = bus.restart().await;
        service.reply(&ping.header(), &"Pong").await.unwrap();

        let reply = within(call).await.unwrap().unwrap();
        assert_eq!(reply.body().deserialize::<String>().unwrap(), "Pong");

        bus.finish().await;
    });
}

/// If the connection of the callee is missing from a hand-over, the next instance of the bus sends
/// a `NoReply` error to the caller.
#[test]
#[timeout(30000)]
fn pending_call_to_a_missing_client_gets_an_error() {
    init_tracing();

    let reply = busd::testing::block_on(call_to_a_missing_client(Resources::MAX_PER_USER));
    assert!(
        matches!(reply, Err(zbus::Error::FDO(ref e)) if matches!(**e, fdo::Error::NoReply(_))),
        "the caller got {reply:?}"
    );
}

/// The next instance goes by the maximum of each user from its first message on. If it may keep no
/// more for the user of a caller than the caller's connection, it can't keep the `NoReply` error
/// for the caller. So it disconnects the caller.
#[test]
#[timeout(30000)]
fn maximum_from_the_first_message() {
    init_tracing();

    let max = busd::connection::Connection::RESOURCES;
    let reply = busd::testing::block_on(call_to_a_missing_client(max));
    assert!(
        matches!(reply, Err(zbus::Error::InputOutput(_))),
        "the caller got {reply:?}"
    );
}

/// The outcome of a call that waits as the bus hands over, if the connection of the callee is
/// missing from the hand-over, and the next instance keeps up to `max` for each user.
async fn call_to_a_missing_client(max: Resources) -> zbus::Result<Message> {
    let (bus, address) = start().await;
    let service = connect(&address).await;
    request_name(&service, SERVICE).await;
    let mut calls = MessageStream::from(&service);
    let caller = connect(&address).await;
    let call = zruntime::spawn(async move {
        caller
            .call_method(Some(SERVICE), PATH, Some(INTERFACE), "Ping", &())
            .await
    });
    next_message(&mut calls, |msg| is_call(msg, "Ping")).await;

    let mut handover = bus.hand_over().await;
    let missing = id_of(&service);
    handover.clients_mut().retain(|client| client.id != missing);
    let next = Bus::take_over(handover, None, Rc::default(), max).await;
    let bus = Running::new(next.unwrap());
    let reply = within(call).await.unwrap();
    bus.finish().await;

    reply
}

/// Like the instance that hands over, the next one keeps the clients, their names and match rules,
/// and the calls that wait for their replies, for their users. If those are all that it may keep
/// for their user, it takes no other match rule until a client removes one, and no other client or
/// name until the call gets its reply.
#[test]
#[timeout(30000)]
fn what_the_bus_keeps_for_users_is_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let service = connect(&address).await;
        request_name(&service, SERVICE).await;
        let mut calls = MessageStream::from(&service);
        let caller = connect(&address).await;
        let call = zruntime::spawn({
            let caller = caller.clone();
            async move {
                caller
                    .call_method(Some(SERVICE), PATH, Some(INTERFACE), "Ping", &())
                    .await
            }
        });
        let ping = next_message(&mut calls, |msg| is_call(msg, "Ping")).await;
        let service_dbus = DBusProxy::new(&service).await.unwrap();
        let caller_dbus = DBusProxy::new(&caller).await.unwrap();
        service_dbus.add_match_rule(signal_rule("A")).await.unwrap();

        // The two clients, the name and the call are all of the objects that the next instance
        // keeps for their user, the user of the tests.
        let max = Resources {
            num_match_rules: 1,
            num_objects: 4,
            ..Resources::MAX_PER_USER
        };
        let handover = bus.hand_over().await;
        let next = Bus::take_over(handover, None, Rc::default(), max);
        let bus = Running::new(next.await.unwrap());
        let added = caller_dbus.add_match_rule(signal_rule("B")).await;
        assert!(
            matches!(added, Err(fdo::Error::LimitsExceeded(_))),
            "the client that adds a rule got {added:?}"
        );
        service_dbus
            .remove_match_rule(signal_rule("A"))
            .await
            .unwrap();
        caller_dbus.add_match_rule(signal_rule("B")).await.unwrap();
        let refused = connection::Builder::address(address.as_str()).build().await;
        assert!(refused.is_err(), "the bus took another client of the user");
        let requested = caller_dbus
            .request_name(
                "org.zbus.Another".try_into().unwrap(),
                RequestNameFlags::empty(),
            )
            .await;
        assert!(
            matches!(requested, Err(fdo::Error::LimitsExceeded(_))),
            "the client that requests a name got {requested:?}"
        );

        service.reply(&ping.header(), &"Pong").await.unwrap();
        within(call).await.unwrap().unwrap();
        let _late = connect(&address).await;

        bus.finish().await;
    });
}

/// The next instance goes by the policy that it is given from the first message of each client
/// that it took over, with nothing set on it once it has them: it refuses what its policy denies
/// to a call that a client made while no instance served it, which the previous instance, with its
/// open policy, would have let through.
#[test]
#[timeout(30000)]
fn policy_from_the_first_message() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let client = connect(&address).await;
        request_name(&client, "org.zbus.Handover.Before").await;

        let handover = bus.hand_over().await;
        let late = zruntime::spawn({
            let client = client.clone();
            async move {
                let name = "org.zbus.Handover.Late";

                client
                    .call_method(
                        Some(BUS_NAME),
                        BUS_PATH,
                        Some(BUS_NAME),
                        "RequestName",
                        &(name, 0u32),
                    )
                    .await
            }
        });
        // The call goes out before the next instance is there to take it.
        let _ = SharedRuntime::current()
            .unwrap()
            .sleep(Duration::ZERO)
            .await;
        let policy = Rc::new(owns_no_name());
        let bus = Bus::take_over(handover, None, policy, Resources::MAX_PER_USER)
            .await
            .unwrap();
        let (bus, _) = serve(bus);

        let refused = within(late).await.unwrap().map_err(fdo::Error::from);
        assert!(
            matches!(
                &refused,
                Err(fdo::Error::AccessDenied(why)) if why == "Request to own name refused by policy"
            ),
            "The next instance didn't refuse the name: {refused:?}"
        );
        // The policy lets the client talk to the bus.
        get_id(&client).await;

        bus.finish().await;
    });
}

/// The match rules of a client outlive the hand-over: the signals that match the rule of a client
/// reach it from the next instance, and the signals that don't match it still do not.
#[test]
#[timeout(30000)]
fn signals_follow_match_rules() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let receiver = connect(&address).await;
        let mut signals = listen(&receiver, signal_rule("Wanted")).await;
        let emitter = connect(&address).await;
        let bus = bus.restart().await;

        // The signals of one sender arrive in the order that it emits them, so the second is the
        // first that the receiver gets if the bus keeps the first from it, as it should.
        emit(&emitter, "Unwanted").await;
        emit(&emitter, "Wanted").await;
        let signal = next_message(&mut signals, of_interface).await;
        assert_eq!(signal.header().member().unwrap().as_str(), "Wanted");

        bus.finish().await;
    });
}

/// The signals that are on their way as the bus hands over all arrive, in the order that they were
/// emitted, none missing and none twice, and neither the connection of their sender nor that of
/// their receiver breaks: what the sender emits meanwhile waits for the next instance.
#[test]
#[timeout(60000)]
fn traffic_in_flight() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let receiver = connect(&address).await;
        let signals = listen(&receiver, signal_rule("Tick")).await;
        let sender = connect(&address).await;

        let received = Arc::new(AtomicU32::new(0));
        let receiving = zruntime::spawn(receive_ticks(signals, received.clone()));
        let sending = zruntime::spawn(send_ticks(sender.clone(), 0..TICKS, 0));

        // The receiver has to go on reading while the bus hands over, as the bus forwards all that
        // it read of the sender first. Most of the signals are still to come by then.
        wait_until(|| received.load(Ordering::Relaxed) >= TICKS / 5).await;
        let handover = bus.hand_over().await;
        assert!(
            received.load(Ordering::Relaxed) < TICKS,
            "All of the signals came through before the bus handed over"
        );
        let bus = Running::take_over(handover).await;

        within(sending).await.unwrap().unwrap();
        let ticks = within(receiving).await.unwrap().unwrap();
        assert_eq!(ticks, (0..TICKS).collect::<Vec<_>>());
        get_id(&sender).await;
        get_id(&receiver).await;

        bus.finish().await;
    });
}

/// The calls to the bus itself that it took but did not answer when it hands over are answered
/// before it lets go of its clients, and the next instance answers the others: each call gets
/// exactly one reply, and every `NameAcquired` and `NameOwnerChanged` signal that a call causes
/// arrives exactly once.
#[test]
#[timeout(60000)]
fn calls_to_the_bus_get_their_replies() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let caller = connect(&address).await;
        // The caller watches the names that it asks for change owners, besides owning them.
        let messages = listen(&caller, owner_changes_rule()).await;
        let calls: Vec<_> = (0..CALLS).map(request_name_call).collect();
        let serials: HashSet<_> = calls
            .iter()
            .map(|call| call.primary_header().serial_num().get())
            .collect();

        let replied = Arc::new(AtomicU32::new(0));
        let answers = zruntime::spawn(collect_answers(messages, serials.clone(), replied.clone()));
        let sending = zruntime::spawn(send_all(caller.clone(), calls));

        // The caller sends the calls faster than the bus answers them. So a good many are still on
        // their way once the first replies are out.
        wait_until(|| replied.load(Ordering::Relaxed) >= CALLS / 50).await;
        let bus = bus.restart().await;

        within(sending).await.unwrap().unwrap();
        let answers = within(answers).await.unwrap().unwrap();
        let replies = answers
            .replies
            .into_iter()
            .filter(|serial| serials.contains(serial))
            .collect();
        assert_each_once("Replies", replies, serials.into_iter().collect());
        let names: Vec<_> = (0..CALLS).map(name_of).collect();
        assert_each_once("`NameAcquired` signals", answers.acquired, names.clone());
        assert_each_once("`NameOwnerChanged` signals", answers.changed, names);
        get_id(&caller).await;

        bus.finish().await;
    });
}

/// A receiver that stops taking signals is handed over with what the bus didn't write to it. The
/// next instance serves the others on, and writes the rest to the receiver as it reads again. So
/// the receiver gets all of the signals, once and in order, and those that come after them.
#[test]
#[timeout(30000)]
fn slow_receiver_is_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        let peers = bus.peers().clone();
        let (bus, address) = serve(bus);
        let mut receiver = connect(&address).await;
        let mut signals = listen(&receiver, signal_rule("Tick")).await;
        // With its queue of one signal, it takes few signals to fill the receiver, once it stops
        // taking them: the queue, its socket and the socket of the bus for it fill up in turn. The
        // bus then keeps the signals after them.
        receiver.set_max_queued(NonZeroUsize::MIN);
        let sender = connect(&address).await;

        send_ticks(sender.clone(), 0..CHUNKS, CHUNK).await.unwrap();
        let mut ticks = Vec::new();
        for _ in 0..TAKEN {
            ticks.push(next_tick(&mut signals).await.unwrap());
        }
        until_stalled(&peers, &receiver).await;

        let handover = within(bus.hand_over()).await;
        assert!(
            unwritten_len(&handover, &receiver) > 0,
            "The bus wrote the receiver all that it sent"
        );
        let bus = Running::take_over(handover).await;

        // The next instance serves the sender, though the receiver takes nothing yet.
        get_id(&sender).await;
        for _ in TAKEN..CHUNKS {
            ticks.push(next_tick(&mut signals).await.unwrap());
        }
        // The next instance passes the signals on as well.
        send_ticks(sender.clone(), CHUNKS..CHUNKS + MORE, 0)
            .await
            .unwrap();
        for _ in 0..MORE {
            ticks.push(next_tick(&mut signals).await.unwrap());
        }
        assert_eq!(ticks, (0..CHUNKS + MORE).collect::<Vec<_>>());
        get_id(&receiver).await;

        bus.finish().await;
    });
}

/// The messages of a client that the bus didn't take by the time that it paused go to the next
/// instance, which passes them on.
///
/// They are in the bytes that the bus read from the sender and didn't take, or still in the
/// sender's socket, which goes to the next instance too. The receiver gets them all, once and in
/// order.
#[test]
#[timeout(30000)]
fn messages_that_the_bus_did_not_take_are_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let receiver = connect(&address).await;
        let mut signals = listen(&receiver, signal_rule("Tick")).await;
        let path = testing::path_of(&address);
        let mut sender = zruntime::unblock(move || BatchClient::connect(&path))
            .await
            .unwrap();
        let sender_id = id_of(&receiver) + 1;

        // The bus runs on this thread too, so it takes nothing before the hand-over starts. The
        // signals are many more than it takes at a time.
        let batch: Vec<_> = (0..BATCHED).map(tick_signal).collect();
        sender.send(&batch).unwrap();
        let handover = within(bus.hand_over()).await;
        let client = handover
            .clients()
            .iter()
            .find(|client| client.id == sender_id)
            .expect("The sender wasn't handed over");
        let socket = client.connection.fds()[0];
        let unread = testing::unread(socket).unwrap();
        assert!(
            client.connection.unread_len() + unread > 0,
            "The bus took all of the signals"
        );
        let bus = Running::take_over(handover).await;

        for expected in 0..BATCHED {
            assert_eq!(next_tick(&mut signals).await.unwrap(), expected);
        }
        get_id(&receiver).await;

        bus.finish().await;
    });
}

/// The signal number `tick` that `send_ticks` would emit, as a message.
fn tick_signal(tick: u32) -> Message {
    Message::signal(PATH, INTERFACE, "Tick")
        .build(&(tick, ""))
        .unwrap()
}

/// How many signals `messages_that_the_bus_did_not_take_are_handed_over` has a client send in one
/// go. They fit in the socket of the client.
const BATCHED: u32 = 300;

/// A bus that was given its socket, as by socket activation, hands over without it: the socket is
/// the activator's, which gives it to the next instance. The clients keep their names and
/// connections, a client that connects later finds the same socket, and the bus leaves the file of
/// the socket be.
#[test]
#[timeout(30000)]
fn bus_on_a_given_socket_hands_over() {
    init_tracing();

    busd::testing::block_on(async {
        let path = testing::socket_path();
        let listener = UnixListener::bind(&path).unwrap();
        let activator_copy = OwnedFd::from(listener.try_clone().unwrap());
        let bus = Bus::for_listener(OwnedFd::from(listener)).await.unwrap();
        let (bus, address) = serve(bus);
        let owner = connect(&address).await;
        request_name(&owner, SERVICE).await;
        let client = connect(&address).await;

        let handover = bus.hand_over().await;
        assert!(handover.listener().is_none());
        let bus = Bus::take_over(
            handover,
            Some(activator_copy),
            Rc::default(),
            Resources::MAX_PER_USER,
        )
        .await
        .unwrap();
        let (bus, _) = serve(bus);

        let dbus = DBusProxy::new(&client).await.unwrap();
        let name = BusName::try_from(SERVICE).unwrap();
        let found = dbus.get_name_owner(name).await.unwrap();
        assert_eq!(found.as_str(), owner.unique_name().unwrap().as_str());
        let late = connect(&address).await;
        assert_eq!(late.unique_name().unwrap().as_str(), ":busd.3");
        get_id(&owner).await;

        bus.finish().await;
        assert!(std::path::Path::new(&path).exists());
        std::fs::remove_file(&path).unwrap();
    });
}

/// A receiver that doesn't take signals is handed over twice in a row, each time with what no
/// instance wrote to it. That is the rest of what the first instance left to write to it, and the
/// signals that the second one took for it. The receiver gets all of them, once and in order, from
/// the third instance.
#[test]
#[timeout(30000)]
fn slow_receiver_is_handed_over_twice() {
    init_tracing();

    busd::testing::block_on(async {
        let bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        let peers = bus.peers().clone();
        let (bus, address) = serve(bus);
        let mut receiver = connect(&address).await;
        let mut signals = listen(&receiver, signal_rule("Tick")).await;
        // Mind the queue of one signal: see `slow_receiver_is_handed_over`.
        receiver.set_max_queued(NonZeroUsize::MIN);
        let sender = connect(&address).await;

        send_ticks(sender.clone(), 0..CHUNKS, CHUNK).await.unwrap();
        until_stalled(&peers, &receiver).await;
        let handover = within(bus.hand_over()).await;
        let first = unwritten_len(&handover, &receiver);
        let bus = Running::take_over(handover).await;

        // The next instance answers the sender once it took its signals.
        send_ticks(sender.clone(), CHUNKS..2 * CHUNKS, CHUNK)
            .await
            .unwrap();
        get_id(&sender).await;
        let handover = within(bus.hand_over()).await;
        let second = unwritten_len(&handover, &receiver);
        assert!(
            0 < first && first < second,
            "The first instance left {first} bytes to write, and the second one {second}"
        );
        let bus = Running::take_over(handover).await;

        for expected in 0..2 * CHUNKS {
            assert_eq!(next_tick(&mut signals).await.unwrap(), expected);
        }
        get_id(&sender).await;
        get_id(&receiver).await;

        bus.finish().await;
    });
}

/// A client that goes while the bus hands over, so that its socket is closed by the time the next
/// instance serves it, is cleaned up by that instance as by any bus: the other clients are told
/// that it and the name that it owned lost their owner.
#[test]
#[timeout(30000)]
fn closed_client_is_cleaned_up() {
    init_tracing();

    busd::testing::block_on(client_leaves(Leaves::Closes));
}

/// A client that sends a signal and goes while the bus pauses, once the bus takes no more of its
/// messages, as another client holds the pause up with its handshake, has its signal passed on all
/// the same, by the bus that read it, which cleans up after it too, rather than hand it over.
#[test]
#[timeout(30000)]
fn signal_of_a_client_that_goes_while_the_bus_pauses_is_passed_on() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let path = testing::path_of(&address);
        let receiver = connect(&address).await;
        let mut signals = listen(&receiver, signal_rule("Bye")).await;
        let mut changes = listen(&receiver, owner_changes_rule()).await;
        let mut leaver = {
            let path = path.clone();
            zruntime::unblock(move || BatchClient::connect(&path))
                .await
                .unwrap()
        };
        // The bus numbers its clients in the order that they connect.
        let leaver_id = id_of(&receiver) + 1;
        let _late = zruntime::unblock(move || LateClient::connect(&path))
            .await
            .unwrap();
        let runtime = SharedRuntime::current().unwrap();

        let handing_over = pin!(bus.hand_over());
        let Either::Right((_, handing_over)) =
            select(handing_over, pin!(runtime.sleep(PAUSE))).await
        else {
            panic!("The bus handed over before the handshake of the other client ended");
        };
        // The bus paused the leaver by now. Its connection ends once the bus read the signal.
        let bye = Message::signal(PATH, INTERFACE, "Bye").build(&()).unwrap();
        leaver.send(&[bye]).unwrap();
        leaver.0.shutdown(Shutdown::Write).unwrap();
        let handover = handing_over.await;
        let clients: Vec<_> = handover.clients().iter().map(|client| client.id).collect();
        assert!(
            !clients.contains(&leaver_id),
            "The client that went was handed over"
        );
        let bus = Running::take_over(handover).await;

        next_message(&mut signals, |msg| is_signal(msg, "Bye")).await;
        let leaver_name = format!(":busd.{leaver_id}");
        expect_gone(&mut changes, &leaver_name, &[&leaver_name]).await;

        bus.finish().await;
    });
}

/// A client whose socket is missing from the ones that the bus handed over, as when the service
/// manager that held them let go of the socket of a client that went, is cleaned up by the next
/// instance as by any bus: the other clients are told that it and the name that it owned lost
/// their owner.
#[test]
#[timeout(30000)]
fn missing_client_is_cleaned_up() {
    init_tracing();

    busd::testing::block_on(client_leaves(Leaves::Missing));
}

/// The names of clients that went while the bus handed over pass on to the clients that queued for
/// them before the next instance serves anyone: a call to each name that waited in the socket of
/// its caller reaches the client that took the name over.
#[test]
#[timeout(30000)]
fn names_of_missing_clients_pass_on() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let names = [format!("{LEAVER}0"), format!("{LEAVER}1")];
        let leavers = [connect(&address).await, connect(&address).await];
        for (leaver, name) in leavers.iter().zip(&names) {
            request_name(leaver, name).await;
        }
        // Each of those that go queues for the name of the other one too.
        for (leaver, name) in leavers.iter().rev().zip(&names) {
            request_name(leaver, name).await;
        }
        let mut heirs = Vec::new();
        for name in &names {
            let heir = connect(&address).await;
            request_name(&heir, name).await;
            let calls = MessageStream::from(&heir);
            heirs.push((heir, calls));
        }
        let caller = connect(&address).await;
        let mut replies = MessageStream::from(&caller);

        let mut handover = bus.hand_over().await;
        let gone: Vec<_> = leavers.iter().map(id_of).collect();
        handover
            .clients_mut()
            .retain(|client| !gone.contains(&client.id));
        // The calls wait in the socket of the caller, which no instance of the bus reads now.
        let mut serials = Vec::new();
        for name in &names {
            let call = Message::method_call(PATH, "Ping")
                .destination(name.as_str())
                .interface(INTERFACE)
                .build(&())
                .unwrap();
            caller.send(&call).await.unwrap();
            serials.push(call.primary_header().serial_num());
        }
        let bus = Running::take_over(handover).await;

        for ((heir, calls), serial) in heirs.iter_mut().zip(serials) {
            let ping = next_message(calls, |msg| is_call(msg, "Ping")).await;
            heir.reply(&ping.header(), &"Pong").await.unwrap();
            let reply = next_message(&mut replies, |msg| {
                msg.header().reply_serial() == Some(serial)
            })
            .await;
            assert_eq!(reply.message_type(), message::Type::MethodReturn);
        }

        bus.finish().await;
    });
}

/// A monitor is still one after the hand-over: it gets the messages that others send each other,
/// whether they are signals, calls or replies.
#[test]
#[timeout(30000)]
fn monitor_keeps_monitoring() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let monitor = connect(&address).await;
        let mut monitored = MessageStream::from(&monitor);
        MonitoringProxy::builder(&monitor)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .unwrap()
            .become_monitor(&[], 0)
            .await
            .unwrap();
        let client = connect(&address).await;
        let bus = bus.restart().await;

        emit(&client, "Monitored").await;
        let reply = client
            .call_method(Some(BUS_NAME), BUS_PATH, Some(BUS_NAME), "GetId", &())
            .await
            .unwrap();
        let serial = reply.header().reply_serial().unwrap();

        // The client sent the signal before it made the call, so the monitor gets them in that
        // order.
        next_message(&mut monitored, |msg| is_signal(msg, "Monitored")).await;
        let call = next_message(&mut monitored, |msg| is_call(msg, "GetId")).await;
        assert_eq!(call.primary_header().serial_num(), serial);
        next_message(&mut monitored, |msg| {
            msg.message_type() == message::Type::MethodReturn
                && msg.header().reply_serial() == Some(serial)
        })
        .await;

        bus.finish().await;
    });
}

/// A client in the middle of a message as the bus hands over doesn't hold the hand-over up, which
/// takes less than [`STOP_TIMEOUT`], the time that a client in the middle of its handshake has: the
/// bus hands the client over with the part of the message that it read, and the next instance
/// answers the message once the client sends the rest of it.
#[test]
#[timeout(30000)]
fn client_in_the_middle_of_a_message_is_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let bystander = connect(&address).await;
        let path = testing::path_of(&address);
        let stuck = zruntime::unblock(move || StuckClient::connect(&path))
            .await
            .unwrap();
        // The bus numbers its clients in the order that they connect.
        let stuck_id = id_of(&bystander) + 1;

        let started = Instant::now();
        let handover = bus.hand_over().await;
        let took = started.elapsed();
        assert!(took < STOP_TIMEOUT, "The bus handed over after {took:?}");
        let mut clients: Vec<_> = handover.clients().iter().map(|client| client.id).collect();
        clients.sort();
        assert_eq!(clients, [id_of(&bystander), stuck_id]);
        let bus = Running::take_over(handover).await;

        zruntime::unblock(move || stuck.finish()).await.unwrap();
        get_id(&bystander).await;

        bus.finish().await;
    });
}

/// File descriptors that a client sends ahead of the message that they are for, as the
/// specification allows, which the bus read but no message took by the time that it hands over,
/// go to the next instance, which passes them on with that message.
#[test]
#[timeout(30000)]
fn fds_sent_ahead_are_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let receiver = connect(&address).await;
        let mut messages = MessageStream::from(&receiver);
        let destination = receiver.unique_name().unwrap().to_string();
        let path = testing::path_of(&address);
        // What goes into one end of the pair comes out of the other, which tells that the end that
        // the receiver gets is the one that the sender sent.
        let (sent, mut kept) = UnixStream::pair().unwrap();
        let mut sender = zruntime::unblock(move || FdClient::connect(&path, sent))
            .await
            .unwrap();
        let sender_id = id_of(&receiver) + 1;

        let handover = bus.hand_over().await;
        let client = handover
            .clients()
            .iter()
            .find(|client| client.id == sender_id)
            .expect("The sender wasn't handed over");
        // Its socket, and the file descriptor that it sent ahead.
        assert_eq!(client.connection.fds().len(), 2);
        let bus = Running::take_over(handover).await;

        zruntime::unblock(move || sender.send_for_fd(&destination))
            .await
            .unwrap();
        let signal = next_message(&mut messages, |msg| is_signal(msg, "Fd")).await;
        let fd: zbus::wire::OwnedFd = signal.body().deserialize().unwrap();
        let mut received = UnixStream::from(OwnedFd::from(fd));
        received.write_all(b"ping").unwrap();
        let mut ping = [0; 4];
        kept.read_exact(&mut ping).unwrap();
        assert_eq!(&ping, b"ping");

        bus.finish().await;
    });
}

/// A client that ends its handshake while the bus pauses, with its `Hello` in the same write,
/// pauses as soon as it does, rather than once the time for handshakes is up, and is handed over
/// with its `Hello`: the next instance answers that, and gives the client its unique name.
#[test]
#[timeout(30000)]
fn client_whose_handshake_ends_while_the_bus_pauses_is_handed_over() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let watcher = connect(&address).await;
        let path = testing::path_of(&address);
        let late = zruntime::unblock(move || LateClient::connect(&path))
            .await
            .unwrap();
        // The bus numbers its clients in the order that they connect.
        let late_id = id_of(&watcher) + 1;
        // Keeps the connection of the client open once its handshake is over.
        let _late_socket = late.0.try_clone().unwrap();
        let runtime = SharedRuntime::current().unwrap();

        let started = Instant::now();
        let handing_over = pin!(bus.hand_over());
        let Either::Right((_, handing_over)) =
            select(handing_over, pin!(runtime.sleep(PAUSE))).await
        else {
            panic!("The bus handed over before the handshake of the client ended");
        };
        let ending = zruntime::unblock(move || late.finish());
        let handover = handing_over.await;
        let took = started.elapsed();
        assert!(
            took < STOP_TIMEOUT,
            "The bus handed over after {took:?}, once the time for handshakes was up"
        );
        let clients: Vec<_> = handover.clients().iter().map(|client| client.id).collect();
        assert!(
            clients.contains(&late_id),
            "The client wasn't handed over: {clients:?}"
        );
        let bus = Running::take_over(handover).await;

        ending.await.unwrap();
        let late_name = format!(":busd.{late_id}");
        let owner = DBusProxy::new(&watcher)
            .await
            .unwrap()
            .get_name_owner(late_name.as_str().try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(owner.as_str(), late_name);

        bus.finish().await;
    });
}

/// A client still in the middle of its handshake once the time for that is up, as the bus hands
/// over, gets disconnected then, before it has a name, rather than handed over: the end of its
/// handshake, with its `Hello` in the same write, finds it disconnected, and the next instance
/// knows nothing of it, nor does any other client.
#[test]
#[timeout(30000)]
fn client_whose_handshake_ends_too_late_is_disconnected() {
    init_tracing();

    busd::testing::block_on(async {
        let (bus, address) = start().await;
        let watcher = connect(&address).await;
        let mut changes = listen(&watcher, owner_changes_rule()).await;
        let path = testing::path_of(&address);
        let late = zruntime::unblock(move || LateClient::connect(&path))
            .await
            .unwrap();
        // The bus numbers its clients in the order that they connect.
        let late_name = format!(":busd.{}", id_of(&watcher) + 1);

        let started = Instant::now();
        let handover = bus.hand_over().await;
        let took = started.elapsed();
        assert!(
            took >= STOP_TIMEOUT,
            "The bus handed over after {took:?}, before the time for handshakes was up"
        );
        let error = zruntime::unblock(move || late.finish())
            .await
            .expect_err("The bus answered the client");
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
            ),
            "The client wasn't disconnected: {error}"
        );
        let clients: Vec<_> = handover.clients().iter().map(|client| client.id).collect();
        assert_eq!(clients, [id_of(&watcher)]);
        let bus = Running::take_over(handover).await;

        // The next instance knows nothing of the client, and tells nothing of it.
        let owner = DBusProxy::new(&watcher)
            .await
            .unwrap()
            .get_name_owner(late_name.as_str().try_into().unwrap())
            .await;
        assert!(owner.is_err(), "The client owns its name: {owner:?}");
        let more = SharedRuntime::current().unwrap().timeout(
            QUIET,
            next_message(&mut changes, |msg| is_signal(msg, "NameOwnerChanged")),
        );
        if let Ok(signal) = more.await {
            panic!("An owner changed: {signal:?}");
        }

        bus.finish().await;
    });
}

/// A client that owns a name leaves while the bus hands over, as `how` says, and the next instance
/// tells another client that it and its name lost their owner.
async fn client_leaves(how: Leaves) {
    let (bus, address) = start().await;
    let watcher = connect(&address).await;
    let mut changes = listen(&watcher, owner_changes_rule()).await;
    let leaver = connect(&address).await;
    request_name(&leaver, LEAVER).await;
    let owner = leaver.unique_name().unwrap().to_string();

    let mut handover = bus.hand_over().await;
    match how {
        // This ends the connection of the client, whatever copies of its socket the bus holds.
        Leaves::Closes => leaver.clone().close().await.unwrap(),
        Leaves::Missing => handover
            .clients_mut()
            .retain(|client| client.id != id_of(&leaver)),
    }
    let bus = Running::take_over(handover).await;

    expect_gone(&mut changes, &owner, &[LEAVER, &owner]).await;
    // No socket of the client is left open, so it finds that the connection ended.
    within(leaver.closed()).await;

    bus.finish().await;
}

/// How the client of [`client_leaves`] goes.
enum Leaves {
    /// It closes its end of the connection.
    Closes,
    /// The bus hands its socket over to no one.
    Missing,
}

/// Wait until `changes` tell that `owner` lost each of `names`.
async fn expect_gone(changes: &mut MessageStream, owner: &str, names: &[&str]) {
    let mut waiting: HashSet<_> = names.iter().copied().collect();
    while !waiting.is_empty() {
        let signal = next_message(changes, |msg| is_signal(msg, "NameOwnerChanged")).await;
        let (name, old_owner, new_owner): (String, String, String) =
            signal.body().deserialize().unwrap();
        if old_owner == owner && new_owner.is_empty() {
            waiting.remove(name.as_str());
        }
    }
}

/// Wait until the bus of `peers` has something left to write to `receiver`. The socket of
/// `receiver` takes no more then.
///
/// That is so once what is left is the same in two looks, [`STALL_LOOK`] apart.
async fn until_stalled(peers: &Peers, receiver: &Connection) {
    let runtime = SharedRuntime::current().unwrap();
    let name = receiver.unique_name().unwrap();
    let unwritten = || {
        let routing = peers.routing();
        let peer = routing.peer(name.as_str()).unwrap();

        peer.client().connection().unwritten_len()
    };
    within(async {
        let mut before = unwritten();
        loop {
            runtime.sleep(STALL_LOOK).await;
            let now = unwritten();
            if now == before && now > 0 {
                return;
            }
            before = now;
        }
    })
    .await;
}

/// How many bytes the bus that handed `handover` over left to write to `receiver`.
fn unwritten_len(handover: &Handover, receiver: &Connection) -> usize {
    handover
        .clients()
        .iter()
        .find(|client| client.id == id_of(receiver))
        .expect("The receiver wasn't handed over")
        .connection
        .unwritten_len()
}

/// Collect the sequence numbers of the signals that `send_ticks` sends, as they come out of
/// `signals`, and count the ones that came in `received`. There must be no more than [`TICKS`].
async fn receive_ticks(
    mut signals: MessageStream,
    received: Arc<AtomicU32>,
) -> anyhow::Result<Vec<u32>> {
    let runtime = SharedRuntime::current()?;
    let mut ticks = Vec::new();
    while ticks.len() < TICKS as usize {
        ticks.push(next_tick(&mut signals).await?);
        received.store(ticks.len() as u32, Ordering::Relaxed);
    }
    // Nothing comes after the last one.
    if let Ok(tick) = runtime.timeout(QUIET, next_tick(&mut signals)).await {
        bail!("Another tick came after the last one: {}", tick?);
    }

    Ok(ticks)
}

/// The sequence number of the next signal of `send_ticks` that comes out of `signals`.
async fn next_tick(signals: &mut MessageStream) -> anyhow::Result<u32> {
    loop {
        let msg = signals
            .next()
            .await
            .context("The connection of the receiver ended")??;
        if of_interface(&msg) {
            let (tick, _): (u32, String) = msg.body().deserialize()?;

            return Ok(tick);
        }
    }
}

/// Emit the signals numbered `ticks` from `sender`, each with its sequence number and `padding`
/// bytes of filling.
async fn send_ticks(sender: Connection, ticks: Range<u32>, padding: usize) -> zbus::Result<()> {
    let filling = "x".repeat(padding);
    for tick in ticks {
        sender
            .emit_signal(None::<&str>, PATH, INTERFACE, "Tick", &(tick, &filling))
            .await?;
    }

    Ok(())
}

/// How many signals `traffic_in_flight` has the bus pass on.
const TICKS: u32 = 5000;

/// How many signals `slow_receiver_is_handed_over` has the bus pass on, and how big they are: more
/// than a receiver that doesn't take any holds. The receiver takes a few of them, and the next
/// instance passes on a few more after them.
const CHUNKS: u32 = 30;
const CHUNK: usize = 256 * 1024;
const TAKEN: u32 = 3;
const MORE: u32 = 5;

/// Collect what the bus sends in answer to the calls of `calls_to_the_bus_get_their_replies`, as
/// it comes out of `messages`, and count the replies in `replied`.
///
/// It is done once everything that `serials`, the serials of the calls, calls for has come, and
/// nothing more for a while; or when nothing comes for a good while, and something is missing.
async fn collect_answers(
    mut messages: MessageStream,
    serials: HashSet<u32>,
    replied: Arc<AtomicU32>,
) -> anyhow::Result<Answers> {
    let runtime = SharedRuntime::current()?;
    let mut answers = Answers::default();
    loop {
        let wait = if answers.is_complete(&serials) {
            QUIET
        } else {
            SILENCE
        };
        let Ok(next) = runtime.timeout(wait, messages.next()).await else {
            return Ok(answers);
        };
        let msg = next.context("The connection of the caller ended")??;
        answers.add(&msg);
        replied.store(answers.replies.len() as u32, Ordering::Relaxed);
    }
}

/// What the bus sent a client in answer to its calls to request names.
#[derive(Default)]
struct Answers {
    /// The serials of the calls that the replies are to.
    replies: Vec<u32>,
    /// The names that the `NameAcquired` signals are of.
    acquired: Vec<String>,
    /// The names that the `NameOwnerChanged` signals are of.
    changed: Vec<String>,
}

impl Answers {
    /// Note `msg`, if it is one of the answers.
    fn add(&mut self, msg: &Message) {
        if msg.message_type() == message::Type::MethodReturn {
            let serial = msg.header().reply_serial();
            self.replies.extend(serial.map(NonZeroU32::get));
        } else if is_signal(msg, "NameAcquired") {
            let name: String = msg.body().deserialize().unwrap();
            if name.starts_with(NAMES) {
                self.acquired.push(name);
            }
        } else if is_signal(msg, "NameOwnerChanged") {
            let (name, ..): (String, String, String) = msg.body().deserialize().unwrap();
            if name.starts_with(NAMES) {
                self.changed.push(name);
            }
        }
    }

    /// Whether there are the replies to the calls with `serials`, and the signals of as many names.
    fn is_complete(&self, serials: &HashSet<u32>) -> bool {
        let replies = self
            .replies
            .iter()
            .filter(|serial| serials.contains(serial))
            .count();

        replies >= serials.len()
            && self.acquired.len() >= serials.len()
            && self.changed.len() >= serials.len()
    }
}

/// Send `calls` to the bus from `conn`, one after the other, without waiting for any reply.
async fn send_all(conn: Connection, calls: Vec<Message>) -> zbus::Result<()> {
    for call in &calls {
        conn.send(call).await?;
    }

    Ok(())
}

/// The call to the bus to give the caller the `i`th of the names of the test.
fn request_name_call(i: u32) -> Message {
    call_bus("RequestName", &(name_of(i), 0_u32)).unwrap()
}

/// The `i`th of the names that `calls_to_the_bus_get_their_replies` asks for.
fn name_of(i: u32) -> String {
    format!("{NAMES}{i}")
}

/// Check that `got` and `expected` hold the same, each once, whatever the order.
fn assert_each_once<T>(what: &str, mut got: Vec<T>, mut expected: Vec<T>)
where
    T: Ord,
{
    got.sort();
    expected.sort();
    assert!(
        got == expected,
        "{what}: {} came, and {} were due, each once",
        got.len(),
        expected.len()
    );
}

/// How many names `calls_to_the_bus_get_their_replies` asks for, and the start of each.
const CALLS: u32 = 500;
const NAMES: &str = "org.zbus.Handover.Name";

/// A client that connects to the bus and is in the middle of a message from then on.
struct StuckClient {
    stream: UnixStream,
    /// The rest of the message.
    rest: Vec<u8>,
}

impl StuckClient {
    /// Connect to the bus at `path`, authenticate and say hello. Then start a second message, a
    /// call to the bus, and leave it at that: all but its last byte.
    fn connect(path: &Path) -> io::Result<Self> {
        let mut stream = authenticate(path, false)?;

        let hello = call_bus("Hello", &()).unwrap();
        let unfinished = call_bus("GetId", &()).unwrap();
        let unfinished = unfinished.data().bytes();
        let (start, rest) = unfinished.split_at(unfinished.len() - 1);
        // The bus reads what is in its socket as far as its buffer goes, so it has the start of the
        // second message along with the first if they go in one write.
        stream.write_all(&[hello.data().bytes(), start].concat())?;
        // The reply tells that the bus has read what was written, and that it waits for the rest of
        // the second message.
        reply(&mut stream)?;

        Ok(Self {
            stream,
            rest: rest.to_vec(),
        })
    }

    /// Send the rest of the message, and wait for the reply to it.
    fn finish(mut self) -> io::Result<()> {
        self.stream.write_all(&self.rest)?;

        reply(&mut self.stream)
    }
}

/// A client that sends a file descriptor ahead of the message that it is for.
struct FdClient(UnixStream);

impl FdClient {
    /// Connect to the bus at `path`, authenticate, agreeing to pass file descriptors, and say
    /// hello, with `fd` along with the call, ahead of the message that it is for. Then wait for
    /// the reply, which tells that the bus read both the call and `fd`.
    fn connect(path: &Path, fd: impl AsFd) -> io::Result<Self> {
        let mut stream = authenticate(path, true)?;
        let hello = call_bus("Hello", &()).unwrap();
        send_with_fd(&stream, hello.data().bytes(), fd.as_fd())?;
        reply(&mut stream)?;

        Ok(Self(stream))
    }

    /// Send `destination` the signal that the file descriptor that the client sent ahead is for.
    fn send_for_fd(&mut self, destination: &str) -> io::Result<()> {
        // The signal is built with a file descriptor, the socket of the client, which its header
        // counts, but goes without it, so that the one sent ahead goes with it.
        let signal = Message::signal(PATH, INTERFACE, "Fd")
            .destination(destination)
            .build(&Fd::from(&self.0))
            .unwrap();

        self.0.write_all(signal.data().bytes())
    }
}

/// Send `bytes` over `stream` in one write, with `fd`.
fn send_with_fd(stream: &UnixStream, bytes: &[u8], fd: BorrowedFd<'_>) -> io::Result<()> {
    let socket = zocket::Socket::new(stream);
    let sent = socket.send(&zocket::Message::new(bytes).with_fds(&[fd]))?;
    // A stream that nothing was written to yet takes a short message whole.
    assert_eq!(sent, bytes.len());

    Ok(())
}

/// A client that is in the middle of its handshake, until it ends it.
struct LateClient(UnixStream);

impl LateClient {
    /// Connect to the bus at `path` and authenticate, but leave the handshake at that.
    fn connect(path: &Path) -> io::Result<Self> {
        start_handshake(path).map(Self)
    }

    /// End the handshake, and say hello in the same write. Then wait for the reply.
    fn finish(mut self) -> io::Result<()> {
        let hello = call_bus("Hello", &()).unwrap();
        self.0
            .write_all(&[b"BEGIN\r\n", hello.data().bytes()].concat())?;

        reply(&mut self.0)
    }
}

/// A client that sends the messages it has in one write, to have the bus read them in one go.
struct BatchClient(UnixStream);

impl BatchClient {
    /// Connect to the bus at `path`, authenticate and say hello, and wait for the reply.
    fn connect(path: &Path) -> io::Result<Self> {
        let mut stream = authenticate(path, false)?;
        stream.write_all(call_bus("Hello", &()).unwrap().data().bytes())?;
        reply(&mut stream)?;

        Ok(Self(stream))
    }

    /// Send `msgs` in one write.
    fn send(&mut self, msgs: &[Message]) -> io::Result<()> {
        let bytes: Vec<u8> = msgs
            .iter()
            .flat_map(|msg| msg.data().bytes().to_vec())
            .collect();

        self.0.write_all(&bytes)
    }
}

/// Connect to the bus at `path` and authenticate, with a read timeout of [`WAIT`], agreeing to pass
/// file descriptors if `fds`. The stream is ready for the first message, which has to be `Hello`.
fn authenticate(path: &Path, fds: bool) -> io::Result<UnixStream> {
    let mut stream = start_handshake(path)?;
    if fds {
        stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        let line = read_line(&mut stream)?;
        if line != "AGREE_UNIX_FD" {
            return Err(io::Error::other(format!("Unexpected `{line}`")));
        }
    }
    stream.write_all(b"BEGIN\r\n")?;

    Ok(stream)
}

/// Connect to the bus at `path` and authenticate, with a read timeout of [`WAIT`]. The handshake
/// goes on from there.
fn start_handshake(path: &Path) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(WAIT))?;
    // The user ID goes as the hex of its decimal digits.
    let uid: String = busd::process::getuid()
        .to_string()
        .bytes()
        .map(|digit| format!("{digit:02x}"))
        .collect();
    stream.write_all(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes())?;
    let line = read_line(&mut stream)?;
    if !line.starts_with("OK ") {
        return Err(io::Error::other(format!("Unexpected `{line}`")));
    }

    Ok(stream)
}

/// Wait for the reply to the call that `stream` made last, skipping the signals before it.
fn reply(stream: &mut UnixStream) -> io::Result<()> {
    loop {
        // The fixed part of a message tells how long the rest is: the length of the body, and of
        // the header fields, which the body follows from the next multiple of 8. They are in the
        // byte order of the message, which its first byte tells: that of its sender.
        let mut fixed = [0; 16];
        stream.read_exact(&mut fixed)?;
        let from_bytes: fn([u8; 4]) -> u32 = match fixed[0] {
            b'l' => u32::from_le_bytes,
            b'B' => u32::from_be_bytes,
            order => return Err(io::Error::other(format!("Unknown byte order `{order}`"))),
        };
        let word = |at: usize| from_bytes(fixed[at..at + 4].try_into().unwrap());
        let (body, fields) = (word(4) as usize, word(12) as usize);
        stream.read_exact(&mut vec![0; fields.next_multiple_of(8) + body])?;
        match fixed[1] {
            // A method return.
            2 => return Ok(()),
            // An error.
            3 => return Err(io::Error::other("The bus replied with an error")),
            _ => (),
        }
    }
}

/// A line that the bus sends over `stream` as it authenticates a client, without its ending.
fn read_line(stream: &mut UnixStream) -> io::Result<String> {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    line.truncate(line.len() - 2);

    String::from_utf8(line).map_err(io::Error::other)
}

/// Have `conn` ask the bus for the signals that match `rule`, and return the messages that `conn`
/// gets from then on.
///
/// The stream is of all the messages of the connection, rather than just those that match `rule`,
/// so that it also shows signals that the bus should not have sent.
async fn listen(conn: &Connection, rule: MatchRule<'_>) -> MessageStream {
    let messages = MessageStream::from(conn);
    DBusProxy::new(conn)
        .await
        .unwrap()
        .add_match_rule(rule)
        .await
        .unwrap();

    messages
}

/// The rule for the signals of the tests that are named `member`.
fn signal_rule(member: &str) -> MatchRule<'_> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface(INTERFACE)
        .member(member)
        .build()
        .unwrap()
}

/// The rule for the signals of the bus that tell that a name changed its owner.
fn owner_changes_rule() -> MatchRule<'static> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender(BUS_NAME)
        .interface(BUS_NAME)
        .member("NameOwnerChanged")
        .build()
        .unwrap()
}

/// Emit the signal `member` of the tests from `conn`, to whoever asked for it.
async fn emit(conn: &Connection, member: &str) {
    conn.emit_signal(None::<&str>, PATH, INTERFACE, member, &())
        .await
        .unwrap();
}

/// Have `conn` own the well-known `name`.
async fn request_name(conn: &Connection, name: &str) {
    DBusProxy::new(conn)
        .await
        .unwrap()
        .request_name(name.try_into().unwrap(), RequestNameFlags::empty())
        .await
        .unwrap();
}

/// Check that the bus answers `conn`.
async fn get_id(conn: &Connection) {
    DBusProxy::new(conn).await.unwrap().get_id().await.unwrap();
}

/// Check that the bus tells, through `dbus`, the credentials of the client of `name` that its
/// socket reports.
///
/// They are the credentials of the test's process, which connects every client of the tests. They
/// include the process's groups, and a file descriptor of the process where the kernel has one to
/// give.
async fn check_credentials(dbus: &DBusProxy<'_>, name: BusName<'_>) {
    let credentials = dbus.get_connection_credentials(name).await.unwrap();
    assert_eq!(credentials.unix_user_id(), Some(busd::process::geteuid()));
    assert_eq!(credentials.process_id(), Some(std::process::id()));
    let mut groups = groups();
    groups.push(busd::process::getegid());
    groups.sort_unstable();
    groups.dedup();
    assert_eq!(credentials.unix_group_ids(), Some(&groups));
    // From Linux 6.5 on, the kernel gives an FD of the process at the other end of a socket, as it
    // does for the test's own socket pair.
    let (socket, _peer) = UnixStream::pair().unwrap();
    let own = fdo::ConnectionCredentials::from_socket(&socket).unwrap();
    assert_eq!(
        credentials.process_fd().is_some(),
        own.process_fd().is_some()
    );
    if let Some(fd) = credentials.process_fd() {
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).unwrap();
        let pid = format!("Pid:\t{}", std::process::id());
        assert!(info.lines().any(|line| line == pid), "{info}");
    }
}

/// The supplementary groups of the process.
fn groups() -> Vec<u32> {
    // SAFETY: With a size of 0, the call only counts the groups, and writes none.
    let count = unsafe { libc::getgroups(0, ptr::null_mut()) };
    let mut groups = vec![0; usize::try_from(count).unwrap()];
    // SAFETY: `groups` has room for `count` groups, as many as the call writes at most.
    let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(count).unwrap());

    groups
}

/// The number of the client `conn`, which its unique name carries.
fn id_of(conn: &Connection) -> usize {
    let name = conn.unique_name().unwrap();

    name.as_str()
        .strip_prefix(":busd.")
        .unwrap()
        .parse()
        .unwrap()
}

/// The next message of `stream` that `wanted` picks. The others are skipped: the bus sends clients
/// messages of its own too, such as `NameAcquired`.
async fn next_message<P>(stream: &mut MessageStream, wanted: P) -> Message
where
    P: Fn(&Message) -> bool,
{
    within(async {
        loop {
            let msg = stream
                .next()
                .await
                .expect("The stream ended")
                .expect("The connection failed");
            if wanted(&msg) {
                return msg;
            }
        }
    })
    .await
}

/// Whether `msg` is a call to `member`.
fn is_call(msg: &Message, member: &str) -> bool {
    msg.message_type() == message::Type::MethodCall && has_member(msg, member)
}

/// Whether `msg` is the signal `member`.
fn is_signal(msg: &Message, member: &str) -> bool {
    msg.message_type() == message::Type::Signal && has_member(msg, member)
}

/// Whether the header of `msg` names `member`.
fn has_member(msg: &Message, member: &str) -> bool {
    msg.header()
        .member()
        .is_some_and(|name| name.as_str() == member)
}

/// Whether `msg` is of the interface of the tests.
fn of_interface(msg: &Message) -> bool {
    msg.header()
        .interface()
        .is_some_and(|interface| interface.as_str() == INTERFACE)
}

/// Wait until `ready` holds.
async fn wait_until<P>(ready: P)
where
    P: Fn() -> bool,
{
    let runtime = SharedRuntime::current().unwrap();
    within(async {
        while !ready() {
            runtime.sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Connect to the bus at `address`.
async fn connect(address: &str) -> Connection {
    connection::Builder::address(address).build().await.unwrap()
}

/// A policy that lets everyone send and receive everything, and own no name.
fn owns_no_name() -> Policy {
    let config = Config::parse(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
        "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig>
            <policy context="default">
                <allow send_destination="*"/>
                <allow eavesdrop="true"/>
                <deny own="*"/>
            </policy>
        </busconfig>"#,
    )
    .unwrap();

    Policy::new(&config, &Ids::default(), busd::process::getuid())
}

/// Run a bus on a UNIX socket of a random name, and return the address that its clients connect
/// to.
async fn start() -> (Running, String) {
    serve(Bus::for_address(Some(&unix_address())).await.unwrap())
}

/// Run `bus`, and return the address that its clients connect to.
fn serve(bus: Bus) -> (Running, String) {
    let address = bus.address().to_string();

    (Running::new(bus), address)
}

/// A bus that runs until it is stopped, and that can hand over to its next instance.
struct Running(testing::Running);

impl Running {
    /// Run `bus`.
    fn new(bus: Bus) -> Self {
        Self(testing::Running::new(bus))
    }

    /// Hand the bus over to its next instance, and run that.
    async fn restart(self) -> Self {
        Self::take_over(self.hand_over().await).await
    }

    /// Stop the bus and hand it over.
    async fn hand_over(self) -> Handover {
        self.stop().await.hand_over().await.unwrap()
    }

    /// Run the instance of the bus that takes over from the one that handed `handover` over.
    async fn take_over(handover: Handover) -> Self {
        let bus = Bus::take_over(handover, None, Rc::default(), Resources::MAX_PER_USER);

        Self::new(bus.await.unwrap())
    }

    /// Stop the bus and clean up after it.
    async fn finish(self) {
        self.0.finish().await;
        let _ = SharedRuntime::current()
            .unwrap()
            .sleep(Duration::ZERO)
            .await;
    }

    /// Stop the bus, and take it back.
    async fn stop(self) -> Bus {
        self.0.stop().await
    }
}

/// The name that the service of the tests owns, and the path and the interface that it serves.
const SERVICE: &str = "org.zbus.Handover";
const PATH: &str = "/org/zbus/Handover";
const INTERFACE: &str = "org.zbus.Handover";

/// The name that the client of `client_leaves` owns.
const LEAVER: &str = "org.zbus.Handover.Leaver";

/// The name, interface and path of the bus.
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

/// How long a test waits to see that nothing more comes.
const QUIET: Duration = Duration::from_millis(200);

/// How long the tests give a bus that waits for a handshake as it hands over to be done, at least.
const PAUSE: Duration = Duration::from_millis(400);

/// How long apart [`until_stalled`] looks at what the bus has left to write to the receiver.
const STALL_LOOK: Duration = Duration::from_millis(10);

/// How long a test waits for what it still lacks to come, when it has had nothing for a while.
const SILENCE: Duration = Duration::from_secs(3);
