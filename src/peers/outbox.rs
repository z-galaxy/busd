use std::{cell::RefCell, rc::Rc};

use zbus::Message;

use crate::{
    capacity,
    connection::{Connection, Refusal},
    peer::Client,
    user::User,
    warn,
};

/// The connections of the recipients of a batch, for the bus to write to.
///
/// The bus queues each message of a batch for each of its recipients, and only then writes to them.
/// So each recipient gets its messages of the batch in as few writes as its socket takes. Until
/// then, the messages count for the users of their recipients, even if the recipients read. So the
/// bus also writes before it refuses to keep more for a user: see [`Users::with_make_room`].
///
/// The messages that are left to write from before count in the same way. On Linux, so do the file
/// descriptors that a recipient has read since the bus last wrote to it. So a recipient is in the
/// outbox before the bus queues a message for it.
///
/// All batches go through the same outbox, one after the other. So the outbox doesn't allocate for
/// each batch, unless its batches go to many recipients.
///
/// [`Users::with_make_room`]: crate::user::Users::with_make_room
#[derive(Debug, Default)]
pub(super) struct Outbox(RefCell<Vec<Rc<Connection>>>);

impl Outbox {
    /// Queue `msg` for `client`, on behalf of the user `sender`.
    ///
    /// # Errors
    ///
    /// Same as [`Connection::queue`].
    pub(super) fn queue(
        &self,
        client: &Client,
        msg: &Message,
        sender: &User,
    ) -> Result<(), Refusal> {
        self.add(client);
        client.connection().queue(msg, sender)?;
        // If the bus had to make room for `msg`, it emptied the outbox.
        self.add(client);

        Ok(())
    }

    /// Have the next flush write to `client`.
    pub(super) fn add(&self, client: &Client) {
        let connection = client.connection();
        if connection.set_flush_due() {
            self.0.borrow_mut().push(connection.clone());
        }
    }

    /// Queue `msg` for `client`, on behalf of the client's own user.
    ///
    /// The bus sends a client this way what the client asked for, such as the replies to its calls
    /// and the signals that it subscribed to. As dbus-broker does, the bus disconnects the client
    /// if it can't keep the message for the client's user, since the client would miss it
    /// otherwise.
    ///
    /// A client that can't take the file descriptors of `msg` doesn't get it.
    pub(super) fn queue_own(&self, client: &Client, msg: &Message) {
        match self.queue(client, msg, client.user()) {
            Ok(()) | Err(Refusal::UnexpectedFds) => (),
            Err(Refusal::QuotaExceeded(_)) => {
                warn!(
                    "Disconnecting `{}`, as the bus can't keep {msg:?} for it",
                    client.unique_name()
                );
                client.connection().close();
            }
        }
    }

    /// Write to each recipient what the bus queued for it.
    ///
    /// The outbox lets go of the connections right away. The next batch may be a long time coming,
    /// and a connection stays open for as long as anything holds it.
    pub(super) fn flush(&self) {
        let mut connections = self.0.take();
        for connection in connections.drain(..) {
            connection.flush();
        }
        if let Some(capacity) = capacity::shrunk(connections.capacity(), 0) {
            connections.shrink_to(capacity);
        }
        let queued = self.0.replace(connections);
        debug_assert!(queued.is_empty(), "the bus queued messages during a flush");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::net::UnixStream;

    use anyhow::Result;
    use ntest::timeout;
    use zbus::wire::Fd;
    use zruntime::unblock;

    use super::*;
    use crate::{
        testing::{path_of, with_max_per_user, RawClient},
        user::Resources,
    };

    /// Before the bus refuses to keep a message, it writes what is left for the recipient from
    /// before. The client may have read since the bus last wrote to it, and the task that writes
    /// what is left may have yet to have its turn.
    #[test]
    #[timeout(30000)]
    fn recipient_that_just_read() {
        let msg = Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
            .build(&"a".repeat(1000))
            .unwrap();

        with_room_for(&msg, |send, recipient, client| {
            let mut num_sent = 0;
            while recipient.connection().unwritten_len() == 0 {
                send();
                num_sent += 1;
            }
            let mut received = client.read_available()?;
            send();
            num_sent += 1;
            received.extend(client.read_available()?);
            assert!(received.ends_with(&msg.data().repeat(num_sent)));

            Ok(())
        });
    }

    /// The same goes for the file descriptors that the client has just read.
    #[test]
    #[timeout(30000)]
    fn recipient_that_just_read_fds() {
        let (_ours, theirs) = UnixStream::pair().unwrap();
        let msg = Message::signal("/org/busd/Test", "org.busd.Test", "Sent")
            .build(&(Fd::from(&theirs), "a".repeat(1000)))
            .unwrap();

        with_room_for(&msg, |send, _, client| {
            let mut received = Vec::new();
            for _ in 0..3 {
                send();
                received.extend(client.read_available()?);
            }
            assert!(received.ends_with(&msg.data().repeat(3)));

            Ok(())
        });
    }

    /// Run `test` with a client whose user has room for the connection of the client and for `msg`.
    /// The messages that the client gets as it connects have to be no longer than `msg`.
    ///
    /// `test` gets a closure that sends `msg` to the client as the bus sends a batch, the client as
    /// the bus has it, and the client's own end. No task of the bus has a turn while `test` runs.
    fn with_room_for<F>(msg: &Message, test: F)
    where
        F: FnOnce(&dyn Fn(), &Client, &RawClient) -> Result<()>,
    {
        let mut max = Connection::RESOURCES;
        max += Resources::message(msg.data().len(), msg.data().fds().len());

        crate::testing::block_on(with_max_per_user(max, |bus| async move {
            let path = path_of(bus.address());
            let (client, name) = unblock(move || RawClient::connect(&path)).await?;
            let routing = bus.peers().routing();
            let recipient = routing.peers[&name].client();
            let outbox = &bus.peers().inner.outbox;
            let send = || {
                outbox.queue(recipient, msg, recipient.user()).unwrap();
                outbox.flush();
            };

            test(&send, recipient, &client)
        }));
    }
}
