use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    rc::{Rc, Weak},
};

use zbus::{
    fdo::Error,
    message::{Flags, Header, Type},
    names::{BusName, OwnedUniqueName},
    Message,
};

use super::{
    eviction,
    outbox::Outbox,
    pending_calls::{self, PendingCall, PendingCalls},
    routing::PeersByName,
    serve::Served,
    Inner, Itself, Peers, Routing,
};
use crate::{
    connection::{self, Connection},
    debug, fdo, match_rules,
    name_registry::NameRegistry,
    peer::{Client, Monitor, Peer, BUS_ID},
    policy::{self, PeerPolicy},
    trace,
    user::{Charge, QuotaExceeded, Resources, User},
    warn,
};

impl Peers {
    /// Forward `msgs` from the peer represented by `sender`, preserving their order. The task that
    /// serves the peer keeps `sender`.
    ///
    /// The bus takes each message out of `msgs` only once it has queued the one before. So `msgs`
    /// can end the batch early if its messages take the bus long. A call to the bus itself ends the
    /// batch too, unless the bus refuses it. This returns that call, with its charge to the user of
    /// the peer. The bus has to answer the call before it takes the peer's next message.
    ///
    /// The bus queues each message for each of its recipients, and then writes to them. It waits
    /// for none of them to read: see [`Connection`].
    ///
    /// The bus keeps what a recipient doesn't take for the user of the recipient, up to its maximum
    /// ([`User::charge`]). It does so in the same way as dbus-broker, but for which client it
    /// disconnects:
    ///
    /// - It keeps the calls, and the signals with a destination, on behalf of the user of `sender`.
    ///   Once that user has its share of the maximum, the bus passes no more of them on, and the
    ///   recipient stays connected.
    /// - It keeps the replies, the errors and the signals without a destination on behalf of the
    ///   user of the recipient, because the recipient asked for them. If it has no room for such a
    ///   message, it disconnects one or more clients of that user: see [`eviction::choose`].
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
    /// - No peer has the name that the call goes to, or that peer has yet to call `Hello`.
    ///
    /// A call to the bus itself counts for the user of `sender` until the bus takes it up. The bus
    /// refuses it with an error if it may keep no more for that user. As in dbus-broker, the bus
    /// doesn't record it as a call that waits for a reply.
    ///
    /// Whenever the bus refuses a call, it queues the error for the caller before it takes the next
    /// message out of `msgs`.
    ///
    /// A reply or an error from `sender` goes on to its destination only if it answers one of the
    /// calls that wait on `sender`. The bus's own replies go on whatever they answer.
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
    pub(super) fn forward<M>(&self, sender: &Served, msgs: M) -> Option<(Message, Charge)>
    where
        M: IntoIterator,
        M::Item: Borrow<Message>,
    {
        let to_bus = {
            let mut routing = self.routing_mut();
            let Inner { itself, outbox, .. } = &*self.inner;
            let mut router = Router::new(&mut routing, sender, itself, outbox);
            for msg in msgs {
                router.route(msg.borrow());
                if router.to_bus.is_some() {
                    break;
                }
            }

            router.to_bus
        };
        self.inner.outbox.flush();

        to_bus
    }

    /// Send `msg`, a message of the bus itself, to the monitors that watch it.
    ///
    /// The client numbered `recipient` has `msg` already. So it doesn't get `msg` again if it is a
    /// monitor.
    pub(super) fn send_to_monitors(&self, msg: &Message, recipient: usize) {
        let Inner { itself, outbox, .. } = &*self.inner;
        {
            let header = msg.header();
            let facts = match_rules::Facts::new(msg, &header);
            let mut routing = self.routing_mut();
            Router::new(&mut routing, &itself.served, itself, outbox).monitors(
                msg,
                &facts,
                Some(recipient),
            );
        }
        outbox.flush();
    }
}

/// Why the bus answers a call with an error of its own, rather than pass the call on to its
/// callee.
#[derive(Clone, Copy, Debug)]
enum Rejection {
    /// A call of the same caller with the same serial waits on the callee already.
    SerialPending,
    /// The user of the caller already has as much of a resource of the user of the callee as it
    /// may: see [`User::charge`]. For a call to the bus itself, the bus already keeps as much for
    /// the user of the caller as it may.
    ///
    /// [`User::charge`]: crate::user::User::charge
    QuotaExceeded(QuotaExceeded),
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

/// The error of the bus, with the name and the description that dbus-broker gives it.
impl From<Rejection> for Error {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::SerialPending => {
                Self::AccessDenied("Pending reply with that serial already exists".to_string())
            }
            Rejection::QuotaExceeded(error) => error.into(),
            Rejection::ServiceUnknown => {
                Self::ServiceUnknown("The name is not activatable".to_string())
            }
            Rejection::NameHasNoOwner => {
                Self::NameHasNoOwner("Destination does not exist".to_string())
            }
            Rejection::UnexpectedFds => {
                Self::Failed("Peer does not support file descriptor passing.".to_string())
            }
            Rejection::ReceiveDenied => {
                Self::AccessDenied("Receiver is not authorized to receive message".to_string())
            }
            Rejection::SendDenied => {
                Self::AccessDenied("Sender is not authorized to send message".to_string())
            }
        }
    }
}

impl From<pending_calls::Refusal> for Rejection {
    fn from(refusal: pending_calls::Refusal) -> Self {
        match refusal {
            pending_calls::Refusal::SerialPending => Self::SerialPending,
            pending_calls::Refusal::QuotaExceeded(error) => Self::QuotaExceeded(error),
        }
    }
}

impl From<connection::Refusal> for Rejection {
    fn from(refusal: connection::Refusal) -> Self {
        match refusal {
            connection::Refusal::UnexpectedFds => Self::UnexpectedFds,
            connection::Refusal::QuotaExceeded(error) => Self::QuotaExceeded(error),
        }
    }
}

/// Queues one sender's messages for their recipients, while the routing is borrowed.
struct Router<'r> {
    peers: &'r PeersByName,
    name_registry: &'r NameRegistry,
    monitors: &'r BTreeMap<OwnedUniqueName, Monitor>,
    /// The connections of the clients that are gone, until the bus is done writing to them.
    lingering: &'r [Weak<Connection>],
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
    /// The uids of the users that the bus made room for already, for the message at hand, by
    /// writing to all clients of each: see [`Router::queue_own`].
    flushed_for: BTreeSet<u32>,
    /// The call to the bus itself that ended the batch, if there was one, with its charge to the
    /// user of the sender.
    to_bus: Option<(Message, Charge)>,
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
            lingering: &routing.lingering,
            pending_calls: &mut routing.pending_calls,
            sender,
            sender_party,
            itself,
            outbox,
            flushed_for: BTreeSet::new(),
            to_bus: None,
        }
    }

    /// Queue `msg` for its recipients, and for the monitors that watch it. If the bus rejects
    /// `msg`, and `msg` expects a reply, this queues an error for the sender next.
    fn route(&mut self, msg: &Message) {
        self.flushed_for.clear();
        let header = msg.header();
        let facts = match_rules::Facts::new(msg, &header);
        let mut rejected = None;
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
                    Err(rejection) if expects_reply(msg) => rejected = Some(rejection),
                    Err(rejection) => debug!("Dropping {msg:?}: {rejection:?}"),
                    Ok(()) => (),
                }
            }
            // `peer::Stream` lets no such message through, and the bus sends none.
            (_, None, _) => debug!("Dropping {msg:?}, as it has no destination"),
        }
        self.monitors(msg, &facts, None);
        if let Some(rejection) = rejected {
            self.reject(&header, rejection);
        }
    }

    /// Queue the error for the sender's call with the header `call`, which the bus rejects because
    /// of `rejection`. The monitors get the error too.
    fn reject(&mut self, call: &Header<'_>, rejection: Rejection) {
        // The bus itself makes no calls.
        let Some(Party::Peer(caller)) = self.sender_party else {
            return;
        };
        let error = match fdo::error(call, &rejection.into()) {
            Ok(error) => error,
            Err(e) => {
                warn!("Failed to answer a call that the bus rejects: {e}");

                return;
            }
        };
        let header = error.header();
        let facts = match_rules::Facts::new(&error, &header);
        self.flushed_for.clear();
        self.queue_own(caller.client(), &error, Resources::of(&error, &header));
        self.monitors(&error, &facts, None);
    }

    /// Queue `msg`, a signal from `sender` without a destination, for each peer that subscribed to
    /// it and that the policy lets receive it. The facts of the signal are `facts`.
    fn broadcast(&mut self, msg: &Message, facts: &match_rules::Facts<'_>, sender: Party<'r>) {
        trace!("Broadcasting message: {:?}", msg);
        let amounts = Resources::of(msg, facts.header());
        for (name, peer) in self.peers {
            let match_rules = peer.client().match_rules();
            if !match_rules.matches(facts, self.name_registry) {
                trace!("Peer {} not interested in {msg:?}", name);
                continue;
            }
            let facts = || policy::Facts::new(msg, facts.header());
            if denial(sender, Party::Peer(peer), facts, self.name_registry).is_none() {
                self.queue_own(peer.client(), msg, amounts);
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
            Some(receiver @ Party::Bus(_)) => receiver,
            // The first message that a peer gets should be the reply to its `Hello`. So until the
            // peer calls that, calls and directed signals to it go nowhere, as if nobody had its
            // name. Broadcasts still reach the peer if it adds a match rule before its `Hello`.
            Some(receiver @ Party::Peer(peer)) if peer.greeted() => receiver,
            // The bus starts no services, so no service can be started for any name.
            _ if msg.primary_header().flags().contains(Flags::NO_AUTO_START) => {
                return Err(Rejection::NameHasNoOwner)
            }
            _ => return Err(Rejection::ServiceUnknown),
        };
        // The policy has its say on a call before the call waits for its reply.
        let facts = || policy::Facts::new(msg, header);
        if let Some(denial) = denial(sender, receiver, facts, self.name_registry) {
            return Err(denial);
        }

        let amounts = Resources::of(msg, header);
        match (sender, receiver) {
            (Party::Peer(sender), Party::Bus(_)) => {
                // The call counts for the user of the sender while it waits for the bus. If the bus
                // has to make room for it, it writes to the sender too.
                self.outbox.add(sender.client());
                let user = sender.user();
                let charge = user
                    .charge(user, amounts)
                    .map_err(Rejection::QuotaExceeded)?;
                self.to_bus = Some((msg.clone(), charge));
            }
            // The bus doesn't call itself.
            (Party::Bus(_), Party::Bus(_)) => (),
            (Party::Bus(_), Party::Peer(receiver)) => {
                self.queue_own(receiver.client(), msg, amounts)
            }
            (Party::Peer(sender), Party::Peer(receiver)) => {
                // The record of a call counts for the user of the receiver. If the bus has to make
                // room for it, it writes to the receiver too.
                self.outbox.add(receiver.client());
                let serial = msg.primary_header().serial_num();
                let call = expects_reply(msg)
                    .then(|| self.pending_calls.add(sender, receiver, serial))
                    .transpose()?;
                let queued = self
                    .outbox
                    .queue(receiver.client(), msg, amounts, sender.user());
                if let Err(refusal) = queued {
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

        self.queue_own(caller.client(), msg, Resources::of(msg, header));
    }

    /// Queue `msg` for each monitor that watches it, but for the client numbered `except`, if there
    /// is one. The facts of the message are `facts`.
    fn monitors(&mut self, msg: &Message, facts: &match_rules::Facts<'_>, except: Option<usize>) {
        if self.monitors.is_empty() {
            return;
        }
        trace!(
            "Broadcasting message to {} monitors: {:?}",
            self.monitors.len(),
            msg
        );
        let amounts = Resources::of(msg, facts.header());
        for (name, monitor) in self.monitors {
            let client = monitor.client();
            if except == Some(client.id()) {
                continue;
            }
            if !monitor.interested(facts, self.name_registry) {
                trace!("Monitor {} not interested in {msg:?}", name);
                continue;
            }

            self.queue_own(client, msg, amounts);
        }
    }

    /// Queue `msg`, which takes `amounts` to keep, for `client`, on behalf of the client's own
    /// user.
    ///
    /// The bus sends a client this way what the client asked for, such as the replies to its calls
    /// and the signals that it subscribed to. A client that can't take the file descriptors of
    /// `msg` doesn't get it.
    ///
    /// If the bus has no room for `msg`, it disconnects `client`, or other clients of the same
    /// user: see [`eviction::choose`].
    ///
    /// Any client of the user may have read since the bus last wrote to it. So the bus first writes
    /// to all of them, and tries again. It does this only once for a message and a user. A signal
    /// can go to hundreds of clients of the same user, and the bus would write to all of them for
    /// each. That would hold the others up.
    fn queue_own(&mut self, client: &Client, msg: &Message, amounts: Resources) {
        let user = client.user();
        // This ends once `client` itself is disconnected, at the latest. The bus queues nothing for
        // it then.
        while let Err(connection::Refusal::QuotaExceeded(_)) =
            self.outbox.queue(client, msg, amounts, user)
        {
            if self.flushed_for.insert(user.uid()) {
                for connection in self.connections_of(user) {
                    connection.flush();
                }

                continue;
            }
            for (connection, queued) in self.to_disconnect(client, amounts) {
                warn!(
                    "Disconnecting `{}`, as the messages for it take up {} bytes and {} file \
                     descriptors, and the bus keeps as much for the user {} as it may",
                    connection.unique_name(),
                    queued.num_bytes,
                    queued.num_fds,
                    user.uid()
                );
                connection.close();
            }
        }
    }

    /// The connections to close because the bus has no room for a message to `client` that takes
    /// `amounts` to keep. Each comes with what the messages for its client take up.
    ///
    /// This counts all that is queued for a client, whichever user it is kept on behalf of. All of
    /// it goes along with the client. On Linux, this doesn't count the file descriptors that are on
    /// their way to a client, because the bus can't take those back: see [`Connection::queued`].
    fn to_disconnect(
        &self,
        client: &Client,
        amounts: Resources,
    ) -> Vec<(Rc<Connection>, Resources)> {
        let user = client.user();
        let recipient = client.connection();
        let mut with_msg = recipient.queued();
        with_msg += amounts;
        let others = self
            .connections_of(user)
            .filter(|connection| !Rc::ptr_eq(connection, recipient))
            .map(|connection| {
                let queued = connection.queued();

                (connection, queued)
            });

        eviction::choose(
            user.shortage(amounts),
            user.max(),
            (recipient.clone(), with_msg),
            others,
        )
    }

    /// The connections of the clients of `user`.
    ///
    /// A client that is gone counts too, until the bus is done writing to it.
    fn connections_of(&self, user: &User) -> impl Iterator<Item = Rc<Connection>> + '_ {
        let uid = user.uid();
        let peers = self.peers.values().map(Peer::client);
        let monitors = self.monitors.values().map(Monitor::client);
        let clients = peers
            .chain(monitors)
            .map(|client| client.connection().clone());

        clients
            .chain(self.lingering.iter().filter_map(Weak::upgrade))
            .filter(move |connection| connection.user().uid() == uid)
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
pub(super) fn expects_reply(msg: &Message) -> bool {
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
    use std::{array, iter, os::unix::net::UnixStream, slice};

    use anyhow::Result;
    use ntest::timeout;
    use zbus::wire::Fd;
    use zruntime::unblock;

    use super::*;
    use crate::{
        connection::Connection,
        testing::{call_bus, path_of, with_max_per_user, RawClient},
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

        with_client_that_just_read(|peers, (client, served), _| {
            // The client calls itself.
            peers.forward(served, slice::from_ref(&call));
            assert!(client.read_available()?.ends_with(call.data()));

            Ok(())
        });
    }

    /// The same goes for a call to the bus itself, which counts for the user of the caller: before
    /// the bus refuses it, it writes what is left for the caller from before.
    #[test]
    #[timeout(30000)]
    fn call_to_the_bus_of_a_client_that_just_read() {
        let call = call_bus("GetId", &()).unwrap();

        with_client_that_just_read(|peers, (_, served), _| {
            assert!(peers.forward(served, slice::from_ref(&call)).is_some());

            Ok(())
        });
    }

    /// Before the bus disconnects a client to make room for a reply to another one of the same
    /// user, it writes what is left for the first from before. So both stay connected.
    #[test]
    #[timeout(30000)]
    fn reply_to_another_client_of_the_same_user() {
        let call = Message::method_call(fdo::PATH, "GetId")
            .sender(":busd.2")
            .build(&())
            .unwrap();
        let reply = Message::method_return(&call.header())
            .build(&"busd")
            .unwrap();

        with_client_that_just_read(|peers, (_, served), (other, _)| {
            peers.send_from_bus(slice::from_ref(&reply));
            assert!(other.read_available()?.ends_with(reply.data()));
            let connection = connection_of(peers, served);
            assert!(!connection.is_disconnecting());
            assert_eq!(connection.unwritten_len(), 0);

            Ok(())
        });
    }

    /// The same goes for the file descriptors that the first client has just read. They still
    /// count, though the bus has nothing left to write to that client. This is also so if that
    /// client shut its writes down before, and the bus removed it.
    #[test]
    #[timeout(30000)]
    fn fds_to_another_client_of_the_same_user() {
        let (_ours, theirs) = UnixStream::pair().unwrap();
        let [msg, other_msg] = [":busd.1", ":busd.2"].map(|destination| {
            Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
                .destination(destination)
                .build(&Fd::from(&theirs))
                .unwrap()
        });
        // The room for one more file descriptor than the connections of the clients take.
        let max = Resources {
            num_fds: 2 * Connection::RESOURCES.num_fds + 1,
            ..Resources::MAX_PER_USER
        };

        for removed in [false, true] {
            with_clients(max, |peers, [(client, served), (other, other_served)]| {
                let connections = [served, other_served].map(|served| connection_of(peers, served));
                peers.send_from_bus(slice::from_ref(&msg));
                if removed {
                    peers.routing_mut().remove_client(&served.unique_name);
                }
                assert!(client.read_available()?.ends_with(msg.data()));
                peers.send_from_bus(slice::from_ref(&other_msg));
                assert!(other.read_available()?.ends_with(other_msg.data()));
                assert!(connections
                    .iter()
                    .all(|connection| !connection.is_disconnecting()));

                Ok(())
            });
        }
    }

    /// If there is no room for a message, the bus disconnects as few clients as it takes, and none
    /// in vain. The clients that stay get all of their messages.
    #[test]
    #[timeout(30000)]
    fn as_few_clients_as_it_takes() {
        const KIB: usize = 1024;
        // Longer than what a socket takes.
        const LONG: usize = 1024 * KIB;

        let (_ours, theirs) = UnixStream::pair().unwrap();
        let msg = |destination, len, num_fds| {
            let fds: Vec<_> = (0..num_fds).map(|_| Fd::from(&theirs)).collect();

            Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
                .destination(destination)
                .build(&("a".repeat(len), fds))
                .unwrap()
        };

        // In each case, the bus only disconnects the second client. The last message is this much
        // too large for the room that is left.
        for (msgs, last, shortage) in [
            // The bus wrote a part of the message for the first client. So the file descriptor is
            // on its way, and closing the connection doesn't free it.
            (
                vec![msg(":busd.1", LONG, 1)],
                msg(":busd.2", 0, 1),
                Resources::message(0, 1),
            ),
            // The second message for the first client waits until the client has read the file
            // descriptor of the first one. It has more file descriptors than the last message, but
            // that one takes up nearly all of the bytes.
            (
                vec![msg(":busd.1", 0, 1), msg(":busd.1", 0, 2)],
                msg(":busd.2", LONG, 1),
                Resources::message(0, 1),
            ),
            // As if a reload lowered the maximum. Closing the connection of the first client only
            // frees two file descriptors.
            (
                vec![msg(":busd.1", 0, 1), msg(":busd.1", 0, 2)],
                msg(":busd.2", 0, 1),
                Resources::fds(3),
            ),
            // The first client has the most file descriptors left to write to it, but too few
            // bytes. The second one has enough of both.
            (
                vec![
                    msg(":busd.1", 0, 1),
                    msg(":busd.1", KIB, 3),
                    msg(":busd.2", 0, 1),
                    msg(":busd.2", 256 * KIB, 2),
                ],
                msg(":busd.3", 64 * KIB, 1),
                Resources::message(64 * KIB, 1),
            ),
        ] {
            with_clients(Resources::MAX_PER_USER, |peers, clients: [_; 3]| {
                let connections = clients.map(|(_, served)| connection_of(peers, served));
                peers.send_from_bus(&msgs);
                // If the bus may keep nothing, it is short of all that it keeps, and of what the
                // last message takes.
                peers.users().set_max(Resources::NONE);
                let mut max = connections[0]
                    .user()
                    .shortage(Resources::of(&last, &last.header()));
                max -= shortage;
                peers.users().set_max(max);

                peers.send_from_bus(slice::from_ref(&last));
                let disconnected = connections
                    .each_ref()
                    .map(|connection| connection.is_disconnecting());
                assert_eq!(disconnected, [false, true, false]);
                for ((client, served), connection) in clients.into_iter().zip(&connections) {
                    if connection.is_disconnecting() {
                        continue;
                    }
                    let sent: Vec<_> = msgs
                        .iter()
                        .chain([&last])
                        .filter(|msg| {
                            msg.header().destination() == Some(&BusName::from(&served.unique_name))
                        })
                        .map(|msg| msg.data().bytes())
                        .collect();
                    let mut received = Vec::new();
                    while !received.ends_with(&sent.concat()) {
                        received.extend(client.read_available()?);
                        connection.flush();
                    }
                }

                Ok(())
            });
        }
    }

    /// Run `test` with a client that has just read all that its socket held, and with another
    /// client of the same user. The bus has the rest of a message for the first client, and no room
    /// for anything else until it has written that.
    fn with_client_that_just_read<F>(test: F)
    where
        F: FnOnce(&Peers, (&RawClient, &Served), (&RawClient, &Served)) -> Result<()>,
    {
        let msg = Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
            .destination(":busd.1")
            .build(&"a".repeat(2000))
            .unwrap();
        let mut room = Connection::RESOURCES;
        room += Connection::RESOURCES;
        room += Resources::of(&msg, &msg.header());
        let max = Resources {
            num_bytes: room.num_bytes,
            ..Resources::MAX_PER_USER
        };

        with_clients(max, |peers, [(client, served), other]| {
            let connection = connection_of(peers, served);
            while connection.unwritten_len() == 0 {
                peers.send_from_bus(slice::from_ref(&msg));
            }
            client.read_available()?;

            test(peers, (client, served), other)
        });
    }

    /// Run `test` with `N` clients of the same user, `:busd.1` and so on. The bus keeps up to `max`
    /// for that user.
    ///
    /// The tasks that write to the clients have no turn while `test` runs, as nothing awaits.
    fn with_clients<const N: usize, F>(max: Resources, test: F)
    where
        F: FnOnce(&Peers, [(&RawClient, &Served); N]) -> Result<()>,
    {
        crate::testing::block_on(with_max_per_user(max, |bus| async move {
            let path = path_of(bus.address());
            let clients = unblock(move || {
                iter::repeat_with(|| RawClient::connect(&path))
                    .take(N)
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
            let peers = bus.peers();
            let served: Vec<_> = clients
                .iter()
                .map(|(_, name)| Served::new(&peers.routing().peers[name]))
                .collect();

            test(peers, array::from_fn(|i| (&clients[i].0, &served[i])))
        }));
    }

    /// The connection of the peer that `served` is of.
    fn connection_of(peers: &Peers, served: &Served) -> Rc<Connection> {
        let routing = peers.routing();

        routing.peers[&served.unique_name]
            .client()
            .connection()
            .clone()
    }
}
