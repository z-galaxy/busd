use std::collections::BTreeMap;

use anyhow::Result;
use zbus::{
    message::{Flags, Header, Type},
    names::{BusName, OwnedUniqueName},
    Message,
};

use super::{
    outbox::Outbox,
    pending_calls::{self, PendingCall, PendingCalls},
    routing::PeersByName,
    serve::Served,
    Inner, Itself, Peers, Routing,
};
use crate::{
    connection, debug, fdo, match_rules,
    name_registry::NameRegistry,
    peer::{Monitor, Peer, BUS_ID},
    policy::{self, PeerPolicy},
    trace, warn,
};

impl Peers {
    /// Forward `msgs` from the peer represented by `sender`, preserving their order. The task that
    /// serves the peer keeps `sender`.
    ///
    /// The bus queues each message for each of its recipients, and then writes to them. It waits
    /// for none of them to read: see [`Connection`]. It only waits for room in the queue of the
    /// calls to the bus itself.
    ///
    /// The bus keeps what a recipient doesn't take for the user of the recipient, up to its maximum
    /// ([`User::charge`]). It does so in the same way as dbus-broker:
    ///
    /// - It keeps the calls, and the signals with a destination, on behalf of the user of `sender`.
    ///   Once that user has its share of the maximum, the bus passes no more of them on, and the
    ///   recipient stays connected.
    /// - It keeps the replies, the errors and the signals without a destination on behalf of the
    ///   user of the recipient, because the recipient asked for them. It disconnects a recipient
    ///   that it can't keep such a message for.
    ///
    /// When a call that expects a reply goes to its callee, the bus records it as a call that waits
    /// on the callee. Like dbus-broker, the bus refuses the call with an error instead in these
    /// cases:
    ///
    /// - The caller already has a call with the same serial waiting on the callee.
    /// - The caller's user already has as much of a resource of the callee's user as it may, such
    ///   as objects, one of which the bus keeps for each call that waits.
    /// - The call has file descriptors, and the callee didn't negotiate passing them. The caller
    ///   would wait for a reply that can't come otherwise.
    /// - No peer has the name that the call goes to.
    ///
    /// A reply or an error from `sender` goes on to its destination only if it answers one of the
    /// calls that wait on `sender`. As in dbus-broker, the bus doesn't record the calls to the bus
    /// itself: it answers them itself, so it refuses none of them, and its own replies go on
    /// whatever they answer.
    ///
    /// The policy of the bus has its say on each method call and signal, for each peer that would
    /// get it, and for the bus itself, which may send and receive everything: first the part of the
    /// receiver, as to whether it may receive the message from `sender`, and then that of
    /// `sender`, as to whether it may send it to the receiver, each by the well-known names of the
    /// other. A call, or a signal with a destination, that the policy refuses goes nowhere, and a
    /// call that expects a reply gets an `AccessDenied` error from the bus, as with dbus-broker; a
    /// call is refused before it is recorded as one that waits. A signal without a destination goes
    /// to those of its subscribers that the policy lets have it. Replies and errors are not subject
    /// to the policy. The calls and signals of a `sender` that is a peer no more, as it became a
    /// monitor meanwhile, go nowhere.
    ///
    /// The monitors get each message, whether it goes on to its destination or not, as dbus-broker
    /// passes every message on to its monitors before it routes it.
    ///
    /// [`Connection`]: crate::connection::Connection
    /// [`User::charge`]: crate::user::User::charge
    pub(super) async fn forward(&self, sender: &Served, msgs: &[Message]) -> Result<()> {
        let Unforwarded { to_bus, rejected } = self.route(sender, msgs);
        self.inner.itself.calls.queue(&to_bus).await;
        let errors = rejected
            .into_iter()
            .map(|(msg, rejection)| {
                let (name, description) = rejection.error();

                Message::error(&msg.header(), name)
                    .sender(fdo::BUS_NAME)
                    .build(&description)
            })
            .collect::<zbus::Result<Vec<_>>>()?;
        self.send_from_bus(&errors);

        Ok(())
    }

    /// Send `msgs` from `sender` to their recipients, in the same way as [`Peers::forward`]. This
    /// returns the calls that the bus answers itself.
    pub(super) fn route(&self, sender: &Served, msgs: &[Message]) -> Unforwarded {
        let unforwarded = {
            let mut routing = self.routing_mut();
            let Inner { itself, outbox, .. } = &*self.inner;
            let mut router = Router::new(&mut routing, sender, itself, outbox);
            for msg in msgs {
                router.route(msg);
            }

            router.unforwarded
        };
        self.inner.outbox.flush();

        unforwarded
    }
}

/// The calls of a batch that the bus answers itself, rather than pass them on.
#[derive(Debug, Default)]
pub(super) struct Unforwarded {
    /// The calls to the bus, in order.
    pub(super) to_bus: Vec<Message>,
    /// The calls that the bus answers with an error, in order, each with the reason for its error.
    pub(super) rejected: Vec<(Message, Rejection)>,
}

/// Why the bus answers a call with an error of its own, rather than pass the call on to its
/// callee.
#[derive(Clone, Copy, Debug)]
pub(super) enum Rejection {
    /// A call of the same caller with the same serial waits on the callee already.
    SerialPending,
    /// The user of the caller already has as much of a resource of the user of the callee as it
    /// may: see [`User::charge`].
    ///
    /// [`User::charge`]: crate::user::User::charge
    QuotaExceeded,
    /// No peer has the destination, and no service can be started for it.
    ServiceUnknown,
    /// No peer has the destination, and the call asks for no service to be started for it.
    NameHasNoOwner,
    /// The call has file descriptors, and the callee didn't negotiate passing them.
    UnexpectedFds,
    /// The policy of the bus doesn't let the callee receive the call from the caller.
    ReceiveDenied,
    /// The policy of the bus doesn't let the caller send the call to the callee.
    SendDenied,
}

impl Rejection {
    /// The name of the error, and its description, as dbus-broker has them.
    fn error(self) -> (&'static str, &'static str) {
        match self {
            Self::SerialPending => (
                "org.freedesktop.DBus.Error.AccessDenied",
                "Pending reply with that serial already exists",
            ),
            Self::QuotaExceeded => (
                "org.freedesktop.DBus.Error.LimitsExceeded",
                fdo::QUOTA_EXCEEDED,
            ),
            Self::ServiceUnknown => (
                "org.freedesktop.DBus.Error.ServiceUnknown",
                "The name is not activatable",
            ),
            Self::NameHasNoOwner => (
                "org.freedesktop.DBus.Error.NameHasNoOwner",
                "Destination does not exist",
            ),
            Self::UnexpectedFds => (
                "org.freedesktop.DBus.Error.Failed",
                "Peer does not support file descriptor passing.",
            ),
            Self::ReceiveDenied => (
                "org.freedesktop.DBus.Error.AccessDenied",
                "Receiver is not authorized to receive message",
            ),
            Self::SendDenied => (
                "org.freedesktop.DBus.Error.AccessDenied",
                "Sender is not authorized to send message",
            ),
        }
    }
}

impl From<pending_calls::Refusal> for Rejection {
    fn from(refusal: pending_calls::Refusal) -> Self {
        match refusal {
            pending_calls::Refusal::SerialPending => Self::SerialPending,
            pending_calls::Refusal::QuotaExceeded => Self::QuotaExceeded,
        }
    }
}

impl From<connection::Refusal> for Rejection {
    fn from(refusal: connection::Refusal) -> Self {
        match refusal {
            connection::Refusal::UnexpectedFds => Self::UnexpectedFds,
            connection::Refusal::QuotaExceeded => Self::QuotaExceeded,
        }
    }
}

/// Queues one sender's messages for their recipients, while the routing is borrowed.
struct Router<'r> {
    peers: &'r PeersByName,
    name_registry: &'r NameRegistry,
    monitors: &'r BTreeMap<OwnedUniqueName, Monitor>,
    /// The calls that wait for replies, which the sender adds to with its calls, and takes away
    /// from with its replies.
    pending_calls: &'r mut PendingCalls,
    /// The sender's state, as kept by the task that serves the sender.
    sender: &'r Served,
    /// The sender, as a party to its messages, or `None` if it is not a peer anymore because it
    /// became a monitor meanwhile.
    sender_party: Option<Party<'r>>,
    /// The bus itself, which the calls to it go to.
    itself: &'r Itself,
    /// The recipients to write to once the messages are queued.
    outbox: &'r Outbox,
    /// The calls that the bus answers itself.
    unforwarded: Unforwarded,
}

impl<'r> Router<'r> {
    fn new(
        routing: &'r mut Routing,
        sender: &'r Served,
        itself: &'r Itself,
        outbox: &'r Outbox,
    ) -> Self {
        let peers = &routing.peers;
        let sender_party = if sender.id == BUS_ID {
            Some(Party::Bus(itself))
        } else {
            peers.get(sender.unique_name.as_str()).map(Party::Peer)
        };

        Self {
            peers,
            name_registry: &routing.name_registry,
            monitors: &routing.monitors,
            pending_calls: &mut routing.pending_calls,
            sender,
            sender_party,
            itself,
            outbox,
            unforwarded: Unforwarded::default(),
        }
    }

    /// Queue `msg` for its recipients, and for the monitors that watch it.
    fn route(&mut self, msg: &Message) {
        let header = msg.header();
        let facts = match_rules::Facts::new(msg, &header);
        match (msg.message_type(), header.destination(), self.sender_party) {
            (Type::MethodReturn | Type::Error, Some(destination), _) => {
                self.reply(msg, &header, destination)
            }
            (Type::MethodCall | Type::Signal, _, None) => {
                let sender = &self.sender.unique_name;
                trace!("Dropping {msg:?}, as `{sender}` is a peer no more");
            }
            (Type::Signal, None, Some(sender)) => self.broadcast(msg, &facts, sender),
            (Type::MethodCall | Type::Signal, Some(destination), Some(sender)) => {
                match self.unicast(msg, &header, sender, destination) {
                    Err(rejection) if expects_reply(msg) => {
                        self.unforwarded.rejected.push((msg.clone(), rejection))
                    }
                    Err(rejection) => debug!("Dropping {msg:?}: {rejection:?}"),
                    Ok(()) => (),
                }
            }
            // `peer::Stream` lets no such message through, and the bus sends none.
            (_, None, _) => debug!("Dropping {msg:?}, as it has no destination"),
        }
        self.monitors(msg, &facts);
    }

    /// Queue `msg`, a signal from `sender` without a destination, for each peer that subscribed to
    /// it and that the policy lets receive it. The facts of the signal are `facts`.
    fn broadcast(&mut self, msg: &Message, facts: &match_rules::Facts<'_>, sender: Party<'r>) {
        trace!("Broadcasting message: {:?}", msg);
        for (name, peer) in self.peers {
            let match_rules = peer.client().match_rules();
            if !match_rules.matches(facts, self.name_registry) {
                trace!("Peer {} not interested in {msg:?}", name);
                continue;
            }
            let facts = || policy::Facts::new(msg, facts.header());
            if denial(sender, Party::Peer(peer), facts, self.name_registry).is_none() {
                self.outbox.queue_own(peer.client(), msg);
            }
        }
    }

    /// Queue `msg`, a call or a signal from `sender`, for the party that has the name
    /// `destination`. Its header is `header`.
    ///
    /// This records a call that expects a reply as a call that waits on its callee.
    ///
    /// # Errors
    ///
    /// Fails if the message goes nowhere, with the reason for that.
    fn unicast(
        &mut self,
        msg: &Message,
        header: &Header<'_>,
        sender: Party<'r>,
        destination: &BusName<'_>,
    ) -> Result<(), Rejection> {
        trace!(
            "Forwarding message: {:?}, destination: {}",
            msg,
            destination
        );
        let receiver = match self.party(destination) {
            // The bus takes calls alone.
            Some(Party::Bus(_)) if msg.message_type() == Type::Signal => return Ok(()),
            Some(receiver) => receiver,
            // The bus starts no services, so no service can be started for any name.
            None if msg.primary_header().flags().contains(Flags::NO_AUTO_START) => {
                return Err(Rejection::NameHasNoOwner)
            }
            None => return Err(Rejection::ServiceUnknown),
        };
        // The policy has its say on a call before the call waits for its reply.
        let facts = || policy::Facts::new(msg, header);
        if let Some(denial) = denial(sender, receiver, facts, self.name_registry) {
            return Err(denial);
        }

        match (sender, receiver) {
            (_, Party::Bus(_)) => self.unforwarded.to_bus.push(msg.clone()),
            (Party::Bus(_), Party::Peer(receiver)) => self.outbox.queue_own(receiver.client(), msg),
            (Party::Peer(sender), Party::Peer(receiver)) => {
                // The record of a call counts for the user of the receiver. If the bus has to make
                // room for it, it writes to the receiver too.
                self.outbox.add(receiver.client());
                let serial = msg.primary_header().serial_num();
                let call = expects_reply(msg)
                    .then(|| self.pending_calls.add(sender, receiver, serial))
                    .transpose()?;
                if let Err(refusal) = self.outbox.queue(receiver.client(), msg, sender.user()) {
                    // The callee doesn't get the call, so the call doesn't wait.
                    if let Some(call) = call {
                        self.pending_calls.remove(&call);
                    }

                    return Err(refusal.into());
                }
            }
        }

        Ok(())
    }

    /// Queue `msg`, a reply or an error, for the peer that has the name `destination`, if `msg`
    /// answers a call of that peer that waits on the sender. Its header is `header`.
    ///
    /// This removes the record of the call. A reply from the bus goes on whatever it answers,
    /// because the bus keeps no records of the calls to it.
    fn reply(&mut self, msg: &Message, header: &Header<'_>, destination: &BusName<'_>) {
        let Some(Party::Peer(caller)) = self.party(destination) else {
            debug!("Dropping {msg:?}, as no peer has the name `{destination}`");

            return;
        };
        let callee = self.sender;
        let answers = callee.id == BUS_ID
            || header.reply_serial().is_some_and(|serial| {
                self.pending_calls.remove(&PendingCall {
                    caller: caller.client().id(),
                    callee: callee.id,
                    serial,
                })
            });
        if !answers {
            let callee = &callee.unique_name;
            debug!("{msg:?} answers no call that waits on {callee}");

            return;
        }

        self.outbox.queue_own(caller.client(), msg);
    }

    /// Queue `msg` for each monitor that watches it. The facts of the message are `facts`.
    fn monitors(&mut self, msg: &Message, facts: &match_rules::Facts<'_>) {
        if self.monitors.is_empty() {
            return;
        }
        trace!(
            "Broadcasting message to {} monitors: {:?}",
            self.monitors.len(),
            msg
        );
        for (name, monitor) in self.monitors {
            if !monitor.interested(facts, self.name_registry) {
                trace!("Monitor {} not interested in {msg:?}", name);
                continue;
            }

            self.outbox.queue_own(monitor.client(), msg);
        }
    }

    /// The party that has the name `name`: the peer that goes by it or owns it, or the bus itself.
    fn party(&self, name: &BusName<'_>) -> Option<Party<'r>> {
        if name == fdo::BUS_NAME {
            return Some(Party::Bus(self.itself));
        }

        match name {
            BusName::Unique(name) => self.peers.get(name.as_str()),
            BusName::WellKnown(name) => self
                .name_registry
                .lookup(name)
                .and_then(|owner| self.peers.get(owner.as_str())),
        }
        .map(Party::Peer)
    }
}

/// A party to a message, its sender or its receiver: a peer, or the bus itself.
#[derive(Clone, Copy)]
enum Party<'r> {
    Peer(&'r Peer),
    Bus(&'r Itself),
}

impl<'r> Party<'r> {
    /// The unique name of the party, by which the bus looks up the names that the party owns or
    /// queues for.
    fn unique_name(self) -> &'r str {
        match self {
            Self::Peer(peer) => peer.client().unique_name().as_str(),
            Self::Bus(_) => fdo::BUS_NAME,
        }
    }

    /// What the policy has for the party.
    fn policy(self) -> &'r PeerPolicy {
        match self {
            Self::Peer(peer) => peer.policy(),
            Self::Bus(itself) => &itself.policy,
        }
    }
}

/// Whether `msg` is a call that expects a reply.
fn expects_reply(msg: &Message) -> bool {
    let flags = msg.primary_header().flags();

    msg.message_type() == Type::MethodCall && !flags.contains(Flags::NO_REPLY_EXPECTED)
}

/// Why the policy keeps the message of `facts` from going from `sender` to `receiver`, if it does:
/// first the part of `receiver` is asked whether it may receive the message from `sender`, and then
/// the part of `sender` whether it may send it to `receiver`, each by the names of the other in
/// `name_registry`.
///
/// Where `sender` sends freely and `receiver` receives freely, as with the open policy, that is
/// all there is to it: the facts of the message are only looked at otherwise.
fn denial<'m, F>(
    sender: Party<'_>,
    receiver: Party<'_>,
    facts: F,
    name_registry: &NameRegistry,
) -> Option<Rejection>
where
    F: FnOnce() -> policy::Facts<'m>,
{
    if sender.policy().sends_freely() && receiver.policy().receives_freely() {
        return None;
    }
    let facts = facts();
    let sender_names = name_registry.names_of(sender.unique_name());
    let receiver_names = name_registry.names_of(receiver.unique_name());
    let (rejection, denied, action, preposition, other) =
        if !receiver.policy().may_receive(&facts, sender_names) {
            (
                Rejection::ReceiveDenied,
                receiver,
                "receiving",
                "from",
                sender,
            )
        } else if !sender.policy().may_send(&facts, receiver_names) {
            (Rejection::SendDenied, sender, "sending", "to", receiver)
        } else {
            return None;
        };
    let (denied, other) = (denied.unique_name(), other.unique_name());
    // A broadcast still goes to those that the policy lets have it, which is nothing for an
    // administrator to look at.
    if facts.is_broadcast() {
        trace!("The policy denies `{denied}` {action} {facts} {preposition} `{other}`");
    } else {
        warn!("The policy denies `{denied}` {action} {facts} {preposition} `{other}`");
    }

    Some(rejection)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::slice;

    use anyhow::Result;
    use ntest::timeout;
    use zruntime::unblock;

    use super::*;
    use crate::{
        connection::Connection,
        testing::{path_of, with_max_per_user, RawClient},
        user::Resources,
    };

    /// Before the bus refuses to record a call, it writes what is left for the callee from before.
    #[test]
    #[timeout(30000)]
    fn call_to_a_client_that_just_read() {
        let call = Message::method_call("/org/busd/Test", "Call")
            .destination(":busd.1")
            .build(&())
            .unwrap();

        with_client_that_just_read(|peers, client, served| {
            // The client calls itself.
            peers.route(served, slice::from_ref(&call));
            assert!(client.read_available()?.ends_with(call.data()));

            Ok(())
        });
    }

    /// Run `test` with a client that has just read all that its socket held. The bus has the rest
    /// of a message for the client, and no room for anything else until it has written that.
    ///
    /// The task that writes to the client has no turn while `test` runs, as nothing awaits.
    fn with_client_that_just_read<F>(test: F)
    where
        F: FnOnce(&Peers, &RawClient, &Served) -> Result<()>,
    {
        let msg = Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
            .destination(":busd.1")
            .build(&"a".repeat(2000))
            .unwrap();
        let mut room = Connection::RESOURCES;
        room += Resources::message(msg.data().len(), 0);
        let max = Resources {
            num_bytes: room.num_bytes,
            ..Resources::MAX_PER_USER
        };

        crate::testing::block_on(with_max_per_user(max, |bus| async move {
            let path = path_of(bus.address());
            let (client, name) = unblock(move || RawClient::connect(&path)).await?;
            let peers = bus.peers();
            let served = Served::new(&peers.routing().peers[&name]);
            let connection = peers.routing().peers[&name].client().connection().clone();

            while connection.unwritten_len() == 0 {
                peers.send_from_bus(slice::from_ref(&msg));
            }
            client.read_available()?;

            test(peers, &client, &served)
        }));
    }
}
