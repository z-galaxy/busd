use std::{collections::HashMap, sync::mpsc, time::Duration};

use anyhow::{ensure, Context};
use futures_util::StreamExt;
use ntest::timeout;
use zbus::{connection, Connection, MessageStream, OwnedVariant};
use zbus_xml::Node;
use zruntime::unblock;

use super::*;
use crate::{
    bus::Bus,
    config::Config,
    runtime,
    testing::{
        call_bus, connect, path_of, unix_address, with, with_bus, with_max_per_user, RawClient,
    },
    user::Resources,
};

/// The introspection of each object of the bus lists the interfaces that the bus serves on it, and
/// the object below it, down to the object of the bus, which has the interfaces of the bus too.
///
/// The bus answers each method that the introspection lists, and has each property that it lists,
/// of the type that it says.
#[test]
#[timeout(30000)]
fn introspection_lists_what_the_bus_answers() {
    crate::testing::block_on(with_bus(|address| async move {
        let conn = connect(&address).await?;
        let standard = [INTROSPECTABLE, PEER, PROPERTIES];
        let mut node = None;
        for (path, child) in [
            ("/", Some("org")),
            ("/org", Some("freedesktop")),
            ("/org/freedesktop", Some("DBus")),
            (PATH, None),
        ] {
            let reply = call(&conn, path, INTROSPECTABLE, "Introspect", &()).await;
            let xml: String = reply.body().deserialize()?;
            let introspected = Node::try_from(xml.as_str())?.into_owned();
            let interfaces: Vec<_> = introspected
                .interfaces()
                .iter()
                .map(|interface| interface.name().to_string())
                .collect();
            let children: Vec<_> = introspected.nodes().iter().map(Node::name).collect();
            if child.is_some() {
                ensure!(interfaces == standard, "`{path}` has {interfaces:?}");
            }
            let expected: Vec<_> = child.into_iter().map(Some).collect();
            ensure!(children == expected, "`{path}` has {children:?} below it");
            node = Some(introspected);
        }
        let node = node.context("no object introspected")?;
        let interfaces: Vec<_> = node
            .interfaces()
            .iter()
            .map(|interface| interface.name().to_string())
            .collect();
        ensure!(
            interfaces
                == [
                    BUS_NAME,
                    STATS,
                    INTROSPECTABLE,
                    MONITORING,
                    PEER,
                    PROPERTIES
                ],
            "the bus has {interfaces:?}"
        );

        // A call with no arguments gets an error at most for its missing arguments, if the method
        // takes any, or because the method fails at what it does.
        for interface in node.interfaces() {
            let interface_name = interface.name();
            for method in interface.methods() {
                let reply = call(&conn, PATH, &interface_name, &method.name(), &()).await;
                let error = error_name(&reply);
                ensure!(
                    !error.as_deref().is_some_and(|name| [
                        "org.freedesktop.DBus.Error.UnknownMethod",
                        "org.freedesktop.DBus.Error.UnknownInterface",
                        "org.freedesktop.DBus.Error.UnknownObject",
                    ]
                    .contains(&name)),
                    "`{interface_name}.{}` is unknown: {reply:?}",
                    method.name()
                );
            }
            let reply = call(&conn, PATH, &interface_name, "NoSuchMethod", &()).await;
            ensure!(
                error_name(&reply).as_deref() == Some("org.freedesktop.DBus.Error.UnknownMethod"),
                "a method that `{interface_name}` doesn't list got {reply:?}"
            );

            let reply = call(&conn, PATH, PROPERTIES, "GetAll", &interface_name).await;
            let all: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
            let mut names: Vec<_> = all.keys().map(String::as_str).collect();
            names.sort_unstable();
            let mut listed: Vec<_> = interface
                .properties()
                .map(|property| property.name().to_string())
                .collect();
            listed.sort_unstable();
            ensure!(
                names == listed,
                "`{interface_name}` has the properties {names:?}, and lists {listed:?}"
            );
            for property in interface.properties() {
                let value = &all[property.name().as_str()];
                ensure!(
                    value.value_signature() == property.ty(),
                    "`{}` is of the type `{}`, not `{}`",
                    property.name(),
                    value.value_signature(),
                    property.ty()
                );
            }
        }

        Ok(())
    }));
}

/// The bus has the two properties of the `org.freedesktop.DBus` interface, which can't be set, and
/// no others. The interfaces that it doesn't serve on an object have none there.
#[test]
#[timeout(30000)]
fn properties_of_the_bus() {
    crate::testing::block_on(with_bus(|address| async move {
        let conn = connect(&address).await?;

        let reply = call(&conn, PATH, PROPERTIES, "Get", &(BUS_NAME, "Features")).await;
        let features: Vec<String> = reply.body().deserialize::<OwnedVariant>()?.try_into()?;
        ensure!(
            features == ["HeaderFiltering"],
            "the bus has the features {features:?}"
        );
        let reply = call(&conn, PATH, PROPERTIES, "Get", &(BUS_NAME, "Interfaces")).await;
        let interfaces: Vec<String> = reply.body().deserialize::<OwnedVariant>()?.try_into()?;
        ensure!(
            interfaces == [MONITORING, STATS],
            "the bus lists {interfaces:?}"
        );

        let reply = call(&conn, PATH, PROPERTIES, "GetAll", &BUS_NAME).await;
        let all: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
        let mut names: Vec<_> = all.keys().map(String::as_str).collect();
        names.sort_unstable();
        ensure!(names == ["Features", "Interfaces"], "the bus has {names:?}");
        let reply = call(&conn, PATH, PROPERTIES, "GetAll", &MONITORING).await;
        let all: HashMap<String, OwnedVariant> = reply.body().deserialize()?;
        ensure!(all.is_empty(), "`{MONITORING}` has {all:?}");

        let empty = zbus::Variant::from(Vec::<&str>::new());
        let get = |path, body: &(&str, &str)| call_to(path, PROPERTIES, "Get").build(body);
        let set =
            |body: &(&str, &str, &zbus::Variant<'_>)| call_to(PATH, PROPERTIES, "Set").build(body);
        for (call, error) in [
            (get(PATH, &(BUS_NAME, "NoSuch"))?, "UnknownProperty"),
            (get(PATH, &(MONITORING, "Features"))?, "UnknownProperty"),
            (
                get(PATH, &("org.busd.NoSuch", "Features"))?,
                "UnknownInterface",
            ),
            (get("/", &(BUS_NAME, "Features"))?, "UnknownInterface"),
            (
                call_to("/", PROPERTIES, "GetAll").build(&BUS_NAME)?,
                "UnknownInterface",
            ),
            (
                call_to(PATH, PROPERTIES, "Get").build(&7u32)?,
                "InvalidArgs",
            ),
            (set(&(BUS_NAME, "Features", &empty))?, "UnknownProperty"),
            (
                set(&("org.busd.NoSuch", "Features", &empty))?,
                "UnknownInterface",
            ),
            (
                call_to(PATH, PROPERTIES, "Set").build(&(BUS_NAME, "Features"))?,
                "InvalidArgs",
            ),
        ] {
            let reply = answer(&conn, &call).await;
            let expected = format!("org.freedesktop.DBus.Error.{error}");
            ensure!(
                error_name(&reply).as_deref() == Some(expected.as_str()),
                "{call:?} got {reply:?}"
            );
        }

        Ok(())
    }));
}

/// `org.freedesktop.DBus.Peer` answers on any path: a ping, and the machine's ID as zbus finds it.
///
/// On a machine that has no ID, the bus answers with the error that zbus gives. macOS always has
/// one, so there the bus must answer with 32 hexadecimal digits.
#[test]
#[timeout(30000)]
fn peer_answers_on_any_path() {
    crate::testing::block_on(with_bus(|address| async move {
        let conn = connect(&address).await?;
        let expected = zbus::fdo::machine_id().map_err(|e| e.name().to_string());

        for path in [PATH, "/", "/org/busd/NoSuch"] {
            let reply = call(&conn, path, PEER, "Ping", &()).await;
            ensure!(
                error_name(&reply).is_none(),
                "a ping on `{path}` got {reply:?}"
            );
            let reply = call(&conn, path, PEER, "GetMachineId", &()).await;
            let id = match error_name(&reply) {
                Some(error) => Err(error),
                None => Ok(reply.body().deserialize::<String>()?),
            };
            if cfg!(target_os = "macos") {
                let is_id = id
                    .as_ref()
                    .is_ok_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
                ensure!(is_id, "the ID of the machine on `{path}` is {id:?}");
            } else {
                ensure!(
                    id == expected,
                    "the ID of the machine on `{path}` is {id:?}, where zbus finds {expected:?}"
                );
            }
        }

        Ok(())
    }));
}

/// The bus answers `Hello` before it sends `NameAcquired` for the peer's unique name, so that the
/// peer has its name by then.
///
/// It sends `NameAcquired` for a name that a peer asks for before the reply to `RequestName`. Both
/// orders are those of dbus-broker.
#[test]
#[timeout(30000)]
fn order_of_the_replies_and_the_signals_of_names() {
    crate::testing::block_on(with_bus(|address| async move {
        // A connection that says `Hello` itself.
        let conn = connection::Builder::address(address.as_str())
            .p2p()
            .build()
            .await?;
        let mut messages = MessageStream::from(&conn);
        let hello = call_bus("Hello", &())?;
        conn.send(&hello).await?;
        let reply = messages.next().await.context("the stream ended")??;
        ensure!(
            reply.header().reply_serial() == Some(hello.primary_header().serial_num()),
            "the bus sent {reply:?} first"
        );
        let unique_name: String = reply.body().deserialize()?;
        let acquired = messages.next().await.context("the stream ended")??;
        ensure!(
            acquired
                .header()
                .member()
                .is_some_and(|member| member == "NameAcquired")
                && acquired.body().deserialize::<String>()? == unique_name,
            "the bus sent {acquired:?} after the reply"
        );

        let request = call_bus("RequestName", &("org.busd.Ordered", 0u32))?;
        conn.send(&request).await?;
        let acquired = messages.next().await.context("the stream ended")??;
        ensure!(
            acquired
                .header()
                .member()
                .is_some_and(|member| member == "NameAcquired")
                && acquired.body().deserialize::<&str>()? == "org.busd.Ordered",
            "the bus sent {acquired:?} first"
        );
        let reply = messages.next().await.context("the stream ended")??;
        ensure!(
            reply.header().reply_serial() == Some(request.primary_header().serial_num()),
            "the bus sent {reply:?} after `NameAcquired`"
        );

        Ok(())
    }));
}

/// Calls and directed signals to a client go nowhere until the client calls `Hello`, as if nobody
/// had its name. dbus-broker does the same. So the reply to `Hello` comes before them.
#[test]
#[timeout(30000)]
fn calls_and_directed_signals_before_hello() {
    crate::testing::block_on(with_bus(|address| async move {
        let other = connect(&address).await?;
        // A connection that says `Hello` itself. The bus numbers its clients in the order that they
        // connect.
        let conn = connection::Builder::address(address.as_str())
            .p2p()
            .build()
            .await?;
        let mut messages = MessageStream::from(&conn);
        let (_, number) = other.unique_name().unwrap().rsplit_once('.').unwrap();
        let name = format!(":busd.{}", number.parse::<usize>()? + 1);

        let signal = Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
            .destination(name.as_str())
            .build(&())?;
        let call = Message::method_call("/org/busd/Test", "Call")
            .destination(name.as_str())
            .build(&())?;
        other.send(&signal).await?;
        let error = answer(&other, &call).await;
        ensure!(
            error_name(&error).as_deref() == Some("org.freedesktop.DBus.Error.ServiceUnknown"),
            "{call:?} got {error:?}"
        );
        let hello = call_bus("Hello", &())?;
        conn.send(&hello).await?;
        let reply = messages.next().await.context("the stream ended")??;
        ensure!(
            reply.header().reply_serial() == Some(hello.primary_header().serial_num()),
            "the bus sent {reply:?} first"
        );
        ensure!(
            reply.body().deserialize::<String>()? == name,
            "the client is not `{name}`: {reply:?}"
        );

        // The signal reaches the client now.
        other.send(&signal).await?;
        loop {
            let msg = messages.next().await.context("the stream ended")??;
            if msg
                .header()
                .member()
                .is_some_and(|member| *member == "Sent")
            {
                return Ok(());
            }
        }
    }));
}

/// A reload of the configuration holds back the calls to the bus that come after it, since the bus
/// answers its calls one at a time. While the bus reads the configuration on a separate thread, a
/// call of another client waits, and the bus answers it once the reload is done.
#[test]
#[timeout(30000)]
fn reload_holds_later_calls_back() {
    crate::testing::block_on(async {
        let (reload, blocked) = BlockedReload::new();
        let mut bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        bus.set_reload(reload);

        with(bus, |bus| async move {
            let reloader = connect(bus.address()).await?;
            let conn = connect(bus.address()).await?;
            let mut messages = MessageStream::from(&conn);
            let call = call_of(BUS_NAME, "GetId");
            reloader.send(&call_of(BUS_NAME, "ReloadConfig")).await?;
            let reload = blocked.started().await;
            conn.send(&call).await?;
            let runtime = runtime::local()?;
            let early = runtime
                .timeout(QUIET, next_reply(&mut messages, &call))
                .await;
            ensure!(
                early.is_err(),
                "the bus answered during the reload: {early:?}"
            );

            reload.let_go().await;
            let reply = next_reply(&mut messages, &call).await?;
            ensure!(error_name(&reply).is_none(), "{call:?} got {reply:?}");

            Ok(())
        })
        .await;
    });
}

/// The bus answers a client's call before it takes the client's next message, even if it is at the
/// call of another client first. So a client that adds a match rule gets the signals that its next
/// messages cause.
#[test]
#[timeout(30000)]
fn call_and_then_a_message_that_builds_on_it() {
    crate::testing::block_on(async {
        let (reload, blocked) = BlockedReload::new();
        let mut bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        bus.set_reload(reload);

        with(bus, |bus| async move {
            let reloader = connect(bus.address()).await?;
            let conn = connect(bus.address()).await?;
            let mut messages = MessageStream::from(&conn);
            let rule = "type='signal',interface='org.busd.Test'";
            let add_match = call_to(PATH, BUS_NAME, "AddMatch").build(&rule)?;
            let signal = Message::signal("/org/busd/Test", "org.busd.Test", "Sent").build(&())?;
            let last = call_of(BUS_NAME, "GetId");
            // The bus is at this call until the test lets the reload go.
            reloader.send(&call_of(BUS_NAME, "ReloadConfig")).await?;
            let reload = blocked.started().await;
            for msg in [&add_match, &signal, &last] {
                conn.send(msg).await?;
            }
            // The time for the bus to take the messages, if it does.
            runtime::local()?.sleep(QUIET).await;
            reload.let_go().await;

            let first = add_match.primary_header().serial_num();
            let last = last.primary_header().serial_num();
            let mut got = Vec::new();
            loop {
                let msg = messages.next().await.context("the stream ended")??;
                let header = msg.header();
                match header.reply_serial() {
                    // See `next_reply`.
                    Some(replied) if replied < first => (),
                    Some(replied) if replied == last => break,
                    Some(_) => got.push("reply"),
                    None if header.member().is_some_and(|member| *member == "Sent") => {
                        got.push("signal")
                    }
                    None => (),
                }
            }
            ensure!(
                got == ["reply", "signal"],
                "the client got {got:?} instead of the reply and then its signal"
            );

            Ok(())
        })
        .await;
    });
}

/// A call that waits for the bus counts for the user of its caller. The bus refuses the calls of
/// the user's other clients beyond the maximum, even while it is at another call. It takes calls of
/// the user again once it took up those that waited.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn waiting_calls_beyond_the_maximum() {
    // The bus takes this call up, and none of the calls after it until the gate opens.
    let gated = call_to(hook::GATED_PATH, hook::GATED_INTERFACE, "Pass")
        .build(&0u32)
        .unwrap();
    let [waiting, refused, last] = [(); 3].map(|_| long_ping());
    let room = Resources::of(&waiting, &waiting.header());
    // The room for three connections and a call.
    let mut max = room;
    for _ in 0..3 {
        max += crate::connection::Connection::RESOURCES;
    }
    // The room for an error, but not for another call.
    max += Resources::message(1000, 0);

    crate::testing::block_on(with_max_per_user(max, |bus| async move {
        let [first, second, third] = [
            bus.connect().await?,
            bus.connect().await?,
            bus.connect().await?,
        ];
        let mut messages = MessageStream::from(&second);
        let name = second.unique_name().unwrap();
        let user = bus.peers().routing().peer(name.as_str())?.user().clone();
        let gate = &bus.peers().hook().gate;
        first.send(&gated).await?;
        gate.reached().await;

        second.send(&waiting).await?;
        while user.shortage(room) == Resources::default() {
            zruntime::yield_now().await;
        }
        let error = answer(&third, &refused).await;
        ensure!(
            error_name(&error).as_deref() == Some("org.freedesktop.DBus.Error.LimitsExceeded"),
            "{refused:?} got {error:?}"
        );
        gate.open();
        let reply = next_reply(&mut messages, &waiting).await?;
        ensure!(error_name(&reply).is_none(), "{waiting:?} got {reply:?}");
        let reply = answer(&third, &last).await;
        ensure!(error_name(&reply).is_none(), "{last:?} got {reply:?}");

        Ok(())
    }));
}

/// If the bus refuses a call for want of room, the error still has the room that is left. The bus
/// sends it before the caller's next call takes that room.
#[test]
#[timeout(30000)]
fn refused_call_and_then_one_that_fits() {
    const ROOM: usize = 2048;
    // The first call doesn't fit in the room. The second one does, but it leaves no room for an
    // error.
    let calls = [ROOM, 1200].map(ping);
    let mut max = crate::connection::Connection::RESOURCES;
    max.num_bytes += ROOM;

    crate::testing::block_on(with_max_per_user(max, |bus| async move {
        let path = path_of(bus.address());
        let (refused, answered) = unblock(move || {
            let (client, _) = RawClient::connect(&path)?;
            // The `NameAcquired` signal of its unique name.
            client.read_message()?;
            // The client sends both calls in one write, so the bus gets them at once.
            let calls = calls.each_ref().map(|call| call.data().bytes());
            client.send_with_fds(&calls.concat(), &[])?;
            let next = || Message::from_parts(client.read_message()?, &mut vec![]);

            anyhow::Ok((next()?, next()?))
        })
        .await?;
        ensure!(
            error_name(&refused).as_deref() == Some("org.freedesktop.DBus.Error.LimitsExceeded"),
            "the first call got {refused:?}"
        );
        ensure!(
            error_name(&answered).is_none(),
            "the second call got {answered:?}"
        );

        Ok(())
    }));
}

/// The answer to a call to the bus has the room that the call took up while it waited.
#[test]
#[timeout(30000)]
fn answer_in_the_room_of_its_call() {
    let call = long_ping();
    let mut max = crate::connection::Connection::RESOURCES;
    max += Resources::of(&call, &call.header());
    // The bus adds the sender to the call.
    max.num_bytes += 100;

    crate::testing::block_on(with_max_per_user(max, |bus| async move {
        let caller = bus.connect().await?;
        let reply = answer(&caller, &call).await;
        ensure!(error_name(&reply).is_none(), "{call:?} got {reply:?}");

        Ok(())
    }));
}

/// A call that expects no reply gets none, even when the bus has an error for it. The bus still
/// does what the call asks for, and sends the signals that the call makes it send.
#[test]
#[timeout(30000)]
fn calls_that_expect_no_reply_get_none() {
    crate::testing::block_on(with_bus(|address| async move {
        let conn = connect(&address).await?;
        let mut messages = MessageStream::from(&conn);
        let quiet =
            |path, member| call_to(path, BUS_NAME, member).with_flags(Flags::NO_REPLY_EXPECTED);
        let calls = [
            quiet("/org/busd/NoSuch", "GetId").build(&())?,
            quiet(PATH, "RequestName").build(&("org.busd.Quiet", 0u32))?,
            quiet(PATH, "NoSuchMethod").build(&())?,
        ];
        for call in &calls {
            conn.send(call).await?;
        }
        let last = call_of(BUS_NAME, "GetId");
        conn.send(&last).await?;
        let first = calls[0].primary_header().serial_num();
        let mut acquired = false;
        loop {
            let msg = messages.next().await.context("the stream ended")??;
            let header = msg.header();
            if msg.message_type() == message::Type::Signal {
                acquired |= header
                    .member()
                    .is_some_and(|member| member == "NameAcquired")
                    && msg.body().deserialize::<&str>()? == "org.busd.Quiet";

                continue;
            }
            // Not the reply to the `Hello` that the client sent as it connected. That reply may
            // still come out of the stream: see `next_reply`.
            if header.reply_serial().is_some_and(|replied| replied < first) {
                continue;
            }
            ensure!(
                header.reply_serial() == Some(last.primary_header().serial_num()),
                "a call that expects no reply got {msg:?}"
            );
            break;
        }
        ensure!(
            acquired,
            "the bus didn't give the name of a call without reply"
        );

        Ok(())
    }));
}

/// A call to an object, an interface or a method that the bus doesn't have gets the error that says
/// which. A call without an interface gets `Failed`, and a call with the wrong arguments gets
/// `InvalidArgs`. Each error comes from the bus.
#[test]
#[timeout(30000)]
fn calls_of_what_the_bus_has_not() {
    crate::testing::block_on(with_bus(|address| async move {
        let conn = connect(&address).await?;
        for (path, interface, member, error) in [
            ("/org/busd/NoSuch", Some(BUS_NAME), "GetId", "UnknownObject"),
            (
                "/org/freedesktop/DBus/NoSuch",
                Some(INTROSPECTABLE),
                "Introspect",
                "UnknownObject",
            ),
            ("/", Some(BUS_NAME), "GetId", "UnknownInterface"),
            (
                "/org",
                Some(MONITORING),
                "BecomeMonitor",
                "UnknownInterface",
            ),
            (PATH, Some("org.busd.NoSuch"), "GetId", "UnknownInterface"),
            (PATH, Some(BUS_NAME), "NoSuchMethod", "UnknownMethod"),
            (PATH, None, "GetId", "Failed"),
            (PATH, Some(BUS_NAME), "RequestName", "InvalidArgs"),
            (
                PATH,
                Some(BUS_NAME),
                "UpdateActivationEnvironment",
                "InvalidArgs",
            ),
            (PATH, Some(MONITORING), "BecomeMonitor", "InvalidArgs"),
        ] {
            let builder = Message::method_call(path, member).destination(BUS_NAME);
            let builder = match interface {
                Some(interface) => builder.interface(interface),
                None => builder,
            };
            let reply = answer(&conn, &builder.build(&())?).await;
            let expected = format!("org.freedesktop.DBus.Error.{error}");
            ensure!(
                error_name(&reply).as_deref() == Some(expected.as_str()),
                "`{member}` of {interface:?} on `{path}` got {reply:?}"
            );
            ensure!(
                reply
                    .header()
                    .sender()
                    .is_some_and(|sender| sender == BUS_NAME),
                "the error comes from {:?}",
                reply.header().sender()
            );
        }

        Ok(())
    }));
}

/// The reload of [`BlockedReload::new`], yet to start.
pub(crate) struct BlockedReload {
    start: mpsc::Receiver<()>,
    let_go: mpsc::SyncSender<()>,
}

impl BlockedReload {
    /// A reload of the configuration that waits on its thread until it is let go of, through the
    /// returned [`BlockedReload`], and then reads a configuration without any policy.
    pub(crate) fn new() -> (impl FnMut() -> anyhow::Result<Config> + Send, Self) {
        let (started, start) = mpsc::sync_channel(1);
        let (let_go, waiting) = mpsc::sync_channel(0);
        let reload = move || {
            started.send(()).unwrap();
            waiting.recv().unwrap();

            Ok(Config::default())
        };

        (reload, Self { start, let_go })
    }

    /// Wait for the reload to start.
    pub(crate) async fn started(self) -> StartedReload {
        let Self { start, let_go } = self;
        unblock(move || start.recv().unwrap()).await;

        StartedReload(let_go)
    }
}

/// The reload of [`BlockedReload::new`], which waits to be let go of.
pub(crate) struct StartedReload(mpsc::SyncSender<()>);

impl StartedReload {
    /// Let the reload go on.
    pub(crate) async fn let_go(self) {
        let Self(let_go) = self;
        unblock(move || let_go.send(()).unwrap()).await;
    }
}

/// A call to the bus of `member` of `interface` on its object, without arguments.
fn call_of(interface: &str, member: &str) -> Message {
    call_to(PATH, interface, member).build(&()).unwrap()
}

/// The answer of the bus to the call of `member` of `interface` on `path` with `body`, which
/// `conn` makes: its reply, or its error.
async fn call<B>(conn: &Connection, path: &str, interface: &str, member: &str, body: &B) -> Message
where
    B: Serialize + DynamicType,
{
    answer(conn, &call_to(path, interface, member).build(body).unwrap()).await
}

/// A call of `Ping` with a long argument.
///
/// The message is no longer than 4 KiB, so the bus doesn't count it while it reads it.
fn long_ping() -> Message {
    ping(3000)
}

/// A call of `Ping` with an argument of `len` bytes, which the bus doesn't look at.
fn ping(len: usize) -> Message {
    let argument = "a".repeat(len);

    call_to(PATH, PEER, "Ping").build(&argument).unwrap()
}

/// The builder of a call to the bus of `member` of `interface` on `path`.
fn call_to<'a>(path: &'a str, interface: &'a str, member: &'a str) -> message::Builder<'a> {
    Message::method_call(path, member)
        .destination(BUS_NAME)
        .interface(interface)
}

/// The answer of the bus to `call`, which `conn` makes: its reply, or its error.
async fn answer(conn: &Connection, call: &Message) -> Message {
    let mut messages = MessageStream::from(conn);
    conn.send(call).await.unwrap();
    let serial = call.primary_header().serial_num();
    loop {
        let msg = messages.next().await.unwrap().unwrap();
        if msg.header().reply_serial() == Some(serial) {
            return msg;
        }
    }
}

/// The next reply or error that comes out of `messages`, skipping the signals and the replies to
/// the calls made before `first`.
///
/// A stream made after a call returned can still yield the reply to that call, such as the reply to
/// the `Hello` that the client sent as it connected. zbus hands a reply to its caller before it
/// hands it to the streams. When the connection reads its socket on another thread, the caller can
/// go on and make the stream in between. zbus numbers the messages of a process in the order that
/// they are built, so such a reply answers a lower serial than `first` has.
async fn next_reply(messages: &mut MessageStream, first: &Message) -> anyhow::Result<Message> {
    let first = first.primary_header().serial_num();
    loop {
        let msg = messages.next().await.context("the stream ended")??;
        let earlier = msg
            .header()
            .reply_serial()
            .is_some_and(|replied| replied < first);
        if msg.message_type() != message::Type::Signal && !earlier {
            return Ok(msg);
        }
    }
}

/// The name of the error that `answer` is, if it is one.
fn error_name(answer: &Message) -> Option<String> {
    answer.header().error_name().map(|name| name.to_string())
}

/// How long a test waits to see that nothing comes.
const QUIET: Duration = Duration::from_millis(200);
