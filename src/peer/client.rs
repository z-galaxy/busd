#[cfg(target_os = "linux")]
use std::mem;
use std::rc::Rc;

use zbus::{names::OwnedUniqueName, Message};
use zruntime::{Event, EventListener};

use crate::{
    connection::{Connection, Refusal},
    match_rules::MatchRules,
    user::{Resources, User},
};
#[cfg(target_os = "linux")]
use crate::{
    connection::{Handover, Reader},
    warn,
};

/// A client of the bus: a peer, or the monitor that a peer becomes. It holds the client's
/// connection and what the bus needs to serve the client and to hand it over.
#[derive(Debug)]
pub struct Client {
    connection: Rc<Connection>,
    id: usize,
    unique_name: OwnedUniqueName,
    /// Whether the client is a monitor by now.
    is_monitor: bool,
    match_rules: MatchRules,
    /// Notified when the client leaves, when it becomes a monitor, and when the bus pauses to hand
    /// over, so that the task that serves the client checks why.
    canceled: Canceled,
    /// The reader of the client's messages, after the task that served the client gave it back
    /// when the bus paused to hand over.
    #[cfg(target_os = "linux")]
    paused: Option<Reader>,
}

impl Client {
    /// The bus's end of the client's connection, for writing to the client. It stays the same when
    /// a peer becomes a monitor.
    pub fn connection(&self) -> &Rc<Connection> {
        &self.connection
    }

    /// The client's number. No other client that the bus ever has shares it, and it stays the
    /// same when a peer becomes a monitor. It is 1 or more, since 0 is the number of the bus
    /// itself. The unique name of the client contains it.
    pub fn id(&self) -> usize {
        self.id
    }

    pub fn unique_name(&self) -> &OwnedUniqueName {
        &self.unique_name
    }

    /// The user of the client. Its connection is charged to this user.
    pub fn user(&self) -> &User {
        self.connection.user()
    }

    pub fn match_rules(&self) -> &MatchRules {
        &self.match_rules
    }

    pub fn listen_cancellation(&self) -> EventListener {
        self.canceled.0.listen()
    }

    /// Queue `msg`, which takes `amounts` to keep, for the client, on behalf of the user `sender`.
    /// A monitor gets it as a monitor.
    ///
    /// # Errors
    ///
    /// Same as [`Connection::queue`].
    pub(crate) fn queue(
        &self,
        msg: &Message,
        amounts: Resources,
        sender: &User,
    ) -> Result<(), Refusal> {
        if self.is_monitor {
            self.connection.queue_monitored(msg, amounts, sender)
        } else {
            self.connection.queue(msg, amounts, sender)
        }
    }

    /// Pause the client while the bus hands over.
    ///
    /// Pausing makes the task that serves the client finish the messages that it already took, and
    /// then give the reader of the client's messages back. From then on, the bus writes to the
    /// client only what its socket takes at once, and the rest goes along with the hand-over of its
    /// connection ([`Connection::pause`]).
    #[cfg(target_os = "linux")]
    pub(crate) fn pause(&self) {
        self.connection.pause();
        self.notify_canceled();
    }

    /// The reader of the client's messages, if the task that served the client gave it back when
    /// the bus paused to hand over. That task may have served the client as a peer or as the
    /// monitor that the peer became.
    #[cfg(target_os = "linux")]
    pub(crate) fn paused(&mut self) -> &mut Option<Reader> {
        &mut self.paused
    }

    /// The client's match rules, which this takes from the client, to hand them over.
    #[cfg(target_os = "linux")]
    pub(crate) fn take_match_rules(&mut self) -> MatchRules {
        mem::take(&mut self.match_rules)
    }

    /// The hand-over of the client's connection, with the unread bytes of the client's reader.
    ///
    /// This takes the client. The task that served the client gave the reader back when the bus
    /// paused. The unread bytes are those that the reader read and the bus didn't take. There is
    /// no hand-over if the task didn't give the reader back, if the bus is disconnecting the
    /// client, or if the connection fails to be handed over, which disconnects the client.
    ///
    /// Nothing but the client holds its connection once the bus is paused, since no task writes to
    /// the client then. A connection that something else still holds can't go to the next instance:
    /// the bus closes it, which disconnects the client.
    #[cfg(target_os = "linux")]
    pub(crate) fn hand_over(self) -> Option<Handover> {
        let reader = self.paused?;
        let connection = match Rc::try_unwrap(self.connection) {
            Ok(connection) => connection,
            Err(connection) => {
                warn!(
                    "Disconnecting `{}`, as its connection is still in use as the bus hands it \
                     over",
                    connection.unique_name()
                );
                connection.close();

                return None;
            }
        };

        connection.hand_over(reader)
    }

    /// Create the client numbered `id` on `connection`. The client goes by the unique name of the
    /// connection, and the bus sends messages to the client through the connection. The client has
    /// `match_rules`.
    pub(super) fn new(connection: Rc<Connection>, id: usize, match_rules: MatchRules) -> Self {
        Self {
            unique_name: connection.unique_name().clone(),
            connection,
            id,
            is_monitor: false,
            match_rules,
            canceled: Canceled::default(),
            #[cfg(target_os = "linux")]
            paused: None,
        }
    }

    /// Note that the client, a peer until then, is a monitor now. It gets what the bus queues for
    /// it from now on as a monitor.
    pub(super) fn set_monitor(&mut self) {
        self.is_monitor = true;
    }

    /// The client's match rules, as a mutable reference.
    pub(super) fn match_rules_mut(&mut self) -> &mut MatchRules {
        &mut self.match_rules
    }

    /// Notify [`Client::listen_cancellation`]'s listeners when the client leaves, becomes a monitor
    /// or pauses, so that the task that serves the client checks why.
    pub(super) fn notify_canceled(&self) {
        self.canceled.0.notify(usize::MAX);
    }
}

/// The unique name of the client numbered `id`.
pub(crate) fn unique_name(id: usize) -> OwnedUniqueName {
    OwnedUniqueName::try_from(format!(":busd.{id}")).unwrap()
}

/// The cancellation of the task that serves a client.
///
/// It is also notified when the client goes.
#[derive(Debug, Default)]
struct Canceled(Event);

impl Drop for Canceled {
    fn drop(&mut self) {
        self.0.notify(usize::MAX);
    }
}
