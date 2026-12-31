//! The limits on what the bus keeps for each user.
#![cfg(feature = "testing")]

use std::{collections::HashSet, fs::File, num::NonZeroUsize, os::fd::AsFd, pin::pin, slice};

use anyhow::{ensure, Context};
use busd::{
    connection,
    peers::MAX_BATCH,
    testing::{
        call_bus, check_served, init_tracing, path_of, with_max_per_user, RawClient, TestBus,
    },
    user::Resources,
};
use futures_util::{
    future::{select, Either},
    StreamExt,
};
use ntest::timeout;
use tracing::instrument;
use zbus::{
    fdo::{self, DBusProxy, MonitoringProxy, RequestNameFlags, RequestNameReply},
    message,
    names::OwnedWellKnownName,
    wire::Fd,
    Connection, MatchRule, Message, MessageStream,
};
use zruntime::unblock;

/// The bus refuses a connection beyond the file descriptors that it may keep for the user of the
/// client. It takes another one once a connection of that user goes.
#[test]
#[instrument]
#[timeout(30000)]
fn connections() {
    init_tracing();

    let max = fds(2 * connection::Connection::RESOURCES.num_fds);
    busd::testing::block_on(with_max_per_user(max, connections_));
}

/// The bus disconnects a client that sends more file descriptors ahead of the rest of a message
/// than the bus may keep for the user of the client. It serves the other clients of that user on.
#[test]
#[instrument]
#[timeout(30000)]
fn fds_of_an_unfinished_message() {
    init_tracing();

    // The bus may keep one more than those of the two connections.
    let max = fds(2 * connection::Connection::RESOURCES.num_fds + 1);
    busd::testing::block_on(with_max_per_user(max, fds_of_an_unfinished_message_));
}

/// The bus refuses calls to a client that doesn't read, once the user of the caller has its share
/// of what the bus may keep for the user of the callee. The caller gets an error for each of them.
///
/// The callee stays, and gets the other calls once it reads. The calls of other users still go to
/// it.
#[test]
#[instrument]
#[timeout(30000)]
fn calls_to_a_client_that_does_not_read() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(
        FEW_BYTES,
        calls_to_a_client_that_does_not_read_,
    ));
}

/// The bus drops signals to a client that doesn't read, once the user of the sender has its share
/// of what the bus may keep for the user of the client. The client stays, and gets the others, in
/// order, once it reads.
#[test]
#[instrument]
#[timeout(30000)]
fn signals_to_a_client_that_does_not_read() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(
        FEW_BYTES,
        signals_to_a_client_that_does_not_read_,
    ));
}

/// The bus disconnects a client that makes calls, and doesn't read the replies, once it keeps as
/// much for the user of the client as it may.
#[test]
#[instrument]
#[timeout(30000)]
fn replies_to_a_client_that_does_not_read() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(
        FEW_BYTES,
        replies_to_a_client_that_does_not_read_,
    ));
}

/// A client gets all the messages of a batch, though the bus may only keep some of them at a time
/// for the user of the client.
#[test]
#[instrument]
#[timeout(30000)]
fn batch_beyond_the_maximum() {
    init_tracing();

    // Half of it is for the connection. The bus needs more than the other half for a whole batch.
    let max = Resources {
        num_bytes: 2 * connection::Connection::RESOURCES.num_bytes,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, batch_beyond_the_maximum_));
}

/// A client gets a small message and then a large one in the same batch, though the bus may not
/// keep both of them at a time for the user of the client.
#[test]
#[instrument]
#[timeout(30000)]
fn large_message_after_a_small_one() {
    init_tracing();

    // The large message fits in what the connection leaves, but only without the small one.
    let max = Resources {
        num_bytes: connection::Connection::RESOURCES.num_bytes + 10 * 1024,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, large_message_after_a_small_one_));
}

/// The bus refuses match rules beyond those that it may keep for the user of the client, whether
/// the client adds them or becomes a monitor with them. The client stays as it was. The bus takes
/// another rule once a client of that user removes one.
#[test]
#[instrument]
#[timeout(30000)]
fn match_rules() {
    init_tracing();

    let max = Resources {
        num_match_rules: 2,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, match_rules_));
}

/// A monitor that asks for no match rule has as many as one that asks for the empty rule: one.
#[test]
#[instrument]
#[timeout(30000)]
fn monitor_of_every_message() {
    init_tracing();

    let max = Resources {
        num_match_rules: 1,
        ..Resources::MAX_PER_USER
    };
    let empty = MatchRule::try_from("").unwrap();
    for rules in [&[], slice::from_ref(&empty)] {
        busd::testing::block_on(with_max_per_user(max, |bus| {
            monitor_of_every_message_(bus, rules)
        }));
    }
}

/// The bus refuses names beyond the objects that it may keep for the user of the client, whether
/// the client would own them or queue for them. It takes another one once a client of that user
/// releases one.
#[test]
#[instrument]
#[timeout(30000)]
fn names() {
    init_tracing();

    // Two are the clients, so the bus may keep two names.
    let max = Resources {
        num_objects: 4,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, names_));
}

/// The bus refuses calls once those that wait for replies take as much memory as it may keep for
/// the user of the callee, even if the callee reads all of them.
#[test]
#[instrument]
#[timeout(30000)]
fn waiting_calls() {
    init_tracing();

    let max = Resources {
        num_bytes: 64 * 1024,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, waiting_calls_));
}

async fn connections_(bus: TestBus) -> anyhow::Result<()> {
    let first = bus.connect().await?;
    let second = bus.connect().await?;
    ensure!(bus.connect().await.is_err(), "the bus took a third client");
    check_served(&first).await?;

    second.close().await?;
    // The bus may take a moment to see that the client went.
    while bus.connect().await.is_err() {}

    Ok(())
}

async fn fds_of_an_unfinished_message_(bus: TestBus) -> anyhow::Result<()> {
    let other = bus.connect().await?;
    let path = path_of(bus.address());
    unblock(move || {
        let (client, _) = RawClient::connect(&path)?;
        let null = File::open("/dev/null")?;
        let msg =
            Message::signal(PATH, INTERFACE, "Fds").build(&[Fd::from(&null), Fd::from(&null)])?;
        client.send_with_fds(&msg.data()[..20], &[null.as_fd(); 2])?;

        client.disconnected().map_err(anyhow::Error::from)
    })
    .await?;
    check_served(&other).await?;
    // The bus no longer keeps anything of the client that it disconnected.
    let _ = bus.connect().await?;

    Ok(())
}

async fn calls_to_a_client_that_does_not_read_(bus: TestBus) -> anyhow::Result<()> {
    let (callee, mut calls) = client_that_does_not_read(&bus).await?;
    let callee_name = callee.unique_name().unwrap();
    let mut caller = bus.connect().await?;
    caller.set_max_queued(NonZeroUsize::new(4 * NUM_MESSAGES as usize).unwrap());
    let mut answers = MessageStream::from(&caller);

    let mut unanswered = HashSet::new();
    let payload = "x".repeat(PAYLOAD);
    for _ in 0..NUM_MESSAGES {
        let call = Message::method_call(PATH, "Call")
            .destination(callee_name)
            .interface(INTERFACE)
            .build(&payload)?;
        caller.send(&call).await?;
        unanswered.insert(call.primary_header().serial_num());
    }
    // The bus answers this once it took all of the calls.
    check_served(&caller).await?;
    let other = bus.connect_as(1_000_002, uid(2)).await?;
    let last = zruntime::spawn({
        let callee_name = callee_name.clone();
        async move {
            other
                .call_method(Some(&callee_name), PATH, Some(INTERFACE), "Last", &())
                .await
        }
    });

    // The callee answers the calls that it gets.
    let mut num_kept = 0;
    loop {
        let call = calls.next().await.context("the stream ended")??;
        if call.message_type() != message::Type::MethodCall {
            continue;
        }
        let header = call.header();
        callee.reply(&header, &()).await?;
        if header.member().unwrap() == "Last" {
            break;
        }
        num_kept += 1;
    }
    last.await??;

    // Each call of the first caller got one answer, of the callee or of the bus.
    let mut num_replies = 0;
    let mut num_errors = 0;
    while !unanswered.is_empty() {
        let answer = answers.next().await.context("the stream ended")??;
        let header = answer.header();
        if !header
            .reply_serial()
            .is_some_and(|serial| unanswered.remove(&serial))
        {
            continue;
        }
        match header.error_name() {
            None => num_replies += 1,
            Some(error) => {
                ensure!(
                    error == "org.freedesktop.DBus.Error.LimitsExceeded",
                    "the caller got `{error}`"
                );
                num_errors += 1;
            }
        }
    }
    ensure!(
        num_replies == num_kept,
        "{num_replies} replies to {num_kept} calls"
    );
    ensure!(num_errors > 0, "the bus kept all of the calls");

    Ok(())
}

async fn signals_to_a_client_that_does_not_read_(bus: TestBus) -> anyhow::Result<()> {
    let (client, mut messages) = client_that_does_not_read(&bus).await?;
    let client_name = client.unique_name().unwrap();
    let sender = bus.connect().await?;
    let payload = "x".repeat(PAYLOAD);
    for i in 0..NUM_MESSAGES {
        sender
            .emit_signal(Some(client_name), PATH, INTERFACE, "Signal", &(i, &payload))
            .await?;
    }
    // The bus answers this once it took all of the signals.
    check_served(&sender).await?;

    // The reply to a call of the client comes after the signals that the bus kept.
    let call = call_bus("GetId", &())?;
    client.send(&call).await?;
    let mut signals = vec![];
    loop {
        let msg = messages.next().await.context("the stream ended")??;
        let header = msg.header();
        if header.reply_serial() == Some(call.primary_header().serial_num()) {
            break;
        }
        if header.interface().is_some_and(|name| name == INTERFACE) {
            let (i, _): (u32, &str) = msg.body().deserialize()?;
            signals.push(i);
        }
    }
    ensure!(!signals.is_empty(), "the bus kept none of the signals");
    ensure!(
        signals.len() < NUM_MESSAGES as usize,
        "the bus kept all of the signals"
    );
    ensure!(signals.is_sorted(), "the client got {signals:?}");

    Ok(())
}

async fn replies_to_a_client_that_does_not_read_(bus: TestBus) -> anyhow::Result<()> {
    let other = bus.connect_as(1_000_001, uid(1)).await?;
    let path = path_of(bus.address());
    unblock(move || {
        let (client, _) = RawClient::connect(&path)?;
        let calls = call_bus("GetId", &())?.data().repeat(100);
        // The writes fail once the bus disconnects the client.
        while client.send_with_fds(&calls, &[]).is_ok() {}

        anyhow::Ok(())
    })
    .await?;
    check_served(&other).await?;
    // The bus no longer keeps anything of the client that it disconnected.
    let _ = bus.connect().await?;

    Ok(())
}

async fn batch_beyond_the_maximum_(bus: TestBus) -> anyhow::Result<()> {
    let path = path_of(bus.address());
    unblock(move || {
        let (client, _) = RawClient::connect(&path)?;
        client.send(&call_bus("AddMatch", &format!("interface='{INTERFACE}'"))?)?;
        // The reply comes after the signal that tells the client its unique name.
        for _ in 0..2 {
            client.read_message()?;
        }

        let signal = Message::signal(PATH, INTERFACE, "Signal").build(&())?;
        // The client gets a message for each of these: the signal, or the reply to the call.
        for msg in [signal, call_bus("GetId", &())?] {
            // The bus reads all of the signals in one batch. A call is the last of its batch.
            client.send_with_fds(&msg.data().repeat(MAX_BATCH), &[])?;
            for i in 0..MAX_BATCH {
                client
                    .read_message()
                    .with_context(|| format!("the client only got {i} messages for {msg:?}"))?;
            }
        }

        anyhow::Ok(())
    })
    .await
}

async fn large_message_after_a_small_one_(bus: TestBus) -> anyhow::Result<()> {
    let path = path_of(bus.address());
    unblock(move || {
        let (client, name) = RawClient::connect(&path)?;
        // The signal that tells the client its unique name.
        client.read_message()?;

        let mut batch = Vec::new();
        for len in [0, 9400] {
            let signal = Message::signal(PATH, INTERFACE, "Signal")
                .destination(&name)
                .build(&vec![0u8; len])?;
            batch.extend_from_slice(signal.data());
        }
        // The bus reads both of them in one batch.
        client.send_with_fds(&batch, &[])?;
        for which in ["small", "large"] {
            client
                .read_message()
                .with_context(|| format!("the client didn't get the {which} message"))?;
        }

        anyhow::Ok(())
    })
    .await
}

async fn match_rules_(bus: TestBus) -> anyhow::Result<()> {
    let first = DBusProxy::new(&bus.connect().await?).await?;
    let client = bus.connect().await?;
    let second = DBusProxy::new(&client).await?;
    let [a, b] = ["member='A'", "member='B'"].map(|rule| MatchRule::try_from(rule).unwrap());
    first.add_match_rule(a.clone()).await?;
    second.add_match_rule(a.clone()).await?;

    let added = second.add_match_rule(b.clone()).await;
    ensure!(
        matches!(added, Err(fdo::Error::LimitsExceeded(_))),
        "the client that adds a rule got {added:?}"
    );
    let monitoring = MonitoringProxy::new(&client).await?;
    let monitored = monitoring.become_monitor(slice::from_ref(&b), 0).await;
    ensure!(
        matches!(monitored, Err(fdo::Error::LimitsExceeded(_))),
        "the client that becomes a monitor got {monitored:?}"
    );
    // The bus would disconnect a monitor that calls it.
    check_served(&client).await?;
    let other = bus.connect_as(1_000_001, uid(1)).await?;
    DBusProxy::new(&other)
        .await?
        .add_match_rule(b.clone())
        .await?;

    first.remove_match_rule(a).await?;
    second.add_match_rule(b).await?;

    Ok(())
}

async fn monitor_of_every_message_(bus: TestBus, rules: &[MatchRule<'_>]) -> anyhow::Result<()> {
    let monitor = bus.connect().await?;
    MonitoringProxy::new(&monitor)
        .await?
        .become_monitor(rules, 0)
        .await?;

    let client = DBusProxy::new(&bus.connect().await?).await?;
    let added = client.add_match_rule("member='A'".try_into()?).await;
    ensure!(
        matches!(added, Err(fdo::Error::LimitsExceeded(_))),
        "with a monitor of {rules:?}, another client got {added:?}"
    );

    Ok(())
}

async fn names_(bus: TestBus) -> anyhow::Result<()> {
    let first = DBusProxy::new(&bus.connect().await?).await?;
    let second = DBusProxy::new(&bus.connect().await?).await?;
    let [a, b] = ["A", "B"].map(|name| {
        let name = format!("{INTERFACE}.{name}");

        OwnedWellKnownName::try_from(name).unwrap().into_inner()
    });
    let flags = RequestNameFlags::empty();
    let reply = first.request_name(a.clone(), flags).await?;
    ensure!(
        reply == RequestNameReply::PrimaryOwner,
        "the first client got {reply:?}"
    );
    let reply = second.request_name(a.clone(), flags).await?;
    ensure!(
        reply == RequestNameReply::InQueue,
        "the second client got {reply:?}"
    );

    let refused = second.request_name(b.clone(), flags).await;
    ensure!(
        matches!(refused, Err(fdo::Error::LimitsExceeded(_))),
        "the second client got {refused:?}"
    );
    let other = bus.connect_as(1_000_001, uid(1)).await?;
    DBusProxy::new(&other)
        .await?
        .request_name(a.clone(), flags)
        .await?;

    first.release_name(a).await?;
    first.request_name(b, flags).await?;

    Ok(())
}

async fn waiting_calls_(bus: TestBus) -> anyhow::Result<()> {
    let caller = bus.connect().await?;
    let mut answers = MessageStream::from(&caller);
    let callee = bus.connect().await?;
    let mut calls = MessageStream::from(&callee);

    let mut num_waiting = 0;
    let refused = loop {
        let call = Message::method_call(PATH, "Call")
            .destination(callee.unique_name().unwrap())
            .interface(INTERFACE)
            .build(&())?;
        caller.send(&call).await?;
        // The callee gets the call, and never answers it, or the caller gets an error.
        let taken = pin!(next_of_type(&mut calls, message::Type::MethodCall));
        let refused = pin!(next_of_type(&mut answers, message::Type::Error));
        match select(taken, refused).await {
            Either::Left((call, _)) => call?,
            Either::Right((error, _)) => break error?,
        };
        num_waiting += 1;
        ensure!(num_waiting < 1024, "the bus kept all of the calls");
    };
    ensure!(num_waiting > 0, "the bus kept none of the calls");
    let header = refused.header();
    let error = header.error_name();
    ensure!(
        error.is_some_and(|error| error == "org.freedesktop.DBus.Error.LimitsExceeded"),
        "the caller got {error:?}"
    );

    Ok(())
}

/// The next message of type `ty` in `messages`.
async fn next_of_type(messages: &mut MessageStream, ty: message::Type) -> anyhow::Result<Message> {
    loop {
        let msg = messages.next().await.context("the stream ended")??;
        if msg.message_type() == ty {
            return Ok(msg);
        }
    }
}

/// A client of the user `uid(1)`, and the stream of the messages that it gets. The client reads
/// nothing more from its socket once a message is in the stream, until that is taken out.
async fn client_that_does_not_read(bus: &TestBus) -> anyhow::Result<(Connection, MessageStream)> {
    let mut client = bus.connect_as(1_000_001, uid(1)).await?;
    let messages = MessageStream::from(&client);
    client.set_max_queued(NonZeroUsize::MIN);

    Ok((client, messages))
}

/// How much the bus keeps for each user in the tests of clients that don't read. That is less than
/// the [`NUM_MESSAGES`] messages of [`PAYLOAD`] bytes each that the tests send them.
const FEW_BYTES: Resources = Resources {
    num_bytes: 1024 * 1024,
    ..Resources::MAX_PER_USER
};
const NUM_MESSAGES: u32 = 512;
const PAYLOAD: usize = 4096;

/// The path and the interface of the messages of the tests.
const PATH: &str = "/org/zbus/Limits";
const INTERFACE: &str = "org.zbus.Limits";

/// The uid of the `n`th user other than the one that runs the test and the bus.
fn uid(n: u32) -> u32 {
    busd::process::getuid() + n
}

/// The maximum of a user that the bus keeps `num_fds` file descriptors for.
fn fds(num_fds: usize) -> Resources {
    Resources {
        num_fds,
        ..Resources::MAX_PER_USER
    }
}
