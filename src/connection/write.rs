//! What is left to write to a client, and how the bus groups it into writes.

use std::{
    collections::VecDeque,
    io::{self, IoSlice},
    net::Shutdown,
    os::fd::{AsFd, BorrowedFd},
};

use zbus::Message;
use zruntime::{net::unix::UnixStream, Local};

use super::socket::has_unread;
#[cfg(target_os = "linux")]
use crate::user::User;
use crate::{
    capacity, debug,
    user::{Charge, Resources},
};

/// What is left to write to a client, in the order that it goes out.
#[derive(Debug)]
pub(super) struct Outgoing {
    /// What is left to write, oldest first, with the charge of each chunk to the client's user.
    pub(super) chunks: VecDeque<(Chunk, Charge)>,
    /// The sum of the charges of `chunks`.
    queued: Resources,
    /// How much of the first chunk is written.
    pub(super) front_written: usize,
    /// The charge of the file descriptors of the last message with any that the bus wrote, for as
    /// long as the client may have yet to read them. Only Linux tells when that is over. On other
    /// platforms, there is never such a charge.
    pub(super) fds_in_flight: Option<Charge>,
    /// Whether the bus stopped writing to the client for good, because a write failed or because
    /// the bus closed the connection.
    pub(super) disconnecting: bool,
}

impl Outgoing {
    /// Nothing to write, to a client that the bus writes to.
    pub(super) fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            queued: Resources::NONE,
            front_written: 0,
            fds_in_flight: None,
            disconnecting: false,
        }
    }

    /// What the previous instance had yet to deliver to a client, to write before anything else.
    ///
    /// All of it is charged to `user`, the user of the client, whatever the quota of `user`. The
    /// bus keeps each part of it on behalf of the same user as the previous instance did. That
    /// instance charged all bytes of a partly written message. Only the bytes that are left of it
    /// count here. Its file descriptors went along with its first byte, and still count until the
    /// client has read them.
    #[cfg(target_os = "linux")]
    pub(super) fn taken_over(undelivered: Undelivered, user: &User) -> Self {
        let Undelivered {
            rest,
            kept,
            fds_in_flight,
        } = undelivered;
        let mut outgoing = Self::new();
        let rest = rest.map(|(rest, actor)| (Chunk::Rest(rest), actor));
        for (chunk, actor) in rest.into_iter().chain(kept) {
            let charge = user.charge_taken_over(actor, chunk.resources());
            outgoing.push(chunk, charge);
        }
        outgoing.fds_in_flight = fds_in_flight
            .map(|(num_fds, actor)| user.charge_taken_over(actor, Resources::fds(num_fds)));

        outgoing
    }

    /// What the client has yet to get, for the next instance to deliver.
    #[cfg(target_os = "linux")]
    pub(super) fn into_undelivered(self) -> Undelivered {
        let fds_in_flight = self
            .fds_in_flight
            .as_ref()
            .or(self.front_in_flight())
            .map(|charge| (charge.amounts().num_fds, charge.actor()));
        let Self {
            mut chunks,
            front_written: written,
            ..
        } = self;
        let rest = match chunks.pop_front() {
            Some((Chunk::Rest(mut rest), charge)) => {
                rest.drain(..written);

                Some((rest, charge.actor()))
            }
            Some((Chunk::Message(msg) | Chunk::Monitored(msg), charge)) if written > 0 => {
                Some((msg.data().bytes()[written..].to_vec(), charge.actor()))
            }
            Some(front) => {
                chunks.push_front(front);

                None
            }
            None => None,
        };
        // Only the first chunk is ever the rest of a message.
        let kept = chunks
            .into_iter()
            .map(|(chunk, charge)| (chunk, charge.actor()))
            .collect();

        Undelivered {
            rest,
            kept,
            fds_in_flight,
        }
    }

    /// Add `chunk` to the end of the queue. Its charge to the client's user is `charge`.
    pub(super) fn push(&mut self, chunk: Chunk, charge: Charge) {
        self.queued += charge.amounts();
        self.chunks.push_back((chunk, charge));
    }

    /// Add `chunk` to the front of the queue. Its charge to the client's user is `charge`.
    ///
    /// The chunk that was the first until then has to be unwritten, or it would be cut in two.
    pub(super) fn push_front(&mut self, chunk: Chunk, charge: Charge) {
        debug_assert_eq!(self.front_written, 0, "the first chunk is partly written");
        self.queued += charge.amounts();
        self.chunks.push_front((chunk, charge));
    }

    /// Write to `socket`, that of the client, what it takes now, from the front of the queue, and
    /// return whether that is all: see [`Outgoing::is_done`].
    ///
    /// The chunks go in writes as [`Outgoing::next_write`] groups them, in up to
    /// [`WRITES_PER_TURN`] writes. This fails with [`io::ErrorKind::WouldBlock`] once the socket
    /// takes no more, even if the socket took some of the chunks, and with the error of a write
    /// that fails.
    ///
    /// Linux limits how many file descriptors a user without privileges may have on their way to
    /// their receivers, in all of its processes together. So on Linux, the bus keeps charging those
    /// of a message to the user of the client until the client has read them. As in dbus-broker,
    /// nothing goes out after such a message until then, and this fails with
    /// [`io::ErrorKind::WouldBlock`]. Linux only tells whether the client read everything, so the
    /// bus would learn of it later if the client had more to read.
    ///
    /// Linux can still refuse the file descriptors of a message, whatever the client did, since
    /// other processes of the user of the bus count too. This then fails with an error that
    /// [`refuses_fds`] tells from the others. The message stays at the front of the queue, for the
    /// caller to drop it or to try again.
    pub(super) fn write(&mut self, socket: BorrowedFd<'_>) -> io::Result<bool> {
        let socket = zocket::Socket::new(socket);
        for _ in 0..WRITES_PER_TURN {
            self.release_read_fds(socket.as_fd());
            if self.fds_in_flight.is_some() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let Some((front, _)) = self.chunks.front() else {
                break;
            };
            let (len, with_fds) = self.next_write();
            let mut bufs = [IoSlice::new(&[]); MESSAGES_PER_WRITE];
            for (i, (buf, (chunk, _))) in bufs.iter_mut().zip(&self.chunks).take(len).enumerate() {
                let from = if i == 0 { self.front_written } else { 0 };
                let bytes = &chunk.bytes()[from..];
                *buf = IoSlice::new(&bytes[..bytes.len().min(MESSAGE_BYTES_PER_WRITE)]);
            }
            let fds: Vec<_> = if with_fds {
                front.fds().collect()
            } else {
                Vec::new()
            };
            let msg = zocket::Message::vectored(&bufs[..len]).with_fds(&fds);
            let sent = match socket.send(&msg) {
                Ok(sent) => sent,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            self.advance(sent);
        }

        Ok(self.is_done())
    }

    /// Whether nothing is left to write. On Linux, the client also has to have read the file
    /// descriptors that it got.
    pub(super) fn is_done(&self) -> bool {
        self.chunks.is_empty() && self.fds_in_flight.is_none()
    }

    /// Disconnect the client at the other end of `socket`, and return whether this did.
    ///
    /// The bus then writes nothing more, drops what is left to write, file descriptors and all, and
    /// shuts the socket down. The client can still read the file descriptors that it got. So on
    /// Linux, those still count, unless the client closed its end. This does nothing if the bus is
    /// disconnecting the client already.
    pub(super) fn disconnect(&mut self, socket: &UnixStream<Local>) -> bool {
        if self.disconnecting {
            return false;
        }
        self.disconnecting = true;
        if self.front_written > 0 {
            self.pop_written();
        }
        self.chunks = VecDeque::new();
        self.queued = Resources::NONE;
        self.release_read_fds(socket.as_fd());
        if let Err(e) = socket.shutdown(Shutdown::Both) {
            debug!("Failed to shut the socket of a client down: {e}");
        }

        true
    }

    /// What the bus keeps for what is left to write, as far as [`Outgoing::disconnect`] frees it.
    ///
    /// On Linux, the file descriptors of a partly written message don't count. They stay charged
    /// until the client reads them, even if the bus stops writing.
    pub(super) fn queued(&self) -> Resources {
        let mut queued = self.queued;
        if let Some(charge) = self.front_in_flight() {
            queued -= Resources::fds(charge.amounts().num_fds);
        }

        queued
    }

    /// How many bytes are left to write.
    #[cfg(target_os = "linux")]
    pub(super) fn unwritten_len(&self) -> usize {
        let queued: usize = self
            .chunks
            .iter()
            .map(|(chunk, _)| chunk.bytes().len())
            .sum();

        queued - self.front_written
    }

    /// The chunks that the next write takes off the front of the queue: how many, from
    /// `front_written` on in the first, and whether the first one's file descriptors go along.
    ///
    /// The write groups the chunks much as zbus groups messages into writes. It starts at the front
    /// and adds the messages after it that carry no file descriptors, up to `MESSAGES_PER_WRITE`
    /// chunks in all, until it has `BYTES_PER_WRITE` bytes or more. A message with FDs goes in its
    /// own writes, and the first of those carries the FDs with the message's first byte. Some
    /// readers, dbus-broker among them, give the FDs that a read returns to the message that the
    /// read ends in. Those FDs belong to that message only if the write holds nothing else. The
    /// rest of a partly written message goes without FDs.
    ///
    /// zbus writes the rest of its partly written messages before it groups the messages after
    /// them. This regroups the rest of the front message with the messages after it, and counts
    /// only the bytes that are left of it. Either way, the bytes go out in the same order.
    pub(super) fn next_write(&self) -> (usize, bool) {
        let Some((front, _)) = self.chunks.front() else {
            return (0, false);
        };
        if front.carries_fds() {
            return (1, self.front_written == 0);
        }
        let mut bytes = front.bytes().len() - self.front_written;
        let joining = self
            .chunks
            .iter()
            .skip(1)
            .take(MESSAGES_PER_WRITE - 1)
            .take_while(|(chunk, _)| {
                let joins = bytes < BYTES_PER_WRITE && !chunk.carries_fds();
                bytes += chunk.bytes().len();

                joins
            })
            .count();

        (1 + joining, false)
    }

    /// Take the first chunk off the queue, if there is one.
    pub(super) fn pop(&mut self) -> Option<(Chunk, Charge)> {
        let (chunk, charge) = self.chunks.pop_front()?;
        self.queued -= charge.amounts();
        // A client that stops reading for a while can leave a lot of room behind.
        if let Some(capacity) = capacity::shrunk(self.chunks.capacity(), self.chunks.len()) {
            self.chunks.shrink_to(capacity);
        }

        Some((chunk, charge))
    }

    /// Stop charging the file descriptors that the client at the other end of `socket` got, if it
    /// has read them.
    fn release_read_fds(&mut self, socket: BorrowedFd<'_>) {
        if self.fds_in_flight.is_some() && !has_unread(socket) {
            self.fds_in_flight = None;
        }
    }

    /// Note that a write took `sent` more bytes off the front of the queue.
    fn advance(&mut self, mut sent: usize) {
        while let Some((front, _)) = self.chunks.front() {
            let left = front.bytes().len() - self.front_written;
            if sent < left {
                self.front_written += sent;

                return;
            }
            sent -= left;
            self.pop_written();
        }
    }

    /// The charge of the first chunk, if its file descriptors are on their way to the client.
    ///
    /// They went along with its first byte. Only Linux tells when the client has read them. On
    /// other platforms, there is never such a charge.
    fn front_in_flight(&self) -> Option<&Charge> {
        let (front, charge) = self.chunks.front()?;
        let in_flight = cfg!(target_os = "linux") && self.front_written > 0 && front.carries_fds();

        in_flight.then_some(charge)
    }

    /// Take the first chunk off the queue. It is written at least in part.
    ///
    /// The bus no longer keeps its bytes. Its file descriptors went along with its first byte. On
    /// Linux, they still count until the client has read them.
    fn pop_written(&mut self) {
        self.front_written = 0;
        self.fds_in_flight = None;
        let Some((chunk, mut charge)) = self.pop() else {
            return;
        };
        if cfg!(target_os = "linux") && chunk.carries_fds() {
            charge.release(Resources::bytes(charge.amounts().num_bytes));
            self.fds_in_flight = Some(charge);
        }
    }
}

/// What the bus has yet to deliver to a client as it hands the client's connection over.
///
/// What is left to write goes out in the order of the fields.
#[cfg(target_os = "linux")]
pub(super) struct Undelivered {
    /// The rest of a partly written message, if there is one, and the uid of the user that the bus
    /// keeps it on behalf of. The file descriptors of the message went with its first byte.
    pub(super) rest: Option<(Vec<u8>, u32)>,
    /// The whole messages, with their file descriptors, each with the uid of the user that the bus
    /// keeps it on behalf of.
    pub(super) kept: Vec<(Chunk, u32)>,
    /// How many file descriptors the bus wrote that the client may have yet to read, if any, and
    /// the uid of the user that the bus keeps them on behalf of.
    pub(super) fds_in_flight: Option<(usize, u32)>,
}

#[cfg(target_os = "linux")]
impl Undelivered {
    /// How many bytes are left to write.
    pub(super) fn num_bytes(&self) -> usize {
        let kept: usize = self.kept.iter().map(|(chunk, _)| chunk.bytes().len()).sum();

        self.rest().0.len() + kept
    }

    /// The rest of a partly written message, and the uid of the user that the bus keeps it on
    /// behalf of. The rest is empty, and the uid 0, if there is no such message.
    pub(super) fn rest(&self) -> (&[u8], u32) {
        self.rest
            .as_ref()
            .map_or((&[], 0), |(rest, actor)| (rest, *actor))
    }

    /// The file descriptors of the whole messages, in their order.
    pub(super) fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.kept.iter().flat_map(|(chunk, _)| chunk.fds())
    }
}

/// The part of one message that is left to write.
#[derive(Debug)]
pub(super) enum Chunk {
    /// A whole message for the client, with its file descriptors. They go along with its first
    /// byte.
    Message(Message),
    /// A whole message that the client gets as a monitor. The bus writes it in the same way.
    Monitored(Message),
    /// The rest of a message that the previous instance partly wrote, without its file
    /// descriptors, which went along with its first byte.
    #[cfg(target_os = "linux")]
    Rest(Vec<u8>),
}

impl Chunk {
    /// What the bus keeps for the chunk until it is written.
    pub(super) fn resources(&self) -> Resources {
        match self {
            Self::Message(msg) | Self::Monitored(msg) => Resources::of(msg, &msg.header()),
            #[cfg(target_os = "linux")]
            Self::Rest(rest) => Resources::message(rest.len(), 0),
        }
    }

    /// The bytes of the chunk.
    pub(super) fn bytes(&self) -> &[u8] {
        match self {
            Self::Message(msg) | Self::Monitored(msg) => msg.data().bytes(),
            #[cfg(target_os = "linux")]
            Self::Rest(rest) => rest,
        }
    }

    /// Whether the chunk has file descriptors, which go along with its first byte.
    pub(super) fn carries_fds(&self) -> bool {
        self.fds().len() > 0
    }

    /// The file descriptors of the chunk.
    pub(super) fn fds(&self) -> impl ExactSizeIterator<Item = BorrowedFd<'_>> {
        let fds = match self {
            Self::Message(msg) | Self::Monitored(msg) => msg.data().fds(),
            #[cfg(target_os = "linux")]
            Self::Rest(_) => &[],
        };

        fds.iter().map(AsFd::as_fd)
    }
}

/// Whether `error`, that of a write, says that Linux refuses to pass the file descriptors of the
/// message.
pub(super) fn refuses_fds(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ETOOMANYREFS)
}

/// The most chunks that one write takes, as zbus takes in one write.
///
/// Each chunk is its own buffer in the write. POSIX lets a platform limit a write to as few as
/// 16 buffers.
const MESSAGES_PER_WRITE: usize = 16;

/// How many bytes a write takes before it ends.
///
/// A write ends with the message that brings it to this or more, as zbus's writes end. Small
/// messages, which cost the most when each gets its own write, still go a dozen or more at a time.
/// A message of this size or more is the last of its write.
const BYTES_PER_WRITE: usize = 16 * 1024;

/// How many bytes of one message a write takes at most.
///
/// The kernel goes on with a write for as long as the client makes room for it. So the bus writes a
/// long message a part at a time, and the others have their turn meanwhile.
const MESSAGE_BYTES_PER_WRITE: usize = 64 * 1024;

/// How many writes the bus makes to a client in a row, before it goes on with something else.
///
/// The messages of a batch, up to [`MAX_BATCH`] of them, go in one write if they are small and have
/// no file descriptors. So each batch of such messages has the bus write more to a client than the
/// batch adds. This doesn't hold for other messages. A message of 1 MiB takes at least 16 writes,
/// and a message with file descriptors takes a write of its own. The task that writes what is left
/// ([`Connection::flush`]) writes the rest of them.
///
/// More writes in a row than these would hold the others up for long if many clients that have a
/// lot to read start to read at once.
///
/// [`Connection::flush`]: super::Connection::flush
/// [`MAX_BATCH`]: crate::peers::MAX_BATCH
const WRITES_PER_TURN: usize = 4;
