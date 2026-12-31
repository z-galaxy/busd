use std::{fs::File, pin::pin, sync::Arc};

use anyhow::{ensure, Context};
use futures_util::FutureExt;
use ntest::timeout;
use zbus::{
    message::Flags,
    names::{BusName, OwnedUniqueName},
    wire::Fd,
};
use zruntime::unblock;

use super::*;
use crate::{
    bus::Bus,
    peers::MAX_BATCH,
    testing::{
        call_bus, drop_privileges, in_own_process, path_of, unix_address, with, with_bus,
        FdsRefused, RawClient,
    },
};

/// If Linux refuses the file descriptors of a call, or those of its reply, the caller gets an error
/// in place of the reply. It gets one too if the reply goes to a well-known name of the caller. It
/// can use the serial of the call again. The caller and the callee stay connected, and get the
/// messages after that one.
#[test]
#[timeout(30000)]
fn caller_gets_an_error() {
    if !in_own_process(module_path!(), "caller_gets_an_error") {
        return;
    }
    // The bus removes its socket at the end, which takes the user that created it.
    drop_privileges();
    crate::testing::block_on(with_bus(|address| async move {
        let (caller, caller_name) = connect(&address).await?;
        let (callee, callee_name) = connect(&address).await?;
        caller.send(&call_bus("RequestName", &(NAME, 0u32))?)?;
        next(&caller).await?;
        let null = File::open("/dev/null")?;
        let call = |member| {
            Message::method_call("/org/busd/Test", member)
                .sender(&caller_name)
                .destination(&callee_name)
                .serial(SERIAL)
                .build(&Fd::from(&null))
        };

        // The bus runs on this thread, so it only gets to the call once Linux refuses FDs.
        caller.send(&call("First")?)?;
        {
            let _refused = FdsRefused::new();
            ensure_error(&next(&caller).await?, SERIAL)?;
        }
        let second = call("Second")?;
        caller.send(&second)?;
        let received = next(&callee).await?;
        let member = received.header().member().map(ToString::to_string);
        ensure!(member.as_deref() == Some("Second"), "got {received:?}");
        ensure!(received.data().fds().len() == 1, "got {received:?}");

        let reply_to = |name: &str| {
            Message::method_return(&second.header())
                .destination(BusName::try_from(name)?)
                .build(&Fd::from(&null))
        };
        for name in [&caller_name, NAME] {
            callee.send(&reply_to(name)?)?;
            {
                let _refused = FdsRefused::new();
                ensure_error(&next(&caller).await?, SERIAL)?;
            }
            caller.send(&call("Next")?)?;
            next(&callee).await?;
        }
        callee.send(&reply_to(&caller_name)?)?;
        let received = next(&caller).await?;
        ensure!(
            received.message_type() == Type::MethodReturn && received.data().fds().len() == 1,
            "got {received:?}"
        );

        Ok(())
    }));
}

/// If Linux refuses the file descriptors of a reply, the caller gets the error in the place of the
/// reply, before the replies that come later. It gets the error once, even if it becomes a monitor
/// with its next call. The other monitor gets the error to the caller too, and none for its own
/// copy of the reply.
#[test]
#[timeout(30000)]
fn error_in_the_place_of_the_reply() {
    if !in_own_process(module_path!(), "error_in_the_place_of_the_reply") {
        return;
    }
    drop_privileges();
    crate::testing::block_on(with_bus(|address| async move {
        let become_monitor = become_monitor()?;
        let (monitor, _) = connect(&address).await?;
        monitor.send(&become_monitor)?;
        next(&monitor).await?;

        let get_id = call_bus("GetId", &())?;
        for becomes_monitor in [false, true] {
            let (caller, name) = connect(&address).await?;
            let credentials = call_bus("GetConnectionCredentials", &name)?;
            caller.send(&credentials)?;
            if next(&caller).await?.data().fds().is_empty() {
                // Linux before 6.5 has no file descriptor for the bus to put in this reply.
                return Ok(());
            }

            let _refused = FdsRefused::new();
            let last = if becomes_monitor {
                &become_monitor
            } else {
                &get_id
            };
            // The caller sends both calls in one write.
            let calls = [&credentials, last].map(|call| call.data().bytes());
            caller.send_with_fds(&calls.concat(), &[])?;
            ensure_error(&next(&caller).await?, serial(&credentials))?;
            let reply = next(&caller).await?;
            ensure!(
                reply.message_type() == Type::MethodReturn
                    && reply.header().reply_serial() == Some(serial(last)),
                "got {reply:?}"
            );
            let error = loop {
                let msg = next(&monitor).await?;
                if msg.message_type() == Type::Error {
                    break msg;
                }
            };
            ensure_error(&error, serial(&credentials))?;
            ensure!(
                error.header().destination() == Some(&BusName::from(name)),
                "got {error:?}"
            );

            // The monitors get this call after everything about the calls before it.
            let (other, _) = connect(&address).await?;
            let call = call_bus("GetId", &())?;
            other.send(&call)?;
            ensure_no_error_before(&monitor, &call).await?;
            if becomes_monitor {
                ensure_no_error_before(&caller, &call).await?;
            }
        }

        Ok(())
    }));
}

/// A caller that is a peer no more still gets the error in place of a reply that the bus queued for
/// it before. That is so if it became a monitor, and if it shut its writes down. Its other calls
/// ended then. So it gets no error for a reply that comes later.
#[test]
#[timeout(30000)]
fn caller_that_is_a_peer_no_more() {
    if !in_own_process(module_path!(), "caller_that_is_a_peer_no_more") {
        return;
    }
    drop_privileges();
    for becomes_monitor in [true, false] {
        crate::testing::block_on(with_bus(|address| {
            caller_that_is_a_peer_no_more_(address, becomes_monitor)
        }));
    }
}

async fn caller_that_is_a_peer_no_more_(
    address: String,
    becomes_monitor: bool,
) -> anyhow::Result<()> {
    let (caller, caller_name) = connect(&address).await?;
    let (callee, callee_name) = connect(&address).await?;
    caller.send(&call_bus("RequestName", &(NAME, 0u32))?)?;
    next(&caller).await?;
    let call = || {
        Message::method_call("/org/busd/Test", "Call")
            .sender(&caller_name)
            .destination(&callee_name)
            .build(&())
    };
    let (first, last) = (call()?, call()?);
    for call in [&first, &last] {
        caller.send(call)?;
        next(&callee).await?;
    }

    let null = File::open("/dev/null")?;
    let reply_to = |call: &Message, name: &str| {
        Message::method_return(&call.header())
            .destination(BusName::try_from(name)?)
            .build(&Fd::from(&null))
    };
    // The bus writes the first reply only once the caller has read this signal.
    let signal = Message::signal("/org/busd/Test", "org.busd.Test", "Signal")
        .destination(&caller_name)
        .build(&Fd::from(&null))?;
    callee.send(&signal)?;
    callee.send(&reply_to(&first, NAME)?)?;
    let has_owner = call_bus("NameHasOwner", &NAME)?;
    callee.send(&has_owner)?;
    next(&callee).await?;
    let become_monitor = become_monitor()?;
    if becomes_monitor {
        caller.send(&become_monitor)?;
    } else {
        caller.shut_writes_down()?;
    }
    // The caller has no well-known names once it is a peer no more.
    loop {
        callee.send(&has_owner)?;
        if !next(&callee).await?.body().deserialize()? {
            break;
        }
    }
    callee.send(&reply_to(&last, &caller_name)?)?;
    let get_id = call_bus("GetId", &())?;
    callee.send(&get_id)?;

    let _refused = FdsRefused::new();
    ensure_error(&next(&caller).await?, serial(&first))?;
    if becomes_monitor {
        let reply = next(&caller).await?;
        ensure!(
            reply.header().reply_serial() == Some(serial(&become_monitor)),
            "got {reply:?}"
        );
        ensure_no_error_before(&caller, &get_id).await?;
    } else {
        let next = next(&caller).await;
        ensure!(next.is_err(), "got {next:?}");
    }

    Ok(())
}

/// A call leaves its caller waiting if it doesn't get to its callee, and so does a reply that
/// doesn't get to the caller. No other message leaves anyone waiting: neither a signal, nor a call
/// that expects no reply. Such a call may have the serial of one that does.
#[test]
#[timeout(30000)]
fn messages_that_leave_a_caller_waiting() {
    crate::testing::block_on(async {
        let bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        with(bus, |bus| async move {
            // The bus numbers its clients from 1 on.
            let (caller, callee) = (bus.connect().await?, bus.connect().await?);
            let caller_name = caller.unique_name().context("no name")?;
            let callee_name = callee.unique_name().context("no name")?;
            let call = || {
                Message::method_call("/org/busd/Test", "Call")
                    .sender(caller_name)
                    .destination(callee_name)
                    .serial(SERIAL)
            };
            let signal = Message::signal("/org/busd/Test", "org.busd.Test", "Signal")
                .sender(caller_name)
                .destination(callee_name)
                .serial(SERIAL)
                .reply_serial(Some(SERIAL))
                .build(&())?;
            let quiet = call().with_flags(Flags::NO_REPLY_EXPECTED).build(&())?;
            let call = call().build(&())?;
            let reply = Message::method_return(&call.header()).build(&())?;

            let mut routing = bus.peers().routing_mut();
            {
                let Routing {
                    peers,
                    pending_calls,
                    ..
                } = &mut *routing;
                let (caller, callee) = (&peers[caller_name], &peers[callee_name]);
                pending_calls.add(caller, callee, SERIAL).unwrap();
            }
            for msg in [&signal, &quiet, &reply] {
                assert_eq!(routing.take_unanswered(2, msg), None, "{msg:?}");
            }
            assert_eq!(routing.take_unanswered(2, &call), Some((1, SERIAL)));
            let again = routing.take_unanswered(2, &call);
            assert_eq!(again, None, "the bus kept the record");

            for (msg, serial) in [(&call, None), (&signal, None), (&reply, Some(SERIAL))] {
                assert_eq!(answered(msg), serial, "{msg:?}");
            }

            Ok(())
        })
        .await;
    });
}

/// When a client goes, the bus answers the calls that wait on it, a few at a time. A call that it
/// answers for another reason meanwhile gets no second answer.
#[test]
#[timeout(30000)]
fn call_to_a_client_that_goes() {
    crate::testing::block_on(async {
        let bus = Bus::for_address(Some(&unix_address())).await.unwrap();
        with(bus, |bus| async move {
            // The bus numbers its clients from 1 on.
            let (caller, caller_name) = connect(bus.address()).await?;
            let (_callee, callee_name) = connect(bus.address()).await?;
            let calls = (0..2 * MAX_BATCH)
                .map(|_| {
                    Message::method_call("/org/busd/Test", "Call")
                        .sender(&caller_name)
                        .destination(&callee_name)
                        .build(&())
                })
                .collect::<zbus::Result<Vec<_>>>()?;
            {
                let Routing {
                    peers,
                    pending_calls,
                    ..
                } = &mut *bus.peers().routing_mut();
                let (caller, callee) = (&peers[&caller_name], &peers[&callee_name]);
                for call in &calls {
                    pending_calls.add(caller, callee, serial(call)).unwrap();
                }
            }

            let mut ending = pin!(bus.peers().clone().end_calls_of(2));
            // The bus has its first break after some of the calls.
            ensure!(ending.as_mut().now_or_never().is_none(), "no break");
            let unanswered = {
                let mut routing = bus.peers().routing_mut();
                let mut calls = calls.iter();

                calls.find_map(|call| routing.take_unanswered(2, call))
            };
            let (_, unanswered) = unanswered.context("the bus answered all calls at once")?;
            ending.await;

            let get_id = call_bus("GetId", &())?;
            caller.send(&get_id)?;
            for _ in 1..calls.len() {
                let error = next(&caller).await?;
                let answered = error.header().reply_serial();
                ensure!(answered != Some(unanswered), "got {error:?}");
            }
            let reply = next(&caller).await?;
            let answered = reply.header().reply_serial();
            ensure!(answered == Some(serial(&get_id)), "got {reply:?}");

            Ok(())
        })
        .await;
    });
}

/// A client of the bus of `address`, and its unique name.
async fn connect(address: &str) -> anyhow::Result<(Arc<RawClient>, OwnedUniqueName)> {
    let path = path_of(address);
    let (client, name) = unblock(move || RawClient::connect(&path)).await?;

    Ok((Arc::new(client), name))
}

/// Fails unless `msg` is the error of the bus in place of the reply to the call with `serial`.
fn ensure_error(msg: &Message, serial: NonZeroU32) -> anyhow::Result<()> {
    let header = msg.header();
    let name = header.error_name().map(|name| name.as_str());
    let sender = header.sender().map(|name| name.as_str());
    ensure!(
        name == Some("org.freedesktop.DBus.Error.LimitsExceeded")
            && sender == Some(fdo::BUS_NAME)
            && header.reply_serial() == Some(serial),
        "got {msg:?}"
    );

    Ok(())
}

/// Fails if `monitor` gets an error before `call`.
async fn ensure_no_error_before(monitor: &Arc<RawClient>, call: &Message) -> anyhow::Result<()> {
    loop {
        let msg = next(monitor).await?;
        ensure!(msg.message_type() != Type::Error, "got {msg:?}");
        if serial(&msg) == serial(call) {
            return Ok(());
        }
    }
}

/// The next message for `client` that isn't a signal.
async fn next(client: &Arc<RawClient>) -> anyhow::Result<Message> {
    let client = client.clone();

    unblock(move || loop {
        let (bytes, mut fds) = client.read_message_with_fds()?;
        let msg = Message::from_parts(bytes, &mut fds)?;
        if msg.message_type() != Type::Signal {
            return Ok(msg);
        }
    })
    .await
}

/// The call to the bus that turns its caller into a monitor of all messages.
fn become_monitor() -> zbus::Result<Message> {
    Message::method_call(fdo::PATH, "BecomeMonitor")
        .destination(fdo::BUS_NAME)
        .interface(fdo::MONITORING)
        .build(&(Vec::<&str>::new(), 0u32))
}

fn serial(call: &Message) -> NonZeroU32 {
    call.primary_header().serial_num()
}

/// The well-known name of the caller.
const NAME: &str = "org.busd.Test.Caller";
/// The serial of the calls that wait for replies.
const SERIAL: NonZeroU32 = NonZeroU32::new(7).unwrap();
