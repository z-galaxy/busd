#![cfg(feature = "testing")]

use std::{future::poll_fn, mem, path::Path, sync::Arc, task::Poll, thread};

use anyhow::{anyhow, ensure};
use busd::{
    fdo::{BUS_NAME, MONITORING, PATH},
    peers::MAX_BATCH,
    testing::{
        call_bus, init_tracing, path_of, unread, with_bus, with_max_per_user, RawClient, TestBus,
    },
    user::Resources,
};
use ntest::timeout;
use tracing::instrument;
use zbus::{message, names::OwnedUniqueName, Message};
use zruntime::{spawn_local, unblock};

/// The turn of a client ends after a while, even if the client sends messages as fast as the bus
/// forwards them. The bus looks for messages of the others then. So the message of another client
/// gets to its recipient soon.
#[test]
#[instrument]
#[timeout(30000)]
fn message_while_others_keep_the_bus_busy() {
    init_tracing();

    busd::testing::block_on(with_bus(message_while_others_keep_the_bus_busy_));
}

/// The batch of a client ends early if its messages take the bus long, such as those that the bus
/// matches against many rules.
#[test]
#[instrument]
#[timeout(30000)]
fn batch_of_costly_messages() {
    init_tracing();

    let max = Resources {
        num_match_rules: NUM_RULES,
        ..Resources::MAX_PER_USER
    };
    busd::testing::block_on(with_max_per_user(max, batch_of_costly_messages_));
}

/// When a client goes, the bus releases its names in batches, and lets the others have their turn
/// after each.
#[test]
#[instrument]
#[timeout(30000)]
fn others_have_their_turn_as_a_client_with_many_names_goes() {
    init_tracing();

    busd::testing::block_on(with_bus(
        others_have_their_turn_as_a_client_with_many_names_goes_,
    ));
}

/// The bus releases the names of a client that goes a few at a time. The client is still there for
/// the others meanwhile, with the names that are left. The signals tell of each change.
#[test]
#[instrument]
#[timeout(30000)]
fn client_that_goes_has_the_names_that_are_left() {
    init_tracing();

    busd::testing::block_on(with_bus(client_that_goes_has_the_names_that_are_left_));
}

/// When a client goes, the bus answers the calls that wait on it in batches, and lets the others
/// have their turn after each.
#[test]
#[instrument]
#[timeout(30000)]
fn others_have_their_turn_as_a_client_with_many_calls_goes() {
    init_tracing();

    busd::testing::block_on(with_bus(
        others_have_their_turn_as_a_client_with_many_calls_goes_,
    ));
}

/// When a client becomes a monitor, the bus answers the calls that wait on it in batches too.
#[test]
#[instrument]
#[timeout(30000)]
fn others_have_their_turn_as_a_client_with_many_calls_becomes_a_monitor() {
    init_tracing();

    busd::testing::block_on(with_bus(
        others_have_their_turn_as_a_client_with_many_calls_becomes_a_monitor_,
    ));
}

async fn message_while_others_keep_the_bus_busy_(address: String) -> anyhow::Result<()> {
    let ((client, name), others) = client_and_others(&address).await?;
    let others = others
        .into_iter()
        .map(|(other, name)| Ok(keep_busy(other, &signal_to(&name)?)))
        .collect::<anyhow::Result<_>>()?;

    expect_soon(client, signal_to(&name)?, others).await
}

async fn batch_of_costly_messages_(bus: TestBus) -> anyhow::Result<()> {
    let path = path_of(bus.address());
    let (_monitor, (sender, _), (receiver, name)) = unblock(move || {
        // The bus matches each message against the rules of the monitor. None of them matches.
        let (monitor, _) = connect(&path)?;
        let rules: Vec<_> = (0..NUM_RULES)
            .map(|i| format!("member='Other{i}'"))
            .collect();
        let become_monitor = become_monitor(&rules)?;
        monitor.send(&become_monitor)?;
        monitor.ensure_replied(&become_monitor)?;

        anyhow::Ok((monitor, connect(&path)?, connect(&path)?))
    })
    .await?;
    let signals = signal_to(&name)?.data().repeat(NUM_EXPECTED);
    // This may block, as not every platform has a socket take them all at once.
    thread::spawn(move || sender.send_with_fds(&signals, &[]));

    expect_batches(receiver, MAX_BATCH - 1).await
}

async fn others_have_their_turn_as_a_client_with_many_names_goes_(
    address: String,
) -> anyhow::Result<()> {
    let ((owner, _), observer) = unblock(move || owner_and_observer(&path_of(&address))).await?;
    drop(owner);

    expect_batches(observer, MAX_BATCH).await
}

async fn client_that_goes_has_the_names_that_are_left_(address: String) -> anyhow::Result<()> {
    // The bus releases the names in their order. It releases these in the last two batches.
    const LATE: &str = "org.zbus.Busy9";
    const LAST: &str = "org.zbus.Last";

    let ((owner, owner_name), observer, (heir, heir_name)) = unblock(move || {
        let path = path_of(&address);
        let (owner, observer) = owner_and_observer(&path)?;
        let heir = connect(&path)?;
        // The owner queues for a name of the heir, and the heir for one of the owner.
        for (client, name) in [(&heir.0, LAST), (&owner.0, LAST), (&heir.0, LATE)] {
            request_name(client, name)?;
        }
        subscribe(&observer, &format!("arg0='{}'", owner.1))?;

        anyhow::Ok((owner, observer, heir))
    })
    .await?;
    let get_owner = call_bus("GetNameOwner", &LATE)?;
    let has_owner = call_bus("NameHasOwner", &owner_name)?;
    let call = Message::method_call("/org/zbus/Busy", "Call")
        .destination(LATE)
        .build(&())?;
    let calls = [&get_owner, &has_owner, &call].map(Message::clone);
    drop(owner);

    // The observer makes its calls once the bus has released the first batch of the names. The bus
    // answers the last call at the end of the clean-up.
    let mut msgs = Vec::new();
    let msgs = spawn_local(poll_fn(move |cx| {
        while unread(&observer)? > 0 {
            if msgs.is_empty() {
                heir.send(&call_bus("ReleaseName", &LAST)?)?;
                for call in &calls {
                    observer.send(call)?;
                }
            }
            let msg = Message::from_parts(observer.read_message()?, &mut vec![])?;
            let is_last = msg.message_type() == message::Type::Error;
            msgs.push(msg);
            if is_last {
                return Poll::Ready(anyhow::Ok(mem::take(&mut msgs)));
            }
        }
        cx.waker().wake_by_ref();

        Poll::Pending
    }))
    .await
    .unwrap()?;

    let position_of_reply = |call: &Message| {
        let serial = Some(call.primary_header().serial_num());

        msgs.iter()
            .position(|msg| msg.header().reply_serial() == serial)
            .expect("no reply")
    };
    let owner_name = owner_name.as_str();
    let heir_name = heir_name.as_str();
    let reply = position_of_reply(&get_owner);
    assert_eq!(msgs[reply].body().deserialize::<&str>()?, owner_name);
    let reply = position_of_reply(&has_owner);
    assert!(msgs[reply].body().deserialize::<bool>()?);
    let error = msgs[position_of_reply(&call)].header();
    assert_eq!(
        error.error_name().map(|name| name.as_str()),
        Some("org.freedesktop.DBus.Error.NoReply")
    );

    let mut changes = Vec::new();
    for msg in &msgs {
        if msg.message_type() == message::Type::Signal {
            changes.push(msg.body().deserialize::<(String, String, String)>()?);
        }
    }
    let owners_of = |name| {
        changes
            .iter()
            .filter(|(changed, ..)| changed == name)
            .map(|(_, old, new)| (old.as_str(), new.as_str()))
            .collect::<Vec<_>>()
    };
    assert_eq!(owners_of(LATE), [(owner_name, heir_name)]);
    assert_eq!(owners_of(LAST), [(heir_name, owner_name), (owner_name, "")]);
    assert_eq!(owners_of(owner_name), [(owner_name, "")]);
    // The client itself goes last.
    assert_eq!(
        changes.last().map(|(name, ..)| name.as_str()),
        Some(owner_name)
    );

    Ok(())
}

async fn others_have_their_turn_as_a_client_with_many_calls_goes_(
    address: String,
) -> anyhow::Result<()> {
    let path = path_of(&address);
    let (caller, callee) = unblock(move || caller_and_callee(&path)).await?;
    drop(callee);

    expect_batches(caller, MAX_BATCH).await
}

async fn others_have_their_turn_as_a_client_with_many_calls_becomes_a_monitor_(
    address: String,
) -> anyhow::Result<()> {
    let path = path_of(&address);
    let (caller, callee) = unblock(move || caller_and_callee(&path)).await?;
    // The monitor gets no copies of the errors that the bus sends to the caller.
    let become_monitor = become_monitor(&["type='signal'".to_owned()])?;
    callee.send(&become_monitor)?;

    expect_batches(caller, MAX_BATCH).await?;
    // The caller gets the same errors if the bus disconnects the callee. So check that the callee
    // became a monitor.
    unblock(move || callee.ensure_replied(&become_monitor)).await
}

/// A client, and [`NUM_OTHERS`] others, each with its unique name.
async fn client_and_others(address: &str) -> anyhow::Result<(NamedClient, Vec<NamedClient>)> {
    let path = path_of(address);
    unblock(move || {
        let others: anyhow::Result<_> = (0..NUM_OTHERS).map(|_| connect(&path)).collect();

        Ok((connect(&path)?, others?))
    })
    .await
}

/// A client that owns [`NUM_EXPECTED`] names, and a client that the bus tells of each change of
/// the owners of such names.
fn owner_and_observer(path: &Path) -> anyhow::Result<(NamedClient, RawClient)> {
    let owner = connect(path)?;
    for i in 0..NUM_EXPECTED {
        request_name(&owner.0, &format!("org.zbus.Busy{i}"))?;
    }
    let (observer, _) = connect(path)?;
    // This leaves out the signals of the unique names of the clients.
    subscribe(&observer, "arg0namespace='org.zbus'")?;

    Ok((owner, observer))
}

/// A client, and another one that has yet to answer [`NUM_EXPECTED`] calls of the first.
fn caller_and_callee(path: &Path) -> anyhow::Result<(RawClient, RawClient)> {
    let (caller, _) = connect(path)?;
    let (callee, callee_name) = connect(path)?;
    for _ in 0..NUM_EXPECTED {
        let call = Message::method_call("/org/zbus/Busy", "Call")
            .destination(&callee_name)
            .build(&())?;
        caller.send(&call)?;
        callee.read_message()?;
    }

    Ok((caller, callee))
}

/// Have `client` send `msg` [`NUM_MESSAGES`] times, as fast as the bus takes them.
fn keep_busy(client: RawClient, msg: &Message) -> Arc<RawClient> {
    let client = Arc::new(client);
    let messages = msg.data().repeat(NUM_MESSAGES);
    let sender = client.clone();
    // They don't fit in the socket. The test may disconnect the client before all of them are sent.
    thread::spawn(move || sender.send_with_fds(&messages, &[]).ok());

    client
}

/// Have `client` send `msg` while `others` keep the bus busy, and check that the bus soon sends
/// something to `client` for that.
///
/// The others may get up to a quarter of [`NUM_MESSAGES`] in all meanwhile. That is far more than
/// the bus sends them in a turn of each.
async fn expect_soon(
    client: RawClient,
    msg: Message,
    others: Vec<Arc<RawClient>>,
) -> anyhow::Result<()> {
    // How many bytes the others got since `client` sent `msg`.
    let mut num_bytes_meanwhile = None;
    let num_bytes_meanwhile = poll_fn(|cx| {
        let mut num_bytes = 0;
        for other in &others {
            num_bytes += other.read_available()?.len();
        }
        if let Some(num_bytes_meanwhile) = &mut num_bytes_meanwhile {
            *num_bytes_meanwhile += num_bytes;
            if unread(&client)? > 0 {
                return Poll::Ready(anyhow::Ok(*num_bytes_meanwhile));
            }
        } else if num_bytes > 0 {
            client.send(&msg)?;
            num_bytes_meanwhile = Some(0);
        }
        cx.waker().wake_by_ref();

        Poll::Pending
    })
    .await?;
    for other in &others {
        other.disconnect()?;
    }
    // The messages that the bus sends the others are as long.
    let len = client.read_message()?.len();
    ensure!(
        num_bytes_meanwhile <= NUM_MESSAGES / 4 * len,
        "the others got {} messages meanwhile",
        num_bytes_meanwhile / len
    );

    Ok(())
}

/// Check that `client` never gets more than `max_len` messages between two turns of a task that is
/// always ready. The bus sends it [`NUM_EXPECTED`] in all.
///
/// The caller must not await anything after what has the bus send the messages. Otherwise, the bus
/// could send several batches before the task starts.
async fn expect_batches(client: RawClient, max_len: usize) -> anyhow::Result<()> {
    let mut num_received = 0;
    spawn_local(poll_fn(move |cx| {
        let mut num_in_turn = 0;
        while unread(&client)? > 0 {
            client.read_message()?;
            num_in_turn += 1;
        }
        if num_in_turn > max_len {
            return Poll::Ready(Err(anyhow!("{num_in_turn} messages in one turn")));
        }
        num_received += num_in_turn;
        if num_received >= NUM_EXPECTED {
            return Poll::Ready(Ok(()));
        }
        cx.waker().wake_by_ref();

        Poll::Pending
    }))
    .await
    .unwrap()
}

/// How many messages a client sends to keep the bus busy.
const NUM_MESSAGES: usize = 10_000;

/// How many clients keep the bus busy while another one sends a message.
const NUM_OTHERS: usize = 4;

/// How many messages the bus sends the client of [`expect_batches`]: several batches. They fit in
/// the socket of the client.
const NUM_EXPECTED: usize = 5 * MAX_BATCH;

/// How many match rules the monitor of `batch_of_costly_messages` has. The bus takes far longer to
/// match [`MAX_BATCH`] messages against all of them than a batch may take.
const NUM_RULES: usize = 32 * 1024;

/// A signal to the client `name`.
fn signal_to(name: &OwnedUniqueName) -> zbus::Result<Message> {
    Message::signal("/org/zbus/Busy", "org.zbus.Busy", "Signal")
        .destination(name)
        .build(&())
}

/// A client of the bus on `path`, and its unique name. The client has read all that the bus sent
/// it.
fn connect(path: &Path) -> anyhow::Result<NamedClient> {
    let (client, name) = RawClient::connect(path)?;
    // The `NameAcquired` signal of its unique name.
    client.read_message()?;

    Ok((client, name))
}

/// Have `client` own `name`, or queue for it.
fn request_name(client: &RawClient, name: &str) -> anyhow::Result<()> {
    let call = call_bus("RequestName", &(name, 0u32))?;
    client.send(&call)?;

    client.ensure_replied(&call)
}

/// Have the bus tell `client` of the changes of the owners of the names that `names`, a part of a
/// match rule, matches.
fn subscribe(client: &RawClient, names: &str) -> anyhow::Result<()> {
    let rule = format!("member='NameOwnerChanged',{names}");
    let call = call_bus("AddMatch", &rule)?;
    client.send(&call)?;

    client.ensure_replied(&call)
}

/// The call that makes its sender a monitor of the messages that `rules` match, or of all messages
/// if there are none.
fn become_monitor(rules: &[String]) -> zbus::Result<Message> {
    Message::method_call(PATH, "BecomeMonitor")
        .destination(BUS_NAME)
        .interface(MONITORING)
        .build(&(rules, 0u32))
}

/// A client, and its unique name.
type NamedClient = (RawClient, OwnedUniqueName);
