use std::collections::BTreeMap;

use anyhow::{bail, Result};
use zbus::{
    message,
    names::{BusName, OwnedUniqueName},
    Message,
};

use super::{
    outbox::Outbox,
    pending_calls::{PendingCall, PendingCalls, Refusal},
    routing::PeersByName,
    serve::Served,
    Itself, Peers, Routing,
};
use crate::{
    debug, fdo,
    name_registry::NameRegistry,
    peer::{Monitor, Peer, Recipient, BUS_ID},
    policy::{Facts, PeerPolicy},
    trace,
    user::Users,
    warn,
};

impl Peers {
    /// Forward `msgs` from the peer represented by `sender`, preserving their order and using its
    /// task's empty `outbox`. The bus sends each message to its recipients. The task that serves
    /// the peer keeps `sender`.
    ///
    /// Each recipient gets those of `msgs` that go to it in one go, in order, and all of them get
    /// theirs at once.
    ///
    /// When a call that expects a reply goes to its callee, the bus records it as a call that waits
    /// on the callee. The bus refuses the call with an error instead, as dbus-broker does, in two
    /// cases: the caller already has a call with the same serial waiting on the callee, or the
    /// caller's user already has as many objects of the callee's user as it may. A reply or an
    /// error from `sender` goes on to its destination only if it answers one of the calls that
    /// wait on `sender`. As in dbus-broker, the bus doesn't record the calls to the bus itself: it
    /// answers them itself, so it refuses none of them, and its own replies go on whatever they
    /// answer.
    ///
    /// A call to a name that no peer has gets an error from the bus, as with dbus-broker, unless
    /// it expects no reply, and so does one with file descriptors to a callee that didn't negotiate
    /// passing them, which can't take it, rather than wait for a reply that can't come.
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
    pub(super) async fn forward(
        &self,
        sender: &Served,
        msgs: &[Message],
        outbox: &mut Outbox,
    ) -> Result<()> {
        let rejected = self.route(sender, msgs, outbox).await?;
        let errors = rejected
            .into_iter()
            .map(|(msg, rejection)| {
                let (name, description) = rejection.error();

                Message::error(&msg.header(), name)
                    .sender(fdo::BUS_NAME)
                    .build(&description)
            })
            .collect::<zbus::Result<Vec<_>>>()?;
        self.send_from_bus(&errors).await;

        Ok(())
    }

    /// Send `msgs` from `sender` to their recipients, as [`Peers::forward`] does, with the empty
    /// `outbox`, except for the calls that the bus answers with its own error.
    ///
    /// This doesn't answer those calls. It returns them instead, each with the reason for its
    /// error.
    pub(super) async fn route(
        &self,
        sender: &Served,
        msgs: &[Message],
        outbox: &mut Outbox,
    ) -> Result<Vec<(Message, Rejection)>> {
        let mut rejected = Vec::new();
        // The recipients are picked in a borrow of the routing, and sent their messages only once
        // the borrow ends.
        {
            let mut routing = self.routing_mut();
            let mut router =
                Router::new(&mut routing, sender, &self.inner.itself, &self.inner.users);
            for (i, msg) in msgs.iter().enumerate() {
                if msg.message_type() == message::Type::Signal {
                    router.signal(msgs, i, outbox);
                } else {
                    match router.unicast(msg)? {
                        Unicast::Deliver(party) => {
                            outbox.add(msgs, party.id(), || party.recipient(), i)
                        }
                        Unicast::Reject(rejection) => rejected.push((msg.clone(), rejection)),
                        Unicast::Drop => (),
                    }
                }
                router.monitors(msgs, i, outbox);
            }
        }

        outbox.send(msgs).await;

        Ok(rejected)
    }
}

/// Why the bus answers a call with an error of its own, rather than pass the call on to its
/// callee.
#[derive(Clone, Copy, Debug)]
pub(super) enum Rejection {
    /// A call of the same caller with the same serial waits on the callee already.
    SerialPending,
    /// The user of the caller has as many of the objects of the user of the callee as it may
    /// already, as [`Charge::new`] has it.
    ///
    /// [`Charge::new`]: crate::user::Charge::new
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
                "Sending user's quota exceeded",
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

impl From<Refusal> for Rejection {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::SerialPending => Self::SerialPending,
            Refusal::QuotaExceeded => Self::QuotaExceeded,
            Refusal::UnexpectedFds => Self::UnexpectedFds,
        }
    }
}

/// Picks the recipients of one sender's messages, while the routing is borrowed.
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
    /// The users of the peers. The bus charges each call that waits for its reply to the user of
    /// the callee, on behalf of the user of the caller.
    users: &'r Users,
}

impl<'r> Router<'r> {
    fn new(
        routing: &'r mut Routing,
        sender: &'r Served,
        itself: &'r Itself,
        users: &'r Users,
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
            users,
        }
    }

    /// Add the signal at `i` in `msgs` to the share of each peer that it goes to, that the policy
    /// lets receive it from the sender, and that takes its file descriptors, if it has any. If the
    /// sender is not a peer anymore, add the signal to no share.
    ///
    /// The bus takes no signals, so none goes to it.
    fn signal(&self, msgs: &[Message], i: usize, outbox: &mut Outbox) {
        let msg = &msgs[i];
        trace!("Broadcasting message: {:?}", msg);
        let Some(sender_party) = self.sender_party else {
            trace!(
                "Dropping {msg:?}, as `{}` is a peer no more",
                self.sender.unique_name
            );

            return;
        };
        // Parsed only for the policy to look at, if it has to.
        let mut header = None;
        for (name, peer) in self.peers {
            if !peer.interested(msg, self.name_registry) {
                trace!("Peer {} not interested in {msg:?}", name);
                continue;
            }
            if denial(
                sender_party,
                Party::Peer(peer),
                || Facts::new(msg, header.get_or_insert_with(|| msg.header())),
                self.name_registry,
            )
            .is_some()
            {
                continue;
            }

            let client = peer.client();
            if client.connection().takes(msg) {
                outbox.add(msgs, client.id(), || client.recipient(), i);
            }
        }
    }

    /// Decide what becomes of `msg`, a call, a reply or an error from the sender.
    ///
    /// A reply or an error removes the record of the call that it answers. A call that goes on to
    /// its callee and expects a reply is recorded as a call that waits on the callee.
    fn unicast(&mut self, msg: &Message) -> Result<Unicast<'r>> {
        let sender = &self.sender.unique_name;
        let header = msg.header();
        // peer::Stream ensures a valid destination so this isn't exactly needed.
        let Some(destination) = header.destination() else {
            bail!("invalid message: {:?}", msg);
        };
        trace!(
            "Forwarding message: {:?}, destination: {}",
            msg,
            destination
        );
        let callee = if destination == fdo::BUS_NAME {
            Some(Party::Bus(self.itself))
        } else {
            match destination {
                BusName::Unique(name) => self.peers.get(name.as_str()),
                BusName::WellKnown(name) => self
                    .name_registry
                    .lookup(name)
                    .and_then(|owner| self.peers.get(owner.as_str())),
            }
            .map(Party::Peer)
        };
        let msg_type = msg.message_type();
        // A reply removes the record of the call that it answers. A reply from the bus goes on
        // whatever it answers, because the bus keeps no records of the calls to it.
        let answers_none = !matches!(self.sender_party, Some(Party::Bus(_)))
            && matches!(msg_type, message::Type::MethodReturn | message::Type::Error)
            && !match (callee, header.reply_serial()) {
                (Some(caller), Some(serial)) => self.pending_calls.remove(&PendingCall {
                    caller: caller.id(),
                    callee: self.sender.id,
                    serial,
                }),
                _ => false,
            };
        let flags = msg.primary_header().flags();
        let is_call = msg_type == message::Type::MethodCall;
        let expects_reply = is_call && !flags.contains(message::Flags::NO_REPLY_EXPECTED);
        // The policy has its say on a call before the call waits for its reply.
        let denied = match (callee, self.sender_party) {
            (Some(callee), Some(sender_party)) if is_call => denial(
                sender_party,
                callee,
                || Facts::new(msg, &header),
                self.name_registry,
            ),
            _ => None,
        };

        Ok(match (callee, denied) {
            _ if answers_none => {
                debug!("{msg:?} answers no call that waits on {sender}");

                Unicast::Drop
            }
            _ if is_call && self.sender_party.is_none() => {
                trace!("Dropping {msg:?}, as `{sender}` is a peer no more");

                Unicast::Drop
            }
            (Some(_), Some(rejection)) if expects_reply => Unicast::Reject(rejection),
            (Some(_), Some(_)) => Unicast::Drop,
            (Some(callee), None) => {
                // The bus makes no calls, and answers the calls to it itself, so it keeps records
                // only of the calls of peers to peers.
                let rejection = match (self.sender_party, callee) {
                    (Some(Party::Peer(caller)), Party::Peer(callee)) if expects_reply => self
                        .pending_calls
                        .add(self.users, caller, callee, msg)
                        .err()
                        .map(Rejection::from),
                    _ => (!callee.takes(msg)).then_some(Rejection::UnexpectedFds),
                };
                match rejection {
                    Some(rejection) if expects_reply => Unicast::Reject(rejection),
                    Some(_) => Unicast::Drop,
                    None => Unicast::Deliver(callee),
                }
            }
            (None, _) => {
                debug!("no peer for destination `{destination}`");
                // The bus starts no services, so no service can be started for any name.
                if !expects_reply {
                    Unicast::Drop
                } else if flags.contains(message::Flags::NO_AUTO_START) {
                    Unicast::Reject(Rejection::NameHasNoOwner)
                } else {
                    Unicast::Reject(Rejection::ServiceUnknown)
                }
            }
        })
    }

    /// Add the message at `i` in `msgs` to the share of each monitor that watches it, and takes its
    /// file descriptors, if it has any.
    fn monitors(&self, msgs: &[Message], i: usize, outbox: &mut Outbox) {
        if self.monitors.is_empty() {
            return;
        }
        let msg = &msgs[i];
        trace!(
            "Broadcasting message to {} monitors: {:?}",
            self.monitors.len(),
            msg
        );
        for (name, monitor) in self.monitors {
            if !monitor.interested(msg, self.name_registry) {
                trace!("Monitor {} not interested in {msg:?}", name);
                continue;
            }

            let client = monitor.client();
            if client.connection().takes(msg) {
                outbox.add(msgs, client.id(), || client.recipient(), i);
            }
        }
    }
}

/// What becomes of a message with a destination: a call, a reply or an error.
enum Unicast<'r> {
    /// It goes on to its destination.
    Deliver(Party<'r>),
    /// The bus answers it with an error of its own.
    Reject(Rejection),
    /// It goes nowhere, and gets no answer.
    Drop,
}

/// A party to a message, its sender or its receiver: a peer, or the bus itself.
#[derive(Clone, Copy)]
enum Party<'r> {
    Peer(&'r Peer),
    Bus(&'r Itself),
}

impl<'r> Party<'r> {
    /// The number of the party, by which the outbox knows its recipient.
    fn id(self) -> usize {
        match self {
            Self::Peer(peer) => peer.client().id(),
            Self::Bus(_) => BUS_ID,
        }
    }

    /// Where the messages for the party go.
    fn recipient(self) -> Recipient {
        match self {
            Self::Peer(peer) => peer.client().recipient(),
            Self::Bus(itself) => itself.recipient.clone(),
        }
    }

    /// Whether the party can take the file descriptors of `msg`, if any. A peer that didn't
    /// negotiate passing them takes none, and the bus itself takes all.
    fn takes(self, msg: &Message) -> bool {
        match self {
            Self::Peer(peer) => peer.client().connection().takes(msg),
            Self::Bus(_) => true,
        }
    }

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
    F: FnOnce() -> Facts<'m>,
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
