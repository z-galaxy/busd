//! The bus's end of the connections of its clients.
//!
//! It holds:
//!
//! - the handshake that opens a client's connection ([`Connection::accept`]);
//! - the reader of a client's messages ([`Reader`]);
//! - the bus's writes to a client ([`Connection`]);
//! - on Linux, the hand-over of a client's connection to the next instance, and its take-over from
//!   the previous instance, in `Handover`.

#[cfg(target_os = "linux")]
pub mod handover;
#[cfg(target_os = "linux")]
pub use handover::Handover;
mod handshake;
mod read;
pub use read::Reader;
mod sender;
mod socket;
pub(crate) use socket::num_queued;
mod write;

use std::{
    cell::{Cell, RefCell, RefMut},
    fmt, io,
    os::fd::AsFd,
    rc::Rc,
};

use zbus::{names::OwnedUniqueName, Message, OwnedGuid};
use zruntime::{net::unix::UnixStream, spawn_local, yield_now, Local, Task};

use crate::{
    debug, runtime,
    user::{Charge, QuotaExceeded, Resources, User},
    warn,
};
use write::{refuses_fds, Chunk, Outgoing};

/// The bus's end of a client's connection, for writing to the client.
///
/// The bus never waits for a client to read. It queues the messages for the client
/// ([`Connection::queue`]), and writes what the socket takes at once ([`Connection::flush`]). A
/// task writes the rest as the client reads. The messages go out in the order that the bus queued
/// them. On a taken-over connection, what the previous instance left to write goes out before them.
///
/// The bus charges each message to the client's user until the message is written. So it keeps only
/// so much for the clients of a user that don't read. On Linux, it charges the file descriptors of
/// a message until the client has read them, and writes nothing more to the client until then.
///
/// The task that writes the rest keeps the connection. So a client that only shuts its writes down
/// still gets what the bus queued for it before, unless the bus hands over before it wrote all of
/// that. The bus takes such a client for one that went, and hands nothing of it over.
///
/// If a write to the client fails, the bus disconnects the client. The bus then writes nothing more
/// to the client, drops what is left to write, and shuts the socket down. The client's reader then
/// yields what the socket still holds, which the client sent before, and then EOF. The bus does the
/// same to a client whose connection it closes ([`Connection::close`]). On Linux, the connection
/// stays, and counts for the client's user, for as long as the client has file descriptors to read
/// and doesn't close its end.
///
/// If Linux refuses to pass the file descriptors of a message, the bus drops that message, and the
/// client stays connected. [`Connection::on_fds_refused`] lets the bus act on it, and send another
/// message in its place.
#[derive(Debug)]
pub struct Connection {
    socket: Rc<UnixStream<Local>>,
    unique_name: OwnedUniqueName,
    /// The charge for the connection itself, to the user of the client: see
    /// [`Connection::RESOURCES`].
    charge: Charge,
    fd_passing: bool,
    /// What is left to write to the client. The client's [`Reader`] shares it.
    outgoing: Rc<RefCell<Outgoing>>,
    /// Whether the bus is to flush the connection: see [`Connection::set_flush_due`].
    flush_due: Cell<bool>,
    /// The task that writes what is left as the client reads, once the socket didn't take all of
    /// it at once.
    ///
    /// The task ends once nothing is left to write. On Linux, the client also has to have read the
    /// file descriptors that it got.
    writer: RefCell<Option<Task<(), Local>>>,
    /// What the task calls with each message that it drops: see [`Connection::on_fds_refused`].
    on_fds_refused: OnFdsRefused,
    /// Whether the bus pauses to hand over, so that no such task writes the rest.
    #[cfg(target_os = "linux")]
    paused: Cell<bool>,
}

impl Connection {
    /// What the bus keeps for each connection, whatever its client does: its file descriptors, and
    /// about as much memory as this.
    ///
    /// Most of the memory is the buffer of the [`Reader`].
    ///
    /// The file descriptors are the socket and, on Linux, one that refers to the client's process
    /// ([`ConnectionCredentials::process_fd`]). Linux before 6.5 gives the bus none of the latter,
    /// but it counts there too.
    ///
    /// What waits for the client, and what the client sent of a message that isn't whole yet, come
    /// on top.
    ///
    /// [`ConnectionCredentials::process_fd`]: zbus::fdo::ConnectionCredentials::process_fd
    pub const RESOURCES: Resources = Resources {
        num_bytes: read::LARGE_BUFFER_SIZE + 4 * 1024,
        num_fds: if cfg!(target_os = "linux") { 2 } else { 1 },
        num_objects: 1,
        ..Resources::NONE
    };

    /// The two halves of the connection of a client that connected on `socket`, once the client has
    /// authenticated.
    ///
    /// The client authenticates to the bus of `guid` as the user `uid` that its socket reports,
    /// with the `EXTERNAL` mechanism, as with zbus's server. What the client sends after `BEGIN` is
    /// the start of its first message, and the `Reader` yields that first. The client goes by
    /// `unique_name`.
    ///
    /// `charge` charges the connection to the user that it is accounted to, for as long as the
    /// connection lasts: see [`Connection::RESOURCES`]. The `Reader` charges what it keeps to the
    /// same user.
    ///
    /// The socket goes on the `LocalRuntime` that runs the calling code.
    ///
    /// # Errors
    ///
    /// Fails if the calling thread runs no `LocalRuntime`, if the runtime can't watch the socket,
    /// or if the handshake fails, such as on a line that holds no command of the protocol, or on
    /// EOF before `BEGIN`.
    pub async fn accept(
        socket: std::os::unix::net::UnixStream,
        guid: &OwnedGuid,
        uid: u32,
        unique_name: OwnedUniqueName,
        charge: Charge,
    ) -> zbus::Result<(Reader, Self)> {
        #[cfg(target_os = "linux")]
        socket::read_urgent_data(&socket)?;
        let socket = Rc::new(UnixStream::from_std(&runtime::local()?, socket)?);
        let mut reader = Reader::new(socket, charge.user().clone());
        let fd_passing = reader.authenticate(guid, uid).await?;
        let connection = Self::new(&reader, unique_name, fd_passing, charge);

        Ok((reader, connection))
    }

    /// The two halves of a connection that the previous instance handed over in `handover`.
    ///
    /// The `Reader` yields the unread bytes that the previous instance handed over before what it
    /// reads itself. The `Connection` holds what the previous instance left to write. That goes out
    /// before anything else once the connection is flushed ([`Connection::flush`]). The client goes
    /// by `unique_name`.
    ///
    /// The connection is charged to `user`, and so is what the `Reader` keeps, what is left to
    /// write, and the file descriptors that the client may have yet to read, whatever the quota of
    /// `user`.
    ///
    /// The socket goes on the `LocalRuntime` that runs the calling code.
    ///
    /// # Errors
    ///
    /// Fails if the calling thread runs no `LocalRuntime`, or if the runtime can't watch the
    /// socket.
    #[cfg(target_os = "linux")]
    pub fn taken_over(
        handover: Handover,
        unique_name: OwnedUniqueName,
        user: &User,
    ) -> io::Result<(Reader, Self)> {
        let Handover {
            socket,
            fd_passing,
            unread,
            undelivered,
        } = handover;
        let socket = std::os::unix::net::UnixStream::from(socket);
        let socket = Rc::new(UnixStream::from_std(&runtime::local()?, socket)?);
        let outgoing = Outgoing::taken_over(undelivered, user);
        let reader = Reader::taken_over(socket, outgoing, user.clone(), unread);
        let charge = user.charge_taken_over(user.uid(), Self::RESOURCES);
        let connection = Self::new(&reader, unique_name, fd_passing, charge);

        Ok((reader, connection))
    }

    /// The connection of the client whose messages `reader` reads.
    ///
    /// The client goes by `unique_name`, and takes file descriptors if `fd_passing`. `charge`
    /// charges the connection to its user.
    pub fn new(
        reader: &Reader,
        unique_name: OwnedUniqueName,
        fd_passing: bool,
        charge: Charge,
    ) -> Self {
        Self {
            socket: reader.socket.clone(),
            unique_name,
            charge,
            fd_passing,
            outgoing: reader.outgoing.clone(),
            flush_due: Cell::new(false),
            writer: RefCell::new(None),
            on_fds_refused: OnFdsRefused(Box::new(|_| ())),
            #[cfg(target_os = "linux")]
            paused: Cell::new(false),
        }
    }

    /// The same connection, which calls `f` with each message for the client that it drops because
    /// Linux refuses to pass the file descriptors of the message. This leaves out what the client
    /// gets as a monitor.
    ///
    /// The task that writes to the client as it reads calls `f`, so `f` can have the bus send
    /// messages, even to this client.
    pub fn on_fds_refused<F>(self, f: F) -> Self
    where
        F: Fn(Dropped<'_>) + 'static,
    {
        Self {
            on_fds_refused: OnFdsRefused(Box::new(f)),
            ..self
        }
    }

    /// Queue `msg` for the client, after the messages that are queued already.
    ///
    /// The caller has to [`flush`](Self::flush) the connection once it is done queueing messages.
    ///
    /// The bus keeps the message for the client's user, on behalf of the user `sender`, until it is
    /// written. That takes `amounts`. On Linux, its file descriptors count until the client has
    /// read them. This drops the message if the bus is disconnecting the client.
    ///
    /// # Errors
    ///
    /// Fails if the message has file descriptors that the client can't take, or if the user
    /// `sender` has as much of what the bus may keep for the client's user as it may.
    pub fn queue(&self, msg: &Message, amounts: Resources, sender: &User) -> Result<(), Refusal> {
        self.queue_chunk(Chunk::Message(msg.clone()), amounts, sender)
    }

    /// Queue `msg` for the client, which gets it as a monitor. Otherwise, this does the same as
    /// [`queue`](Self::queue).
    ///
    /// # Errors
    ///
    /// Same as [`queue`](Self::queue).
    pub fn queue_monitored(
        &self,
        msg: &Message,
        amounts: Resources,
        sender: &User,
    ) -> Result<(), Refusal> {
        self.queue_chunk(Chunk::Monitored(msg.clone()), amounts, sender)
    }

    /// Note that the bus is to flush the connection, and return whether this is new.
    ///
    /// The next [`flush`](Self::flush) takes the note back.
    pub fn set_flush_due(&self) -> bool {
        !self.flush_due.replace(true)
    }

    /// Write some of what is left to write now, if the socket takes it, and the rest as the client
    /// reads, in a task of its own.
    ///
    /// This writes even while that task waits for the client to read. Linux only wakes the task up
    /// once the client has read most of what the socket holds, but the socket takes more before
    /// that. A flush also writes more than a batch of small messages without file descriptors adds.
    /// So less and less is left of those for a client that reads fast, however many of them the bus
    /// forwards to it. A flush can write less than a batch of other messages adds. The task writes
    /// what is left of them.
    ///
    /// The task keeps the connection until it is done, even if the client goes meanwhile. While the
    /// connection is paused, there is no such task, and the rest stays for the hand-over.
    ///
    /// If Linux refuses to pass the file descriptors of a message, that message is a part of the
    /// rest too. The task drops it if Linux refuses its file descriptors again.
    ///
    /// If a write fails in another way, the bus disconnects the client.
    pub fn flush(self: &Rc<Self>) {
        self.flush_due.set(false);
        let written = self.outgoing().write(self.socket.as_fd());
        match written {
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || refuses_fds(&e) => (),
            Err(e) => self.write_failed(&e),
        }
        if self.outgoing().is_done() {
            return;
        }
        #[cfg(target_os = "linux")]
        if self.paused.get() {
            return;
        }
        let mut writer = self.writer.borrow_mut();
        if writer.as_ref().is_some_and(|w| !w.is_finished()) {
            return;
        }
        let connection = self.clone();
        *writer = Some(spawn_local(async move { connection.write_rest().await }));
    }

    /// From now on, write only what the socket takes at once, and leave the rest for the
    /// connection's hand-over.
    #[cfg(target_os = "linux")]
    pub fn pause(&self) {
        self.paused.set(true);
        // Dropping the task ends it.
        let _ = self.writer.take();
    }

    /// The hand-over of the connection to the next instance, with the unread bytes of `reader`, the
    /// client's reader.
    ///
    /// This takes the connection and the reader, so the bus writes nothing more to the client, and
    /// reads nothing more from it. The socket closes with them, so the hand-over holds a duplicate
    /// of it. It also holds the unread bytes of `reader`, and what is left to write to the client,
    /// with the file descriptors of both, and whether the kernel dropped file descriptors that came
    /// in over the socket.
    ///
    /// There is no hand-over if the bus is disconnecting the client, or if the client's socket
    /// fails to be duplicated. The socket closes then, which disconnects the client.
    #[cfg(target_os = "linux")]
    pub fn hand_over(self, reader: Reader) -> Option<Handover> {
        let outgoing = self.outgoing.replace(Outgoing::new());
        if outgoing.disconnecting {
            debug!(
                "Leaving `{}` out of the hand-over, as the bus is disconnecting it",
                self.unique_name
            );

            return None;
        }
        let socket = match self.socket.as_fd().try_clone_to_owned() {
            Ok(socket) => socket,
            Err(e) => {
                warn!(
                    "Disconnecting `{}`, as its connection failed to be handed over: {e}",
                    self.unique_name
                );

                return None;
            }
        };

        Some(Handover {
            socket,
            fd_passing: self.fd_passing,
            unread: reader.into_unread(),
            undelivered: outgoing.into_undelivered(),
        })
    }

    /// Disconnect the client: write nothing more to it, drop what is left to write, and shut its
    /// socket down. The client's reader then yields what the socket still holds, which the client
    /// sent before, and then EOF.
    ///
    /// This does nothing if the bus is disconnecting the client already.
    pub fn close(&self) {
        if !self.outgoing().disconnect(&self.socket) {
            return;
        }
        if self.outgoing().is_done() {
            // Dropping the task ends it.
            let _ = self.writer.take();
        }
    }

    /// Whether the bus is disconnecting the client because a write to it failed, or because the bus
    /// closed the connection.
    #[cfg(target_os = "linux")]
    pub fn is_disconnecting(&self) -> bool {
        self.outgoing().disconnecting
    }

    /// Whether nothing is left to write to the client. On Linux, the client also has to have read
    /// the file descriptors that it got.
    pub fn is_done_writing(&self) -> bool {
        self.outgoing().is_done()
    }

    /// What the bus keeps for what is left to write to the client, as far as closing the connection
    /// frees it.
    ///
    /// On Linux, the file descriptors of a partly written message don't count. The bus charges them
    /// until the client reads them.
    pub fn queued(&self) -> Resources {
        self.outgoing().queued()
    }

    /// How many bytes are left to write to the client.
    #[cfg(target_os = "linux")]
    pub fn unwritten_len(&self) -> usize {
        self.outgoing().unwritten_len()
    }

    /// The unique name of the client.
    pub fn unique_name(&self) -> &OwnedUniqueName {
        &self.unique_name
    }

    /// The user of the client. The connection is charged to this user.
    pub fn user(&self) -> &User {
        self.charge.user()
    }

    /// Queue `chunk`, which takes `amounts` to keep, for the client, on behalf of the user
    /// `sender`: see [`Connection::queue`].
    fn queue_chunk(&self, chunk: Chunk, amounts: Resources, sender: &User) -> Result<(), Refusal> {
        debug_assert_eq!(amounts, chunk.resources(), "the amounts of another message");
        if !self.takes(&chunk) {
            return Err(Refusal::UnexpectedFds);
        }
        // To make room for the message, this may write to the client. If that fails, the bus
        // disconnects the client. So the look at the queue comes after this.
        let charge = self.user().charge(sender, amounts);
        let mut outgoing = self.outgoing();
        if outgoing.disconnecting {
            return Ok(());
        }
        outgoing.push(chunk, charge?);

        Ok(())
    }

    /// Whether the client can take the file descriptors of `chunk`, if any. A client that didn't
    /// negotiate passing them takes none.
    fn takes(&self, chunk: &Chunk) -> bool {
        let takes = self.fd_passing || !chunk.carries_fds();
        if !takes {
            debug!(
                "`{}` takes no file descriptors, so it doesn't get {chunk:?}",
                self.unique_name
            );
        }

        takes
    }

    /// Write what is left to write as the client reads, until nothing is left. On Linux, this also
    /// waits until the client has read the file descriptors that it got.
    ///
    /// This drops the messages whose file descriptors Linux refuses to pass. If a write fails in
    /// another way, the bus disconnects the client.
    async fn write_rest(&self) {
        loop {
            let written = self
                .socket
                .write_with(|stream| self.outgoing().write(stream.as_fd()))
                .await;
            match written {
                Ok(true) => return,
                // The client reads as fast as the bus writes. The others have their turn before the
                // bus goes on.
                Ok(false) => yield_now().await,
                // The bus writes nothing any more, so it was the wait for the client that failed.
                // Another one would fail too.
                Err(_) if self.outgoing().disconnecting => return,
                Err(e) if refuses_fds(&e) => {
                    self.drop_refused(&e);
                    yield_now().await;
                }
                Err(e) => self.write_failed(&e),
            }
        }
    }

    /// Drop the first message that is left to write, because Linux refused to pass its file
    /// descriptors with `error`.
    fn drop_refused(&self, error: &io::Error) {
        // The bus lets go of the message and of its charge first, since `on_fds_refused` can have
        // it queue another one for the client.
        let Some(refused) = self.outgoing().pop().map(|(chunk, _)| chunk) else {
            return;
        };
        warn!(
            "Dropping a message for `{}`, as Linux refuses its {} file descriptors: {error}",
            self.unique_name,
            refused.fds().len()
        );
        if let Chunk::Message(msg) = refused {
            (self.on_fds_refused.0)(Dropped {
                connection: self,
                msg,
            });
        }
    }

    /// Disconnect the client because a write to it failed with `error`.
    fn write_failed(&self, error: &io::Error) {
        debug!(
            "Disconnecting `{}`, as a write to it failed: {error}",
            self.unique_name
        );
        self.close();
    }

    /// What is left to write to the client.
    fn outgoing(&self) -> RefMut<'_, Outgoing> {
        self.outgoing.borrow_mut()
    }
}

/// A message that the bus dropped because Linux refuses to pass its file descriptors: see
/// [`Connection::on_fds_refused`].
#[derive(Debug)]
pub struct Dropped<'c> {
    connection: &'c Connection,
    msg: Message,
}

impl Dropped<'_> {
    /// The message.
    pub fn message(&self) -> &Message {
        &self.msg
    }

    /// Queue `msg` for the client in the place of this message, before those that are queued
    /// already.
    ///
    /// The bus must have written nothing to the client since it dropped this message. So call this
    /// before you have the bus send anything.
    ///
    /// The bus keeps `msg` for the client's user, whatever the quota of that user.
    pub fn replace(self, msg: Message) {
        let user = self.connection.user();
        let chunk = Chunk::Message(msg);
        let charge = user.count(user.uid(), chunk.resources());
        self.connection.outgoing().push_front(chunk, charge);
    }
}

/// What a connection calls with the messages whose file descriptors Linux refuses to pass: see
/// [`Connection::on_fds_refused`].
struct OnFdsRefused(Box<dyn Fn(Dropped<'_>)>);

impl fmt::Debug for OnFdsRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnFdsRefused")
    }
}

/// Why the bus can't queue a message for a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The message has file descriptors, and the client didn't negotiate passing them.
    UnexpectedFds,
    /// The bus keeps as much for the client's user, on behalf of the user of the sender, as it
    /// may.
    QuotaExceeded(QuotaExceeded),
}

impl From<QuotaExceeded> for Refusal {
    fn from(error: QuotaExceeded) -> Self {
        Self::QuotaExceeded(error)
    }
}

#[cfg(test)]
mod tests;
