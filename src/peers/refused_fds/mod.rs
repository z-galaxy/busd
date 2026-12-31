//! What the bus does about the messages whose file descriptors Linux refuses to pass.

use std::num::NonZeroU32;

use zbus::{message::Type, Message};

use super::{forward::expects_reply, pending_calls::PendingCall, Peers, Routing};
use crate::{connection::Dropped, fdo, peer::unique_name, warn};

impl Peers {
    /// What the connection of the client numbered `id` calls with each message that the client
    /// doesn't get because Linux refuses its file descriptors: see [`Connection::on_fds_refused`].
    ///
    /// Such a message can leave a client waiting for a reply that can't come. That is the caller if
    /// the message is a call, and the client itself if the message is a reply. The bus sends that
    /// client an error in place of the reply. dbus-daemon drops the message too, but tells nobody.
    ///
    /// [`Connection::on_fds_refused`]: crate::connection::Connection::on_fds_refused
    pub(super) fn on_fds_refused(&self, id: usize) -> impl Fn(Dropped<'_>) + 'static {
        // The peers hold the connection, so the connection can't hold the peers.
        let peers = self.downgrade();

        move |dropped| {
            if let Some(peers) = peers.upgrade() {
                peers.fail_unanswered(id, dropped);
            }
        }
    }

    /// Send an error to the client that waits for a reply in vain because the client numbered
    /// `recipient` doesn't get the `dropped` message, if there is one.
    fn fail_unanswered(&self, recipient: usize, dropped: Dropped<'_>) {
        let msg = dropped.message();
        if let Some(serial) = answered(msg) {
            let Some(error) = error(recipient, serial) else {
                return;
            };
            // The client may have shut its writes down since the bus queued the reply, or become a
            // monitor. It is no longer a peer then, but it still gets the replies that are queued,
            // and in their order.
            dropped.replace(error.clone());
            self.send_to_monitors(&error, recipient);

            return;
        }
        let unanswered = self.routing_mut().take_unanswered(recipient, msg);
        if let Some(error) = unanswered.and_then(|(caller, serial)| error(caller, serial)) {
            self.send_from_bus(&[error]);
        }
    }
}

impl Routing {
    /// The call that gets no reply because the client numbered `recipient` doesn't get `msg`: the
    /// number of its caller, and its serial.
    ///
    /// The bus keeps no record of that call any more. So its caller can use the serial again.
    ///
    /// There is no such call if `msg` is no call, if it expects no reply, or if the bus has ended
    /// the call already.
    fn take_unanswered(&mut self, recipient: usize, msg: &Message) -> Option<(usize, NonZeroU32)> {
        if !expects_reply(msg) {
            return None;
        }
        let caller = self.peers.get(msg.header().sender()?.as_str())?;
        let caller = caller.client().id();
        let serial = msg.primary_header().serial_num();
        let call = PendingCall {
            caller,
            callee: recipient,
            serial,
        };

        self.pending_calls.remove(&call).then_some((caller, serial))
    }
}

/// The serial of the call that `msg` answers, if `msg` is a reply.
fn answered(msg: &Message) -> Option<NonZeroU32> {
    match msg.message_type() {
        Type::MethodReturn | Type::Error => msg.header().reply_serial(),
        Type::MethodCall | Type::Signal => None,
    }
}

/// The error of the bus to the client numbered `caller`, in place of the reply to its call with
/// `serial`.
fn error(caller: usize, serial: NonZeroU32) -> Option<Message> {
    let name = "org.freedesktop.DBus.Error.LimitsExceeded";

    Message::error_for_serial(unique_name(caller), serial, name)
        .sender(fdo::BUS_NAME)
        .build(&"Too many file descriptors are in flight")
        .inspect_err(|e| warn!("Failed to build the error for a call that gets no reply: {e}"))
        .ok()
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
