//! The bus itself, as its clients see it: the D-Bus API that it serves, under its name,
//! `org.freedesktop.DBus`.
//!
//! One task answers the calls to the bus, one at a time, in the order that they come in, as the
//! reference implementation of D-Bus and dbus-broker do. The task of each client queues the
//! client's calls to the bus as it forwards the client's messages. It waits for the answer to each
//! before it takes the client's next message. So the bus handles the messages of a client in the
//! order that the client sent them. A client that adds a match rule and then calls a service, for
//! example, gets the signals that its call causes. While [`QUEUED`] calls wait in the queue, a
//! client that calls the bus waits for room there first. A call counts for the user of the client
//! while it waits, in the queue or for room there. The bus's replies, errors and signals go through
//! forwarding, as a client's messages do, so that the policy has its say on them and the monitors
//! see them.
//!
//! So a method must never wait for the task of a client. Such a task can itself wait for the bus to
//! answer a call, and then the bus would wait for ever. `every_call_to_the_bus_among_calls` of the
//! tests calls each method among many other calls, to make sure.
//!
//! The bus serves the `org.freedesktop.DBus` interface, the `org.freedesktop.DBus.Monitoring` and
//! `org.freedesktop.DBus.Debug.Stats` interfaces, and the standard `Introspectable`, `Properties`
//! and `Peer` interfaces on its object, [`PATH`]. It serves the standard ones on the objects above
//! it too: `/`, `/org` and `/org/freedesktop`. `Peer` answers on any path, as the specification has
//! it. A call to any other object, or of any other interface, gets the error of an unknown object
//! or interface. A call that expects no reply gets none, not even an error. The signals that it
//! makes the bus send go out all the same.

use std::num::NonZeroUsize;

use serde::Serialize;
use zbus::{
    fdo::{Error, Result},
    message::{self, Flags, Header},
    names::{MemberName, UniqueName},
    wire::{DynamicDeserialize, DynamicType},
    DBusError, Message, ObjectPath, OwnedGuid, Type,
};
use zruntime::{mpmc, spawn_local};

use crate::{
    debug,
    peers::{Peers, WeakPeers},
    user::Charge,
    warn,
};

mod dbus;
pub(crate) use dbus::name_change_signals;
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod hook;
mod introspectable;
mod monitoring;
mod peer;
mod properties;
mod stats;

impl Peers {
    /// Answer the calls to the bus that come out of `queue`, in a separate task, until the queue is
    /// closed or the peers go.
    ///
    /// The GUID of the bus is `guid`.
    pub(crate) fn answer_calls(&self, guid: OwnedGuid, queue: mpmc::Receiver<Call>) {
        let driver = Driver {
            peers: self.downgrade(),
            guid,
            stats_serial: 0,
            connection_stats_serial: 0,
        };

        spawn_local(driver.run(queue)).detach();
    }

    /// Fails unless the peer `name`, which sent a call, is privileged, as [`Peers::privileged`] has
    /// it: dbus-broker only lets those peers call the methods that this guards, whatever the policy
    /// of the configuration says.
    fn ensure_privileged(&self, name: &UniqueName<'_>) -> Result<()> {
        match self.privileged(name) {
            Some(true) => Ok(()),
            Some(false) => Err(Error::AccessDenied(NOT_PRIVILEGED.to_string())),
            None => Err(Error::NameHasNoOwner(format!("No such peer: {name}"))),
        }
    }
}

/// The sending end of the queue of the calls to the bus, where the clients' tasks put the calls.
#[derive(Clone, Debug)]
pub(crate) struct Calls {
    queue: mpmc::Sender<Call>,
}

impl Calls {
    /// A queue of the calls to the bus: the sending end, where the clients' tasks put the calls,
    /// and the receiving end, where the bus takes them out.
    pub(crate) fn new() -> (Self, mpmc::Receiver<Call>) {
        let (sender, receiver) = mpmc::bounded(QUEUED);

        (Self { queue: sender }, receiver)
    }

    /// Have the bus answer `msg`, a method call. This waits until the bus has sent the reply and
    /// the signals that follow the reply.
    ///
    /// The call goes into the queue once there is room for it. It comes with `charge`, its charge
    /// to the user of its caller.
    pub(crate) async fn answer(&self, msg: Message, charge: Charge) {
        let (answered, answer) = mpmc::bounded(NonZeroUsize::MIN);
        let call = Call {
            msg,
            _charge: charge,
            answered,
        };
        if let Err(mpmc::SendError(call)) = self.queue.send(call).await {
            debug!("Dropping {:?}, as the bus takes no more calls", call.msg);

            return;
        }
        // This waits for the channel to close.
        let _ = answer.recv().await;
    }

    /// The number of calls that wait in the queue.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn num_queued(&self) -> usize {
        self.queue.len()
    }

    /// Take no more calls: the bus answers those that are in the queue already, and stops.
    #[cfg(target_os = "linux")]
    pub(crate) fn close(&self) {
        self.queue.close();
    }
}

/// A call to the bus, in its queue.
#[derive(Debug)]
pub(crate) struct Call {
    msg: Message,
    /// What the call takes up, charged to the user of its caller.
    _charge: Charge,
    /// The channel that closes once the bus lets go of the call. The task of the caller waits for
    /// that. Nothing goes through the channel.
    answered: mpmc::Sender<()>,
}

impl Call {
    /// The message of the call, for the bus to answer it, and the channel to let go of once the bus
    /// has.
    ///
    /// The call no longer counts for the user of its caller. So its answer has the room that the
    /// call took up.
    fn take_up(self) -> (Message, mpmc::Sender<()>) {
        (self.msg, self.answered)
    }
}

/// The task that answers the calls to the bus, one at a time, in the order that they come out of
/// the queue.
struct Driver {
    /// The peers of the bus, which the task doesn't keep: it goes once they go.
    peers: WeakPeers,
    /// The GUID of the bus.
    guid: OwnedGuid,
    /// The number of the last call of `GetStats`.
    stats_serial: u32,
    /// The number of the last call of `GetConnectionStats` that the bus answered, which counts
    /// independently of that of `GetStats`, as with the reference implementation of D-Bus.
    connection_stats_serial: u32,
}

impl Driver {
    /// Answer the calls that come out of `queue`, until it is closed and empty, or the peers go.
    async fn run(mut self, queue: mpmc::Receiver<Call>) {
        while let Ok(call) = queue.recv().await {
            let Some(peers) = self.peers.upgrade() else {
                return;
            };
            self.answer(&peers, call).await;
        }
    }

    /// Answer `call`, and send its reply and signals, in the order that the call has them.
    ///
    /// The task of the caller goes on once the bus has sent them.
    async fn answer(&mut self, peers: &Peers, call: Call) {
        let (msg, _answered) = call.take_up();
        let Some(msgs) = self.messages(peers, &msg).await else {
            return;
        };

        peers.send_from_bus(&msgs);
    }

    /// The messages that the bus sends in answer to `call`, in order.
    ///
    /// For a call that succeeds, they are the signals that come before the reply, then the reply,
    /// unless the call expects no reply, and then the signals that follow the reply. For a call
    /// that fails, they are the error alone, or nothing if the call expects no reply. There are
    /// none if even the error fails to be built.
    async fn messages(&mut self, peers: &Peers, call: &Message) -> Option<Vec<Message>> {
        #[cfg(all(test, target_os = "linux"))]
        if let Some(msgs) = self.answer_hook(peers, call).await {
            return Some(msgs);
        }
        let header = call.header();
        let answer = self.dispatch(peers, call, &header).await;
        let expects_reply = !call
            .primary_header()
            .flags()
            .contains(Flags::NO_REPLY_EXPECTED);
        match answer {
            Ok(Answer {
                before,
                reply,
                after,
            }) => {
                let reply = expects_reply.then_some(reply);

                Some(before.into_iter().chain(reply).chain(after).collect())
            }
            Err(e) if expects_reply => match error(&header, &e) {
                Ok(error) => Some(vec![error]),
                Err(e) => {
                    warn!("Failed to build the error for {call:?}: {e}");

                    None
                }
            },
            Err(_) => Some(Vec::new()),
        }
    }

    /// The bus's answer to `call`, whose header is `header`.
    ///
    /// It is the answer of the call's method, or the error of a call to an object, interface or
    /// method that the bus doesn't have. The checks are those of a zbus object server, in the same
    /// order.
    async fn dispatch(
        &mut self,
        peers: &Peers,
        call: &Message,
        header: &Header<'_>,
    ) -> Result<Answer> {
        let Some(path) = header.path() else {
            return Err(Error::Failed("Missing object path".to_string()));
        };
        let Some(interface) = header.interface() else {
            return Err(Error::Failed("Missing interface".to_string()));
        };
        let Some(member) = header.member() else {
            return Err(Error::Failed("Missing member".to_string()));
        };
        if *interface == PEER {
            return self.answer_peer(header, member);
        }
        let Some(object) = Object::at(path) else {
            return Err(Error::UnknownObject(format!("Unknown object '{path}'")));
        };

        match (interface.as_str(), object) {
            (BUS_NAME, Object::Bus) => self.answer_dbus(peers, call, header, member).await,
            (MONITORING, Object::Bus) => self.answer_monitoring(peers, call, header, member),
            (STATS, Object::Bus) => self.answer_stats(peers, call, header, member),
            (INTROSPECTABLE, _) => self.answer_introspectable(header, member, object),
            (PROPERTIES, _) => self.answer_properties(call, header, member, object),
            _ => Err(Error::UnknownInterface(format!(
                "Unknown interface '{interface}'"
            ))),
        }
    }
}

/// The messages that the bus sends in answer to a call, in this order: the signals that come before
/// its reply, the reply, and the signals that follow the reply.
struct Answer {
    before: Vec<Message>,
    reply: Message,
    after: Vec<Message>,
}

impl Answer {
    /// The answer that is the reply to the call of `header`, with `body`, alone.
    fn reply<B>(header: &Header<'_>, body: &B) -> Result<Self>
    where
        B: Serialize + DynamicType,
    {
        Ok(Self {
            before: Vec::new(),
            reply: reply(header, body)?,
            after: Vec::new(),
        })
    }
}

/// An object on which the bus serves interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Object {
    /// `/`.
    Root,
    /// `/org`.
    Org,
    /// `/org/freedesktop`.
    Freedesktop,
    /// The object of the bus, [`PATH`].
    Bus,
}

impl Object {
    /// The object at `path`, if the bus has one there.
    fn at(path: &ObjectPath<'_>) -> Option<Self> {
        match path.as_str() {
            "/" => Some(Self::Root),
            "/org" => Some(Self::Org),
            "/org/freedesktop" => Some(Self::Freedesktop),
            PATH => Some(Self::Bus),
            _ => None,
        }
    }

    /// Whether the object has `interface`: every object has the standard interfaces, and the
    /// object of the bus has the interfaces of the bus too.
    fn has(self, interface: &str) -> bool {
        [INTROSPECTABLE, PEER, PROPERTIES].contains(&interface)
            || (self == Self::Bus && [BUS_NAME, MONITORING, STATS].contains(&interface))
    }

    /// The object right below this one, if any, with the last element of its path.
    fn child(self) -> Option<(&'static str, Self)> {
        match self {
            Self::Root => Some(("org", Self::Org)),
            Self::Org => Some(("freedesktop", Self::Freedesktop)),
            Self::Freedesktop => Some(("DBus", Self::Bus)),
            Self::Bus => None,
        }
    }
}

/// The arguments of the call whose body is `body`, as a method takes them, or the bus's error for a
/// call with other arguments.
///
/// That error is `InvalidArgs`, with what is wrong with the arguments.
fn args<'b, T>(body: &'b message::Body) -> Result<T>
where
    T: DynamicDeserialize<'b>,
{
    body.deserialize()
        .map_err(|e| Error::InvalidArgs(e.to_string()))
}

/// Fails, with the error of [`args`], unless the call whose body is `body` has arguments of the
/// types of `T`.
///
/// This deserializes none of the arguments.
fn ensure_args<T>(body: &message::Body) -> Result<()>
where
    T: Type,
{
    let expected = T::SIGNATURE;
    if body.signature() != expected {
        let error =
            zbus::Error::SignatureMismatch(body.signature().clone(), format!("`{expected}`"));

        return Err(Error::InvalidArgs(error.to_string()));
    }

    Ok(())
}

/// The reply from the bus to the call of `header`, with `body`.
fn reply<B>(header: &Header<'_>, body: &B) -> Result<Message>
where
    B: Serialize + DynamicType,
{
    Message::method_return(header)
        .sender(BUS_NAME)
        .build(body)
        .map_err(failed)
}

/// The error `error` from the bus, in answer to the call of `header`.
pub(crate) fn error(header: &Header<'_>, error: &Error) -> zbus::Result<Message> {
    let builder = Message::error(header, error.name()).sender(BUS_NAME);

    match error.description() {
        Some(description) => builder.build(&description),
        None => builder.build(&()),
    }
}

/// The description of the error for a peer that is not privileged, worded (grammar included) as
/// dbus-broker words it.
const NOT_PRIVILEGED: &str =
    "The caller does not have the necessary privileged to call this method";

/// The error with which a call fails when the bus fails to build or send its answer.
fn failed(e: zbus::Error) -> Error {
    Error::Failed(e.to_string())
}

/// The error of a call of `member`, a method that the call's interface doesn't have.
fn unknown_method(member: &MemberName<'_>) -> Error {
    Error::UnknownMethod(format!("Unknown method '{member}'"))
}

/// The name of the bus, and of its interface.
pub const BUS_NAME: &str = "org.freedesktop.DBus";

/// The path of the object of the bus.
pub const PATH: &str = "/org/freedesktop/DBus";

/// The interface through which a peer becomes a monitor, on the object of the bus.
pub const MONITORING: &str = "org.freedesktop.DBus.Monitoring";

/// The interface of the statistics of the bus, on its object.
pub const STATS: &str = "org.freedesktop.DBus.Debug.Stats";

/// The standard interface that describes an object, on each object of the bus.
pub const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// The standard interface for the properties of an object's interfaces, on each object of the bus.
pub const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// The standard interface that answers on any path.
pub const PEER: &str = "org.freedesktop.DBus.Peer";

/// How many calls to the bus wait for it in its queue at most.
pub const QUEUED: NonZeroUsize = NonZeroUsize::new(32).unwrap();

#[cfg(test)]
pub(crate) mod tests;
