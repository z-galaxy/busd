#![cfg(feature = "testing")]

use std::{
    fs::File,
    io::{self, Read, Write},
    net::Shutdown,
    num::NonZeroUsize,
    ops::Range,
    os::{
        fd::{BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context};
use busd::{
    testing::{
        check_served, connect, init_tracing, path_of, read_line, with_bus, with_max_per_user,
        TestBus, WAIT,
    },
    user::Resources,
};
use futures_util::stream::StreamExt;
use ntest::timeout;
use tracing::instrument;
use zbus::{
    connection::{
        self,
        socket::{ReadHalf, Socket, Split, WriteHalf},
    },
    export::async_trait::async_trait,
    fdo::{self, DBusProxy, MonitoringProxy, RequestNameFlags, RequestNameReply, StatsProxy},
    message,
    names::{BusName, UniqueName, WellKnownName},
    proxy::CacheProperties,
    wire::Fd,
    Connection, MatchRule, Message, MessageStream,
};
use zruntime::{AsyncIo, Shared, SharedRuntime};
#[cfg(target_os = "linux")]
use {
    busd::{
        peer::MAX_MESSAGE_FDS,
        testing::{body_start, message_len, RawClient},
    },
    std::os::fd::AsFd,
};

/// A client that stops reading for a while holds up no one, and gets every message, in order, once
/// it reads again.
#[test]
#[instrument]
#[timeout(30000)]
fn slow_client() {
    init_tracing();

    busd::testing::block_on(with_bus(slow_client_));
}

/// The bus disconnects a client that stops reading, once it keeps as much for the client's user as
/// it may. The senders stay, the clients that read get every signal, in order, and the bus goes on
/// answering everyone else.
#[test]
#[instrument]
#[timeout(30000)]
fn stalled_client() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(FEW_BYTES, stalled_client_));
}

/// If a client that stops reading uses up what the bus may keep for its user, the bus disconnects
/// that client, and not another one of the same user. That goes for a monitor that stops reading,
/// too, and for a client that shuts its writes down, so that the bus takes it for gone. A client of
/// another user stays, even if it has more to read.
#[test]
#[instrument]
#[timeout(30000)]
fn stalled_client_of_the_same_user() {
    init_tracing();

    for (is_monitor, is_gone) in [(false, false), (true, false), (false, true), (true, true)] {
        busd::testing::block_on(with_max_per_user(FEW_BYTES, |bus| {
            stalled_client_of_the_same_user_(bus, is_monitor, is_gone)
        }));
    }
}

/// The bus disconnects the recipient of a message that it can't keep, if the message takes more
/// than what the bus keeps for each of the other clients of the same user. Those stay.
#[test]
#[instrument]
#[timeout(30000)]
fn big_signal() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(FEW_BYTES, big_signal_));
}

/// The bus removes a client that it disconnects, as it does any client that goes: it releases
/// the names that the client owns, takes it out of the queues for others, and says so, once.
#[test]
#[instrument]
#[timeout(30000)]
fn stalled_owner() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(FEW_BYTES, stalled_owner_));
}

/// The bus disconnects a monitor that stops reading, as it does a peer.
#[test]
#[instrument]
#[timeout(30000)]
fn stalled_monitor() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(FEW_BYTES, stalled_monitor_));
}

/// A client that goes while the bus keeps messages for it is removed once, and the bus carries on.
#[test]
#[instrument]
#[timeout(30000)]
fn leaving_client() {
    init_tracing();

    busd::testing::block_on(with_bus(leaving_client_));
}

/// The messages of each sender get to each of their recipients in the order that the sender sent
/// them, whether the recipient is a peer or a monitor, and whether the sender is a client or the
/// bus itself.
#[test]
#[instrument]
#[timeout(30000)]
fn ordering() {
    init_tracing();

    busd::testing::block_on(with_bus(ordering_));
}

/// A message that a client can't take, as it has file descriptors and the client didn't negotiate
/// passing them, doesn't hold up the messages after it.
#[test]
#[instrument]
#[timeout(30000)]
fn client_without_fds() {
    init_tracing();

    busd::testing::block_on(with_bus(client_without_fds_));
}

/// A call that a client can't take, as it has a file descriptor and the client didn't negotiate
/// passing them, gets an error from the bus, rather than wait for a reply that can't come.
#[test]
#[instrument]
#[timeout(30000)]
fn call_to_client_without_fds() {
    init_tracing();

    busd::testing::block_on(with_bus(call_to_client_without_fds_));
}

/// A duplicate serial takes precedence over an exhausted quota, and both take precedence over file
/// descriptors that the callee can't take, as with dbus-broker. A call that the bus refuses for its
/// file descriptors leaves its room in the quota to the next call, also to one of the same batch.
#[test]
#[instrument]
#[timeout(30000)]
fn refused_call_to_client_without_fds() {
    init_tracing();

    // The objects of the user are the two clients, and one call that waits for its reply.
    busd::testing::block_on(with_max_per_user(
        objects(3),
        refused_call_to_client_without_fds_,
    ));
}

/// Messages that a client can't take, as they have file descriptors and the client didn't
/// negotiate passing them, don't hold up those that the bus sends the client along with them,
/// whether the client is a peer or a monitor.
#[test]
#[instrument]
#[timeout(30000)]
fn client_without_fds_in_a_batch() {
    init_tracing();

    busd::testing::block_on(with_bus(client_without_fds_in_a_batch_));
}

/// A client is an object of its user from the moment that it connects, as with dbus-broker, so
/// that a user can't have the bus keep more of its clients than its quota by stalling their
/// handshakes: with one object for each user, a client that stalls in its handshake, as one that
/// the bus rejected, keeps the bus from taking another client of the user, which it disconnects
/// before its handshake, until the first one goes.
#[test]
#[instrument]
#[timeout(30000)]
fn stalled_handshake_counts() {
    init_tracing();

    busd::testing::block_on(with_max_per_user(objects(1), stalled_handshake_counts_));
}

/// A client that the bus can't write to anymore gets disconnected, even while the bus can still
/// read from it.
#[cfg(target_os = "linux")]
#[test]
#[instrument]
#[timeout(30000)]
fn unwritable_client() {
    init_tracing();

    busd::testing::block_on(with_bus(unwritable_client_));
}

/// A client that sends a message with more file descriptors than the bus can pass on gets
/// disconnected, rather than the recipient of the message.
///
/// The limit is Linux's, so the test runs on Linux only.
#[cfg(target_os = "linux")]
#[test]
#[instrument]
#[timeout(30000)]
fn too_many_fds() {
    init_tracing();

    busd::testing::block_on(with_bus(too_many_fds_));
}

/// A message that brings more file descriptors than its header declares gets to its recipient with
/// only those that it declares.
///
/// The recipient reads its socket itself, as a client of zbus would only take as many file
/// descriptors as the message declares, whatever comes along with it.
#[cfg(target_os = "linux")]
#[test]
#[instrument]
#[timeout(30000)]
fn undeclared_fds() {
    init_tracing();

    busd::testing::block_on(with_bus(undeclared_fds_));
}

/// A client that the bus wrote part of a message to, as it disconnects the client, gets nothing
/// more on its socket: neither the rest of the message, nor the message behind it.
#[cfg(target_os = "linux")]
#[test]
#[instrument]
#[timeout(30000)]
fn partial_write() {
    init_tracing();

    busd::testing::block_on(with_bus(partial_write_));
}

async fn slow_client_(address: String) -> anyhow::Result<()> {
    // The client takes one signal into its stream, and reads nothing more from its socket until
    // the stream is read.
    let slow = connect(&address).await?;
    let mut floods =
        MessageStream::for_match_rule(flood_rule()?, &slow, Some(NonZeroUsize::MIN)).await?;

    // The sockets between the bus and the client can't take the flood. The bus takes all of it all
    // the same, and only then answers the flooder.
    let flooder = connect(&address).await?;
    flood(&flooder, 0..FLOOD_SIGNALS).await?;
    check_served(&flooder).await?;
    // Meanwhile, it serves everyone else, and tells the credentials of the client.
    let newcomer = connect(&address).await?;
    let slow_name = BusName::from(slow.unique_name().unwrap().clone());
    let uid = DBusProxy::new(&newcomer)
        .await?
        .get_connection_unix_user(slow_name)
        .await?;
    ensure!(uid == busd::process::getuid(), "the client's UID is {uid}");

    in_order(&mut floods, 0..FLOOD_SIGNALS).await?;
    check_served(&slow).await?;

    Ok(())
}

async fn stalled_client_(bus: TestBus) -> anyhow::Result<()> {
    let (stalled, _signals) = stalled_subscriber(&bus).await?;
    let stalled_name = stalled.unique_name().unwrap().to_owned();
    let observer = bus.connect().await?;
    let mut owner_changes = owner_changes(&observer, &stalled_name).await?;
    let reader = bus.connect().await?;
    let mut floods = floods(&reader).await?;

    // Far more signals than the bus keeps for a user. The client that reads gets each part of them
    // before the flooder goes on, so the bus never keeps much for that client.
    let flooder = bus.connect().await?;
    for start in (0..FLOOD_SIGNALS).step_by(FLOOD_PART) {
        let part = start..start + FLOOD_PART as u32;
        flood(&flooder, part.clone()).await?;
        in_order(&mut floods, part).await?;
    }
    disconnected(&mut owner_changes, &stalled_name).await?;

    // The bus still answers everyone else, the flooder and a client that connects now included.
    check_served(&flooder).await?;
    let client = bus.connect().await?;
    let dbus = DBusProxy::new(&client).await?;
    let name = WellKnownName::try_from("org.zbus.Stalled")?;
    for _ in 0..10 {
        dbus.request_name(name.clone(), RequestNameFlags::empty())
            .await?;
        dbus.release_name(name.clone()).await?;
    }
    // The bus keeps nothing for the client that it disconnected anymore, so it takes another one
    // of the same user.
    let another = bus.connect_as(ANOTHER_ID, other_uid()).await?;
    check_served(&another).await?;

    Ok(())
}

async fn stalled_client_of_the_same_user_(
    bus: TestBus,
    is_monitor: bool,
    is_gone: bool,
) -> anyhow::Result<()> {
    // The slow client of another user gets this many signals more than the one that stops reading.
    const EARLIER: u32 = 30;
    // The sockets between the bus and the client that stops reading only take some of these
    // signals. The bus keeps the rest.
    const SIGNALS: u32 = 180;
    // The bus can't keep a signal of this size along with them.
    const BIG: usize = 500 * 1024;

    let sender = bus.connect_as(ANOTHER_ID, other_uid()).await?;
    let slow = bus.connect_as(SLOW_ID, other_uid() + 1).await?;
    let mut floods =
        MessageStream::for_match_rule(flood_rule()?, &slow, Some(NonZeroUsize::MIN)).await?;
    flood(&sender, 0..EARLIER).await?;
    // The bus has all the signals once it answers their sender.
    check_served(&sender).await?;
    let (stalled, socket) = client_on_socket(bus.address()).await?;
    let rule = flood_rule()?;
    let mut unread =
        MessageStream::for_match_rule(rule.clone(), &stalled, Some(NonZeroUsize::MIN)).await?;
    if is_monitor {
        become_monitor(&stalled, &[rule]).await?;
    }
    let recipient = bus.connect().await?;
    let mut bigs = MessageStream::for_match_rule(big_rule()?, &recipient, None).await?;
    flood(&sender, EARLIER..EARLIER + SIGNALS).await?;
    check_served(&sender).await?;
    if is_gone {
        socket.0.get_ref().shutdown(Shutdown::Write)?;
        // The bus counts the three others alone once it removed the client. It still writes to the
        // client what it queued before.
        let stats = StatsProxy::new(&recipient).await?;
        while stats.get_stats().await?.active_connections() != Some(3) {}
    }
    emit_big(&sender, BIG).await?;

    let big = bigs.next().await.context("the stream ended")??;
    let len = big.body().deserialize::<&str>()?.len();
    ensure!(len == BIG, "the client got {len} bytes");
    check_served(&recipient).await?;
    // Once the other client reads again, it misses some of the signals, and finds its connection
    // closed.
    let mut num_signals = 0;
    while let Some(Ok(_)) = unread.next().await {
        num_signals += 1;
    }
    ensure!(num_signals < SIGNALS, "the client got all signals");
    closed(&stalled).await?;
    in_order(&mut floods, 0..EARLIER + SIGNALS).await?;
    check_served(&slow).await?;

    Ok(())
}

async fn big_signal_(bus: TestBus) -> anyhow::Result<()> {
    // The bus keeps at most this many signals for the slow client.
    const SIGNALS: u32 = 100;
    // The bus can keep a signal of this size, but not along with them.
    const BIG: usize = 900 * 1024;

    let slow = bus.connect().await?;
    let mut floods =
        MessageStream::for_match_rule(flood_rule()?, &slow, Some(NonZeroUsize::MIN)).await?;
    let recipient = bus.connect().await?;
    let _bigs = MessageStream::for_match_rule(big_rule()?, &recipient, None).await?;
    let sender = bus.connect_as(ANOTHER_ID, other_uid()).await?;
    flood(&sender, 0..SIGNALS).await?;
    emit_big(&sender, BIG).await?;

    closed(&recipient).await?;
    in_order(&mut floods, 0..SIGNALS).await?;
    check_served(&slow).await?;

    Ok(())
}

async fn stalled_owner_(bus: TestBus) -> anyhow::Result<()> {
    let observer = bus.connect().await?;
    let dbus = DBusProxy::new(&observer).await?;
    let queued = WellKnownName::try_from("org.zbus.Queued")?;
    dbus.request_name(queued.clone(), RequestNameFlags::empty())
        .await?;
    let mut changes = all_owner_changes(&observer).await?;

    // A client that owns two names, and waits in the queue for a third, stops reading.
    let stalled = bus.connect_as(STALLED_ID, other_uid()).await?;
    let stalled_name = stalled.unique_name().unwrap().to_owned();
    let owned = ["org.zbus.Owned1", "org.zbus.Owned2"];
    let stalled_dbus = DBusProxy::new(&stalled).await?;
    for name in owned {
        let reply = stalled_dbus
            .request_name(name.try_into()?, RequestNameFlags::empty())
            .await?;
        ensure!(
            reply == RequestNameReply::PrimaryOwner,
            "asking for `{name}` got {reply:?}"
        );
    }
    let reply = stalled_dbus
        .request_name(queued.clone(), RequestNameFlags::empty())
        .await?;
    ensure!(
        reply == RequestNameReply::InQueue,
        "asking for `{queued}` got {reply:?}"
    );
    let queue = dbus.list_queued_owners(queued.clone()).await?;
    ensure!(
        queue.contains(&stalled_name),
        "the queue for `{queued}` is {queue:?}"
    );
    let _signals = stall(&stalled).await?;
    let flooder = bus.connect().await?;
    flood(&flooder, 0..FLOOD_SIGNALS).await?;

    // The bus releases the names of the client, and then its unique name.
    let mut released = vec![];
    loop {
        let (name, old_owner, new_owner) = next_owner_change(&mut changes).await?;
        if old_owner != stalled_name.as_str() {
            continue;
        }
        ensure!(new_owner.is_empty(), "`{name}` went to `{new_owner}`");
        if name == stalled_name.as_str() {
            break;
        }
        released.push(name);
    }
    released.sort();
    ensure!(released == owned, "the bus released {released:?}");

    // Nothing is left of the client: not its names, nor its place in the queue.
    for name in owned {
        ensure!(
            !dbus.name_has_owner(name.try_into()?).await?,
            "`{name}` still has an owner"
        );
    }
    let queue = dbus.list_queued_owners(queued.clone()).await?;
    ensure!(
        !queue.contains(&stalled_name),
        "the queue for `{queued}` is {queue:?}"
    );
    ensure!(
        !dbus.name_has_owner(BusName::from(&stalled_name)).await?,
        "`{stalled_name}` is still there"
    );
    let names = dbus.list_names().await?;
    ensure!(
        !names
            .iter()
            .any(|name| name.as_str() == stalled_name.as_str()),
        "`{stalled_name}` is still listed"
    );
    no_more_changes_of(&mut changes, &stalled_name).await?;

    Ok(())
}

async fn stalled_monitor_(bus: TestBus) -> anyhow::Result<()> {
    // A monitor of every message, whose stream takes one: once a message is in it, the monitor
    // reads nothing more from its socket.
    let stalled = connection::Builder::address(bus.address())
        .max_queued(NonZeroUsize::MIN)
        .build()
        .await?;
    become_monitor(&stalled, &[]).await?;
    let stalled_messages = MessageStream::from(&stalled);

    // Only clients of the user of the bus and of root may become monitors, so the monitor is of
    // the user of the bus, and the flooder of another one.
    let flooder = bus.connect_as(ANOTHER_ID, other_uid()).await?;
    flood(&flooder, 0..FLOOD_SIGNALS).await?;
    check_served(&flooder).await?;

    // The bus disconnected the monitor: once the monitor reads again, it finds its connection
    // closed.
    drop(stalled_messages);
    closed(&stalled).await?;

    Ok(())
}

async fn leaving_client_(address: String) -> anyhow::Result<()> {
    let observer = connect(&address).await?;
    let mut changes = all_owner_changes(&observer).await?;
    let stalled = connect(&address).await?;
    let signals = stall(&stalled).await?;
    let stalled_name = stalled.unique_name().unwrap().to_owned();

    // The bus answers the flooder once it took the flood, most of which it keeps for the client.
    let flooder = connect(&address).await?;
    flood(&flooder, 0..FLOOD_SIGNALS).await?;
    check_served(&flooder).await?;
    drop((stalled, signals));

    // The bus says once that the client went.
    loop {
        let (changed, old_owner, new_owner) = next_owner_change(&mut changes).await?;
        if old_owner == stalled_name.as_str() {
            ensure!(
                changed == stalled_name.as_str() && new_owner.is_empty(),
                "`{changed}` went from `{old_owner}` to `{new_owner}`"
            );
            break;
        }
    }
    no_more_changes_of(&mut changes, &stalled_name).await?;

    // And it carries on.
    check_served(&flooder).await?;
    let newcomer = connect(&address).await?;
    check_served(&newcomer).await?;

    Ok(())
}

async fn ordering_(address: String) -> anyhow::Result<()> {
    // A client that gets the signals that the sender broadcasts as well as those that the sender
    // sends to it, one that gets the broadcasts alone, and a monitor of both, and of the owners of
    // a name.
    let both = connect(&address).await?;
    let both_name = both.unique_name().unwrap().to_owned();
    let mut both_got = sequence(&both).await?;
    let broadcasts = connect(&address).await?;
    let mut broadcasts_got = sequence(&broadcasts).await?;
    let name = "org.zbus.Order";
    let (_monitor, mut monitored) =
        monitor(&address, &[sequence_rule()?, owner_rule(name)?]).await?;

    let sender = connect(&address).await?;
    for i in 0..SEQUENCE {
        let destination = (i % 2 == 1).then_some(both_name.as_str());
        sender
            .emit_signal(destination, "/org/zbus/Order", "org.zbus.Order", "Seq", &i)
            .await?;
    }
    for i in 0..SEQUENCE {
        next_in_sequence(&mut both_got, i).await?;
        next_in_sequence(&mut monitored, i).await?;
    }
    for i in (0..SEQUENCE).step_by(2) {
        next_in_sequence(&mut broadcasts_got, i).await?;
    }

    // The bus's own messages, as a client asks for the name and releases it, time after time.
    let owner = connection::Builder::address(address.as_str())
        .max_queued(NonZeroUsize::new(1024).unwrap())
        .build()
        .await?;
    let owner_name = owner.unique_name().unwrap().to_owned();
    let mut owner_got = MessageStream::from(&owner);
    let watcher = connect(&address).await?;
    let mut owner_changes = owner_changes(&watcher, name).await?;
    let mut calls = vec![];
    for _ in 0..NAME_ROUNDS {
        let reply = call_bus(&owner, "RequestName", &(name, 0u32)).await?;
        calls.push((reply.header().reply_serial().unwrap(), "NameAcquired"));
        let reply = call_bus(&owner, "ReleaseName", &name).await?;
        calls.push((reply.header().reply_serial().unwrap(), "NameLost"));
    }

    // Each of them reaches those it is for in the order that the bus sent it: the owner gets the
    // signal that it acquired or lost the name before the reply to its call, and the others get
    // the changes of the owner of the name in turn.
    for (serial, signal) in calls {
        let mut signalled = false;
        loop {
            let msg = owner_got.next().await.context("the stream ended")??;
            let header = msg.header();
            if header.reply_serial() == Some(serial) {
                break;
            }
            if header
                .member()
                .is_some_and(|member| member.as_str() == signal)
                && msg.body().deserialize::<&str>()? == name
            {
                signalled = true;
            }
        }
        ensure!(signalled, "the reply came before `{signal}`");
    }
    for _ in 0..NAME_ROUNDS {
        for stream in [&mut owner_changes, &mut monitored] {
            for (old_owner, new_owner) in [("", owner_name.as_str()), (owner_name.as_str(), "")] {
                let (changed, old, new) = next_owner_change(stream).await?;
                ensure!(
                    (changed.as_str(), old.as_str(), new.as_str()) == (name, old_owner, new_owner),
                    "`{changed}` went from `{old}` to `{new}`"
                );
            }
        }
    }

    Ok(())
}

async fn client_without_fds_(address: String) -> anyhow::Result<()> {
    let (client, _) = client_on_socket(&address).await?;
    let client_name = client.unique_name().unwrap().to_owned();

    // A signal with a file descriptor for the client, then a call to the bus, which returns once
    // the bus has handled the signal.
    let sender = connect(&address).await?;
    let file = File::open("/dev/null")?;
    sender
        .emit_signal(
            Some(client_name.as_str()),
            "/org/zbus/Fds",
            "org.zbus.Fds",
            "WithFd",
            &Fd::from(&file),
        )
        .await?;
    DBusProxy::new(&sender).await?.get_id().await?;

    // The reply to a call of the client comes after the signal, and still gets to it.
    DBusProxy::new(&client).await?.get_id().await?;

    Ok(())
}

async fn call_to_client_without_fds_(address: String) -> anyhow::Result<()> {
    let (client, _) = client_on_socket(&address).await?;
    let client_name = client.unique_name().unwrap().to_owned();
    let caller = connect(&address).await?;
    let file = File::open("/dev/null")?;

    let reply = caller
        .call_method(
            Some(client_name.as_str()),
            "/org/zbus/Fds",
            Some("org.zbus.Fds"),
            "WithFd",
            &Fd::from(&file),
        )
        .await;
    ensure!(
        matches!(reply, Err(zbus::Error::FDO(ref e)) if matches!(**e, fdo::Error::Failed(_))),
        "the caller got {reply:?}"
    );

    Ok(())
}

async fn refused_call_to_client_without_fds_(bus: TestBus) -> anyhow::Result<()> {
    let (client, _) = client_on_socket(bus.address()).await?;
    let client_name = client.unique_name().unwrap().to_owned();
    let mut calls = MessageStream::from(&client);
    let caller = bus.connect().await?;
    let mut replies = MessageStream::from(&caller);
    let file = File::open("/dev/null")?;
    let fd = Fd::from(&file);
    let call = |member| {
        Message::method_call("/org/zbus/Fds", member)
            .destination(&client_name)
            .interface("org.zbus.Fds")
    };
    let batch = [call("WithFd").build(&fd)?, call("Waits").build(&())?];
    let [with_fd, waiting] = &batch;
    let serial = waiting.primary_header().serial_num();

    // There is room for one call. The client can't take the first call, so the second one takes the
    // room, though the bus gets both at once. The client doesn't answer it.
    caller.send_all(&batch).await?;
    expect_error(&mut replies, with_fd, "Failed").await?;
    loop {
        let msg = calls.next().await.context("the stream ended")??;
        if msg.message_type() == message::Type::MethodCall {
            let header = msg.header();
            let member = header.member().unwrap();
            ensure!(member == "Waits", "the client got the `{member}` call");
            break;
        }
    }
    let beyond = call("WithFd").build(&fd)?;
    caller.send(&beyond).await?;
    expect_error(&mut replies, &beyond, "LimitsExceeded").await?;
    let same_serial = call("WithFd").serial(serial).build(&fd)?;
    caller.send(&same_serial).await?;
    expect_error(&mut replies, &same_serial, "AccessDenied").await?;

    Ok(())
}

async fn client_without_fds_in_a_batch_(address: String) -> anyhow::Result<()> {
    let (client, _) = client_on_socket(&address).await?;
    let client_name = client.unique_name().unwrap().to_owned();
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.zbus.Fds")
        .build()?;
    let signals = MessageStream::for_match_rule(rule.clone(), &client, None).await?;
    let (monitor, _) = client_on_socket(&address).await?;
    let monitored = MessageStream::from(&monitor);
    become_monitor(&monitor, &[rule]).await?;

    // Signals for the client, one with a file descriptor between two without, which the sender
    // sends at once, for the bus to forward them together.
    let sender = connect(&address).await?;
    let file = File::open("/dev/null")?;
    let signal =
        |member| Message::signal("/org/zbus/Fds", "org.zbus.Fds", member).destination(&client_name);
    let msgs = [
        signal("Before").build(&())?,
        signal("WithFd").build(&Fd::from(&file))?,
        signal("After").build(&())?,
    ];
    sender.send_all(&msgs).await?;

    // The client and the monitor get the two without.
    for mut stream in [signals, monitored] {
        let mut members = Vec::new();
        while members.len() < 2 {
            let msg = stream.next().await.context("the stream ended")??;
            let header = msg.header();
            // The monitor gets the answer to its call, too.
            if header.interface().map(|name| name.as_str()) == Some("org.zbus.Fds") {
                members.extend(header.member().map(|member| member.to_string()));
            }
        }
        ensure!(members == ["Before", "After"], "got {members:?}");
    }

    Ok(())
}

async fn stalled_handshake_counts_(bus: TestBus) -> anyhow::Result<()> {
    stalled_handshake_keeps_others_out(bus.address()).await?;

    // Once the bus sees the stalled client go, it takes another client of the user.
    let deadline = Instant::now() + WAIT;
    while bus.connect().await.is_err() {
        ensure!(
            Instant::now() < deadline,
            "the bus took no other client of the user once the stalled one went"
        );
        SharedRuntime::current()?.sleep(PAUSE).await;
    }

    Ok(())
}

/// Check that a client stalled in its handshake with the bus at `address` keeps the other clients
/// of its user out, as the quota of the user takes one client. The stalled client goes as this
/// returns.
async fn stalled_handshake_keeps_others_out(address: &str) -> anyhow::Result<()> {
    let path = path_of(address);
    let _stalled = {
        let path = path.clone();
        zruntime::unblock(move || rejected_handshake(&path)).await?
    };

    let turned_away = zruntime::unblock(move || {
        let mut stream = UnixStream::connect(&path)?;
        stream.set_read_timeout(Some(WAIT))?;

        stream.read(&mut [0])
    });
    let read = turned_away
        .await
        .context("the bus kept another client of the user")?;
    ensure!(
        read == 0,
        "the bus sent another client of the user something"
    );
    ensure!(
        connect(address).await.is_err(),
        "the bus took another client of the user"
    );

    Ok(())
}

#[cfg(target_os = "linux")]
async fn unwritable_client_(address: String) -> anyhow::Result<()> {
    let (client, socket) = client_on_socket(&address).await?;
    let client_name = client.unique_name().unwrap().to_owned();
    let observer = connect(&address).await?;
    let mut owner_changes = owner_changes(&observer, &client_name).await?;

    // On Linux, writing to a socket fails once its peer shuts it down for reading.
    socket.0.get_ref().shutdown(Shutdown::Read)?;
    let sender = connect(&address).await?;
    sender
        .emit_signal(
            Some(client_name.as_str()),
            "/org/zbus/Unwritable",
            "org.zbus.Unwritable",
            "Unwritable",
            &(),
        )
        .await?;

    // The bus disconnects the client, and says so.
    disconnected(&mut owner_changes, &client_name).await
}

#[cfg(target_os = "linux")]
async fn too_many_fds_(address: String) -> anyhow::Result<()> {
    let recipient = connect(&address).await?;
    let recipient_name = recipient.unique_name().unwrap().to_owned();
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.zbus.Fds")
        .member("WithFds")
        .build()?;
    let mut signals = MessageStream::for_match_rule(rule, &recipient, None).await?;
    let path = path_of(&address);
    let (sender, _) = zruntime::unblock(move || RawClient::connect(&path)).await?;
    let files = (0..=MAX_MESSAGE_FDS)
        .map(|_| File::open("/dev/null"))
        .collect::<io::Result<Vec<_>>>()?;

    // A message with as many file descriptors as the bus can pass on gets to the recipient.
    let signal = with_fds(&recipient_name, &files[..MAX_MESSAGE_FDS])?;
    let sender = zruntime::unblock(move || sender.send(&signal).map(|()| sender)).await?;
    let msg = signals.next().await.unwrap()?;
    let fds = msg.data().fds().len();
    ensure!(
        fds == MAX_MESSAGE_FDS,
        "the signal came with {fds} file descriptors"
    );

    // With one more, the bus disconnects the sender, and the recipient stays.
    let signal = with_fds(&recipient_name, &files)?;
    zruntime::unblock(move || sender.send(&signal).and_then(|()| sender.disconnected()))
        .await
        .context("the bus didn't disconnect the sender")?;
    DBusProxy::new(&recipient).await?.get_id().await?;

    Ok(())
}

#[cfg(target_os = "linux")]
async fn undeclared_fds_(address: String) -> anyhow::Result<()> {
    let path = path_of(&address);
    let files = (0..3)
        .map(|_| File::open("/dev/null"))
        .collect::<io::Result<Vec<_>>>()?;
    let (msg, fds) = zruntime::unblock(move || {
        let (recipient, recipient_name) = RawClient::connect(&path)?;
        // The `NameAcquired` signal of its unique name.
        recipient.read_message()?;
        let (sender, _) = RawClient::connect(&path)?;

        // A signal that declares one file descriptor, and brings all three.
        let signal = with_fds(&recipient_name, &files[..1])?;
        let fds: Vec<_> = files.iter().map(AsFd::as_fd).collect();
        sender.send_with_fds(signal.data(), &fds)?;

        anyhow::Ok(recipient.read_message_with_fds()?)
    })
    .await?;
    let member = b"WithFds";
    ensure!(
        msg.windows(member.len()).any(|bytes| bytes == member),
        "the recipient got another message"
    );
    ensure!(
        fds.len() == 1,
        "the signal came with {} file descriptors",
        fds.len()
    );

    Ok(())
}

#[cfg(target_os = "linux")]
async fn partial_write_(address: String) -> anyhow::Result<()> {
    // A client that reads what the bus sends it as it says hello, and then stops reading.
    let path = path_of(&address);
    let (client, client_name) = zruntime::unblock(move || {
        let (client, name) = RawClient::connect(&path)?;
        // The `NameAcquired` signal of its unique name.
        client.read_message()?;

        anyhow::Ok((client, name))
    })
    .await?;

    // A signal far bigger than the socket of the client can take, and another one behind it. The
    // bus answers the sender once it took both.
    let sender = connect(&address).await?;
    let big = "x".repeat(BIG_SIGNAL);
    for (member, body) in [("Big", big.as_str()), ("Small", "small")] {
        sender
            .emit_signal(
                Some(client_name.as_str()),
                "/org/zbus/Partial",
                "org.zbus.Partial",
                member,
                &body,
            )
            .await?;
    }
    check_served(&sender).await?;

    // The bus disconnects the client because it sends something other than a message. The client
    // then reads what it has on its socket: the start of the big signal, and nothing after it.
    let received = zruntime::unblock(move || {
        client.send_with_fds(&[0; 16], &[])?;

        client.disconnected()
    })
    .await?;
    ensure!(
        received.len() >= 16,
        "the client got no start of the big signal"
    );
    ensure!(
        received.len() < message_len(&received),
        "the client got more than the start of the big signal"
    );
    let body = &received[body_start(&received)..];
    ensure!(
        body.len() > 4 && body[4..].iter().all(|&byte| byte == b'x'),
        "the client got something other than the big signal after its start"
    );
    check_served(&sender).await?;

    Ok(())
}

/// How much the bus keeps for each user in the tests where a client stops reading for good. That
/// is far less than [`flood`] sends.
const FEW_BYTES: Resources = Resources {
    num_bytes: 1024 * 1024,
    ..Resources::MAX_PER_USER
};

/// The size of the big signal of `partial_write`.
#[cfg(target_os = "linux")]
const BIG_SIGNAL: usize = 4 * 1024 * 1024;

/// How many signals [`flood`] sends in all, how many of them `stalled_client` sends at a time, and
/// how big each one is. All of them are far more than the sockets between the bus and a client can
/// take.
const FLOOD_SIGNALS: u32 = 512;
const FLOOD_PART: usize = 32;
const FLOOD_PAYLOAD: usize = 4096;

/// How many signals the sender of `ordering` sends, and how many times its owner of a name asks
/// for it and releases it.
const SEQUENCE: u32 = 200;
const NAME_ROUNDS: usize = 20;

/// Per-user limits with room for `num_objects` objects.
fn objects(num_objects: usize) -> Resources {
    Resources {
        num_objects,
        ..Resources::MAX_PER_USER
    }
}

/// A client of [`other_uid`] that is subscribed to every signal, and reads none: see [`stall`].
///
/// What the bus keeps for it doesn't count for the user of the other clients.
async fn stalled_subscriber(bus: &TestBus) -> anyhow::Result<(Connection, MessageStream)> {
    let conn = bus.connect_as(STALLED_ID, other_uid()).await?;
    let signals = stall(&conn).await?;

    Ok((conn, signals))
}

/// The numbers of the clients that the tests connect as other users. Those of the clients that
/// connect through the listening socket of the bus are far lower.
const STALLED_ID: usize = 1_000_001;
const ANOTHER_ID: usize = 1_000_002;
const SLOW_ID: usize = 1_000_003;

/// A user other than the one that runs the test and the bus.
fn other_uid() -> u32 {
    busd::process::getuid() + 1
}

/// Subscribe `conn` to every signal, through a stream that holds one, for it to stop reading.
///
/// Once a signal is in the stream, which is never read, the client reads nothing more from its
/// socket.
async fn stall(conn: &Connection) -> anyhow::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .build()?;

    Ok(MessageStream::for_match_rule(rule, conn, Some(NonZeroUsize::MIN)).await?)
}

/// Take the reply to `call` out of `replies`, which must be the error `name` of the bus.
async fn expect_error(
    replies: &mut MessageStream,
    call: &Message,
    name: &str,
) -> anyhow::Result<()> {
    let serial = call.primary_header().serial_num();
    let reply = loop {
        let msg = replies.next().await.context("the stream ended")??;
        if msg.header().reply_serial() == Some(serial) {
            break msg;
        }
    };
    let header = reply.header();
    ensure!(
        header.sender().unwrap() == busd::fdo::BUS_NAME
            && header
                .error_name()
                .and_then(|error| error.strip_prefix("org.freedesktop.DBus.Error."))
                == Some(name),
        "the caller got {reply:?} rather than `{name}`"
    );

    Ok(())
}

/// A client on a socket that zbus doesn't negotiate passing file descriptors over.
async fn client_on_socket(address: &str) -> anyhow::Result<(Connection, ClientSocket)> {
    let path = path_of(address);
    let stream = zruntime::unblock(move || UnixStream::connect(path)).await?;
    let socket = ClientSocket(Arc::new(AsyncIo::new(&SharedRuntime::current()?, stream)?));
    let conn = connection::Builder::socket(socket.clone())
        // A reply that never comes fails the call, rather than have the test time out.
        .method_timeout(Duration::from_secs(5))
        .build()
        .await?;

    Ok((conn, socket))
}

/// A monitor of what `rules` match, every message if there are none, which reads all of it.
async fn monitor(
    address: &str,
    rules: &[MatchRule<'_>],
) -> anyhow::Result<(Connection, MessageStream)> {
    let conn = connection::Builder::address(address)
        .max_queued(NonZeroUsize::new(4 * FLOOD_SIGNALS as usize).unwrap())
        .build()
        .await?;
    let stream = MessageStream::from(&conn);
    become_monitor(&conn, rules).await?;

    Ok((conn, stream))
}

async fn become_monitor(conn: &Connection, rules: &[MatchRule<'_>]) -> zbus::Result<()> {
    MonitoringProxy::builder(conn)
        .cache_properties(CacheProperties::No)
        .build()
        .await?
        .become_monitor(rules, 0)
        .await?;

    Ok(())
}

/// Wait for the connection of a client that the bus disconnects to close.
async fn closed(conn: &Connection) -> anyhow::Result<()> {
    SharedRuntime::current()?
        .timeout(WAIT, conn.closed())
        .await
        .context("the bus didn't disconnect the client")
}

/// Make a call to the bus, and return the reply.
async fn call_bus<B>(conn: &Connection, method: &str, body: &B) -> zbus::Result<Message>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        method,
        body,
    )
    .await
}

/// The `NameOwnerChanged` signals for `name`, as `conn` gets them.
async fn owner_changes(conn: &Connection, name: &str) -> anyhow::Result<MessageStream> {
    let rule = owner_rule(name)?;

    Ok(MessageStream::for_match_rule(rule, conn, NonZeroUsize::new(1024)).await?)
}

/// The `NameOwnerChanged` signals for any name, as `conn` gets them.
async fn all_owner_changes(conn: &Connection) -> anyhow::Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .build()?;

    Ok(MessageStream::for_match_rule(rule, conn, NonZeroUsize::new(1024)).await?)
}

fn owner_rule(name: &str) -> zbus::Result<MatchRule<'_>> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, name)
        .build()
}

/// The next `NameOwnerChanged` signal in `stream`: the name, and its old and new owners.
async fn next_owner_change(stream: &mut MessageStream) -> anyhow::Result<(String, String, String)> {
    loop {
        let msg = stream.next().await.context("the stream ended")??;
        if msg
            .header()
            .member()
            .is_some_and(|member| member.as_str() == "NameOwnerChanged")
        {
            return Ok(msg.body().deserialize()?);
        }
    }
}

/// Wait for the bus to say that the client of the unique name `name` is gone.
async fn disconnected(
    owner_changes: &mut MessageStream,
    name: &UniqueName<'_>,
) -> anyhow::Result<()> {
    loop {
        let (changed, old_owner, new_owner) = next_owner_change(owner_changes).await?;
        // The bus may only now say that the client came.
        if old_owner.is_empty() {
            continue;
        }
        ensure!(changed == name.as_str(), "unexpected name `{changed}`");
        ensure!(new_owner.is_empty(), "`{name}` went to `{new_owner}`");

        return Ok(());
    }
}

/// Check that the bus doesn't say again that the client of the unique name `name` went, or
/// anything that it owned did, for a while.
async fn no_more_changes_of(
    changes: &mut MessageStream,
    name: &UniqueName<'_>,
) -> anyhow::Result<()> {
    let runtime = SharedRuntime::current()?;
    while let Ok(change) = runtime.timeout(PAUSE, next_owner_change(changes)).await {
        let (changed, old_owner, _) = change?;
        ensure!(
            old_owner != name.as_str(),
            "the bus said again that `{changed}` went"
        );
    }

    Ok(())
}

/// How long the tests wait to see that nothing more comes, or before they try something again.
const PAUSE: Duration = Duration::from_millis(300);

fn flood_rule() -> zbus::Result<MatchRule<'static>> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.zbus.Flood")
        .member("Flood")
        .build()
}

/// The signals of [`flood`], as `conn` gets them, in a stream that holds them all.
async fn floods(conn: &Connection) -> anyhow::Result<MessageStream> {
    let max_queued = NonZeroUsize::new(2 * FLOOD_SIGNALS as usize);

    Ok(MessageStream::for_match_rule(flood_rule()?, conn, max_queued).await?)
}

/// Broadcast the signals of `numbers`, each with its number and [`FLOOD_PAYLOAD`] bytes.
async fn flood(conn: &Connection, numbers: Range<u32>) -> zbus::Result<()> {
    let payload = "x".repeat(FLOOD_PAYLOAD);
    for i in numbers {
        conn.emit_signal(
            None::<&str>,
            "/org/zbus/Flood",
            "org.zbus.Flood",
            "Flood",
            &(i, payload.as_str()),
        )
        .await?;
    }

    Ok(())
}

fn big_rule() -> zbus::Result<MatchRule<'static>> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.zbus.Big")
        .member("Big")
        .build()
}

/// Broadcast a signal of `size` bytes.
async fn emit_big(conn: &Connection, size: usize) -> zbus::Result<()> {
    conn.emit_signal(
        None::<&str>,
        "/org/zbus/Big",
        "org.zbus.Big",
        "Big",
        &"x".repeat(size),
    )
    .await
}

/// Read the signals of `numbers` that [`flood`] sends from `stream`, which must come in order.
async fn in_order(stream: &mut MessageStream, numbers: Range<u32>) -> anyhow::Result<()> {
    let mut expected = numbers.start;
    while expected < numbers.end {
        let msg = stream.next().await.context("the stream ended")??;
        if msg
            .header()
            .member()
            .is_none_or(|member| member.as_str() != "Flood")
        {
            continue;
        }
        let (got, _): (u32, &str) = msg.body().deserialize()?;
        ensure!(got == expected, "got signal {got} rather than {expected}");
        expected += 1;
    }

    Ok(())
}

fn sequence_rule() -> zbus::Result<MatchRule<'static>> {
    MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface("org.zbus.Order")
        .member("Seq")
        .build()
}

/// The signals of the sender of `ordering`, as `conn` gets them, in a stream that holds them all.
async fn sequence(conn: &Connection) -> anyhow::Result<MessageStream> {
    let max_queued = NonZeroUsize::new(2 * SEQUENCE as usize);

    Ok(MessageStream::for_match_rule(sequence_rule()?, conn, max_queued).await?)
}

/// Read the next signal of the sender of `ordering` from `stream`, which must be number `i`.
async fn next_in_sequence(stream: &mut MessageStream, i: u32) -> anyhow::Result<()> {
    loop {
        let msg = stream.next().await.context("the stream ended")??;
        if msg
            .header()
            .member()
            .is_some_and(|member| member.as_str() == "Seq")
        {
            let got: u32 = msg.body().deserialize()?;
            ensure!(got == i, "got signal {got} rather than {i}");

            return Ok(());
        }
    }
}

/// A client's Unix socket, wrapped so that zbus doesn't see it as one.
///
/// So zbus doesn't negotiate passing file descriptors over it, and a test can reach the socket
/// under the client's connection.
#[derive(Debug, Clone)]
struct ClientSocket(Arc<AsyncIo<UnixStream, Shared>>);

impl Socket for ClientSocket {
    type ReadHalf = Self;
    type WriteHalf = Self;

    fn split(self) -> Split<Self, Self> {
        Split::new(self.clone(), self)
    }
}

#[async_trait]
impl ReadHalf for ClientSocket {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let len = self.0.read_with(|mut stream| stream.read(buf)).await?;

        Ok((len, vec![]))
    }
}

#[async_trait]
impl WriteHalf for ClientSocket {
    async fn sendmsg(&mut self, buf: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        assert!(
            fds.is_empty(),
            "file descriptors to send over a socket that can't"
        );

        self.0.write_with(|mut stream| stream.write(buf)).await
    }

    async fn close(&mut self) -> io::Result<()> {
        self.0.get_ref().shutdown(Shutdown::Both)
    }
}

/// A signal for `destination`, with a file descriptor of each of `files`.
#[cfg(target_os = "linux")]
fn with_fds(destination: &UniqueName<'_>, files: &[File]) -> zbus::Result<Message> {
    let fds: Vec<_> = files.iter().map(Fd::from).collect();

    Message::signal("/org/zbus/Fds", "org.zbus.Fds", "WithFds")
        .destination(destination)
        .build(&fds)
}

/// Connect to the bus on `path`, and start a handshake that the bus rejects, as the client claims
/// to be of another user than the one that its socket tells, without going on with it.
fn rejected_handshake(path: &Path) -> anyhow::Result<UnixStream> {
    let mut stream = UnixStream::connect(path)?;
    let uid = (busd::process::getuid() + 1).to_string();
    let uid: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
    stream.write_all(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes())?;
    read_line(&stream, "REJECTED")?;

    Ok(stream)
}
