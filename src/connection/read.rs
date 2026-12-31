//! The reader of a client's messages.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::VecDeque,
    fmt,
    future::poll_fn,
    io, mem,
    os::fd::{AsFd, OwnedFd},
    rc::Rc,
    task::Poll,
};

use zbus::{
    message::{Flags, PrimaryHeader},
    names::OwnedUniqueName,
    Message, OwnedGuid,
};
use zocket::Socket;
use zruntime::{net::unix::UnixStream, yield_now, Local};

use super::{
    handshake::{write_answer, Server},
    num_queued,
    sender::add_sender,
    write::{refuses_fds, Outgoing},
};
use crate::{
    debug, trace,
    user::{Charge, Resources, User},
};

/// The reader of a client's messages.
///
/// It yields the messages that the client sends, in order, as the bus takes them. It reads only
/// when the bus takes messages, and only once no whole message is left in its buffer. The reader
/// takes each whole message out of the buffer without reading again. What the client sent and the
/// bus didn't read waits in the socket.
///
/// The buffer holds up to 4 KiB at first, and after each message longer than that. After each
/// shorter message, it holds up to 16 KiB. So one read can bring many short messages.
///
/// If a message longer than 4 KiB isn't whole yet, it gets its own allocation, and the rest of the
/// message is read straight into that. The allocation has room for the whole message from the
/// start. But it takes up physical memory only as the message comes in.
///
/// # Clients that write as fast as the bus reads
///
/// The kernel goes on with a read for as long as the socket holds anything, up to the size of the
/// read. If a client writes a few bytes at a time, but as fast as the kernel takes them out, a
/// large read lasts far longer than the copy of its bytes. So the reader first reads up to 1 KiB,
/// which most messages fit in. If that fills up, the reader asks the socket how many bytes it still
/// holds, and reads those. If they leave a message unfinished, the other tasks of the bus have
/// their turn before the reader goes on.
///
/// # What the bus keeps of messages that aren't whole
///
/// Like dbus-broker, the reader charges the client's user for what it keeps until it has whole
/// messages. That is each file descriptor that no message took, and each message longer than 4 KiB,
/// by its whole length from its start on. If the bus keeps as much for the user as it may already,
/// that is an error. The buffer is a part of what each connection counts for: see
/// [`Connection::RESOURCES`].
///
/// What is left to write to the client counts for the user too. The client may have read since the
/// bus last wrote to it. So before the reader charges anything, it writes to the client what the
/// client's socket takes at once. If that write fails, the bus disconnects the client. What was
/// left to write then no longer counts. The reader goes on with what the socket still holds.
///
/// On Linux, the file descriptors that the bus wrote to the client also count, until the client has
/// read them. The write stops charging those that the client has read. Those that other clients of
/// the user have read may count a little longer.
///
/// # Flags
///
/// The reader clears the flags that the bus doesn't know, so that the bus passes none of them on.
/// The specification asks for such flags to be ignored, but a recipient may stop reading from its
/// connection when it receives a message with one, as zbus did before 6.0. Clients do send them:
/// dbus-java sets one of its own, 0x40, on each of its asynchronous calls.
///
/// # The sender
///
/// Most clients leave the sender field out of their messages, and the bus has to add it. The reader
/// of a peer's messages does so ([`Reader::with_sender`]). It adds the field before it parses the
/// message, as it copies the message, or the start of a long one, out of its buffer. So the bus
/// parses most messages only once. The reader copies a message once more for the field only if the
/// message is long and its header takes more than one read.
///
/// # File descriptors
///
/// Each message takes as many of the file descriptors that came as its header counts. It takes them
/// from the first, in the order that they came in, whichever reads brought them, as the reference
/// implementation of D-Bus gives them out. The FDs that no message took wait for the messages after
/// them, in up to 3 sets, as zbus lets them wait. Each set holds the FDs that came with one read. A
/// read that would leave a fourth set waiting is an error.
///
/// A client that sends the FDs of each message along with the bytes of that message never has a
/// fourth set waiting. A read is made only once no whole message is left, and on Linux a read
/// returns the FDs of one write at most. So the sets that wait can only be those of the message
/// that is partly in, and of the message after it. A platform that hands out the FDs of several
/// writes with one read only makes fewer sets.
///
/// Where the kernel drops FDs that come in, as Linux does those that the process has no room for,
/// those of the reads after it close, as there is no telling which messages they are for. Each
/// message before the first one that then lacks FDs is taken as ever, and that one is an error that
/// says why, rather than take those of the messages after it. A hand-over carries that over to the
/// next instance. macOS fails the read instead, which is an error too.
///
/// # The end
///
/// The messages end once the client has closed its end of the socket or shut its writes down, at
/// the end of a message. They also end once the bus has shut the socket down, at the end of what
/// the socket still holds. An error ends them too, after the messages before it. The errors are:
///
/// - a message that isn't one, such as a message whose header is invalid, or that lacks the FDs
///   that its header counts;
/// - EOF in the middle of a message;
/// - too many FDs that wait;
/// - [`io::ErrorKind::QuotaExceeded`], if the client sent more than the bus may keep for its user;
/// - a read that fails.
///
/// The error comes once, and nothing after it.
///
/// [`Connection::RESOURCES`]: super::Connection::RESOURCES
pub struct Reader {
    pub(super) socket: Rc<UnixStream<Local>>,
    /// What is left to write to the client. The client's [`Connection`] shares it.
    ///
    /// [`Connection`]: super::Connection
    pub(super) outgoing: Rc<RefCell<Outgoing>>,
    /// The client's user. The reader charges what it keeps to this user.
    user: User,
    /// The sender for the messages without a sender field, if the reader adds the field.
    sender: Option<OwnedUniqueName>,
    /// The unread bytes, which were read and not taken yet: `buffer[start..end]`.
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    /// How many bytes the next read may fill the buffer up to.
    ///
    /// If the reader is in the middle of a message longer than [`BUFFER_SIZE`], that is the length
    /// of the message. The buffer holds nothing else then, and the message takes its allocation.
    /// Otherwise, that is [`LARGE_BUFFER_SIZE`] after a message of at most [`BUFFER_SIZE`], and
    /// [`BUFFER_SIZE`] at first and after a longer message.
    size: usize,
    /// The charge for the message that the reader is in the middle of, if the message is longer
    /// than [`BUFFER_SIZE`].
    long_message: Option<Charge>,
    /// How many bytes the socket still holds of those that it held when the reader last asked.
    ///
    /// `None` if the reader has to ask again. That is once a read that it made without asking
    /// filled up.
    queued: Option<usize>,
    /// The file descriptors that came and that no message took, in the order that they came in.
    fds: Vec<OwnedFd>,
    /// The charge for those of `fds` that came with each read, oldest first. It tells how many
    /// they are, too. A read that none of `fds` came with has none.
    fd_sets: VecDeque<Charge>,
    /// Whether the kernel dropped file descriptors that came in, after which those that come
    /// close.
    fds_dropped: bool,
    /// Whether the messages ended, at EOF or on an error.
    ended: bool,
}

impl Reader {
    /// The reader of the client of `user` at the other end of `socket`.
    pub fn new(socket: Rc<UnixStream<Local>>, user: User) -> Self {
        Self {
            socket,
            outgoing: Rc::new(RefCell::new(Outgoing::new())),
            user,
            sender: None,
            buffer: Vec::new(),
            start: 0,
            end: 0,
            size: BUFFER_SIZE,
            long_message: None,
            queued: Some(0),
            fds: Vec::new(),
            fd_sets: VecDeque::new(),
            fds_dropped: false,
            ended: false,
        }
    }

    /// The reader of the client of `user` at the other end of `socket`, taken over from the
    /// previous instance.
    ///
    /// It yields the messages of `unread` first, and then what it reads from the socket. The
    /// previous instance left `outgoing` to write to the client.
    ///
    /// The FDs of `unread` wait as one set, which stands for the sets that waited in the previous
    /// instance. There was at least one such set, so no more sets wait here than waited there.
    ///
    /// The previous instance charged the FDs to `user`, and also the message that the bytes are the
    /// start of if [`Unread::message_charged`] is set. The reader charges the same, whatever the
    /// quota of `user`.
    #[cfg(target_os = "linux")]
    pub(super) fn taken_over(
        socket: Rc<UnixStream<Local>>,
        outgoing: Outgoing,
        user: User,
        unread: Unread,
    ) -> Self {
        let Unread {
            mut bytes,
            fds,
            fds_dropped,
            message_charged,
        } = unread;
        let (size, long_message) = match PrimaryHeader::parse_with_len(&bytes) {
            // The previous instance was in the middle of a long message. The reader goes on with
            // it, in the same allocation.
            Ok((_, len)) if message_charged => {
                bytes.reserve_exact(len.saturating_sub(bytes.len()));
                let charge = user.charge_taken_over(user.uid(), Resources::bytes(len));

                (len, Some(charge))
            }
            // An error comes again as the reader takes the message.
            _ => (BUFFER_SIZE, None),
        };
        let fd_sets = match fds.len() {
            0 => VecDeque::new(),
            num_fds => {
                VecDeque::from([user.charge_taken_over(user.uid(), Resources::fds(num_fds))])
            }
        };

        Self {
            socket,
            outgoing: Rc::new(RefCell::new(outgoing)),
            user,
            sender: None,
            start: 0,
            end: bytes.len(),
            buffer: bytes,
            size,
            long_message,
            queued: Some(0),
            fds,
            fd_sets,
            fds_dropped,
            ended: false,
        }
    }

    /// The same reader, which adds a sender field of `sender` to each message without one.
    ///
    /// It doesn't add the field to a message with header fields that the bus doesn't know, nor to
    /// one that would be longer with the field than the specification allows.
    pub fn with_sender(self, sender: OwnedUniqueName) -> Self {
        Self {
            sender: Some(sender),
            ..self
        }
    }

    /// The next message, as soon as it is whole, or nothing at the end.
    ///
    /// If the future is dropped before it completes, nothing is lost: the next call goes on where
    /// this one was.
    pub async fn next(&mut self) -> Option<zbus::Result<Message>> {
        if self.ended {
            return None;
        }
        let next = self.read_message().await;
        self.ended = !matches!(next, Ok(Some(_)));

        next.transpose()
    }

    /// What [`Reader::next`] gives, if it came with the messages before it, or [`Poll::Pending`].
    ///
    /// This reads the socket again only if the socket may hold more of what was there at the last
    /// read. So it may give nothing for a message that came since that read, or for EOF.
    /// `Reader::next` gives those.
    ///
    /// Unlike a poll of the future of `Reader::next`, this doesn't arrange for a wake-up of the
    /// task.
    pub fn try_next(&mut self) -> Poll<Option<zbus::Result<Message>>> {
        if self.ended {
            return Poll::Ready(None);
        }
        let next = loop {
            match self.take_message().transpose() {
                Some(next) => break next,
                None if self.queued == Some(0) => return Poll::Pending,
                None => match self.fill() {
                    // EOF. The socket can count bytes even so: see `num_queued`.
                    Ok(0) => return Poll::Pending,
                    Ok(_) => (),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Poll::Pending,
                    Err(e) => break Err(e.into()),
                },
            }
        };
        self.ended = next.is_err();

        Poll::Ready(Some(next))
    }

    /// Whether the client has sent anything after the messages that the reader yielded.
    ///
    /// The socket can count bytes that no read brings: see `num_queued`. So this can be true even
    /// if nothing more comes.
    pub fn has_input(&self) -> bool {
        self.start < self.end || num_queued(&self.socket).is_ok_and(|num_bytes| num_bytes > 0)
    }

    /// What the reader read and no message took, for the next instance to take over.
    ///
    /// If the reader is in the middle of a message longer than it reads at a time, the unread bytes
    /// are the bytes of that message that came in, along with the sender field if the reader added
    /// it. Otherwise, they are what the reader read after the last message that it yielded.
    #[cfg(target_os = "linux")]
    pub(super) fn into_unread(mut self) -> Unread {
        self.compact();
        self.buffer.truncate(self.end);

        Unread {
            bytes: self.buffer,
            fds: self.fds,
            fds_dropped: self.fds_dropped,
            message_charged: self.long_message.is_some(),
        }
    }

    /// Whether the client closed its end of the socket or shut its writes down, the bus shut the
    /// socket down, or the socket failed, even if the socket still holds bytes to read.
    ///
    /// It doesn't wait, and it is false where the socket can't be asked.
    #[cfg(target_os = "linux")]
    pub fn is_closed(&self) -> bool {
        use std::os::fd::AsRawFd;

        let mut fd = libc::pollfd {
            fd: self.socket.as_fd().as_raw_fd(),
            events: libc::POLLRDHUP,
            revents: 0,
        };
        // SAFETY: `fd` is the one `pollfd` that the call reads and writes, and the socket stays
        // open for as long as the call lasts, which doesn't wait.
        let polled = unsafe { libc::poll(&mut fd, 1, 0) };
        let closed = libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR;

        polled > 0 && (fd.revents & closed) != 0
    }

    /// Authenticate the client whose messages the reader reads, and return whether it asked to pass
    /// file descriptors.
    ///
    /// The bus is the server of `guid`. It authenticates the client with the `EXTERNAL` mechanism,
    /// as the user `uid` that its socket reports. What the client sent after `BEGIN` stays in the
    /// reader, as the start of its first message.
    ///
    /// The bus answers each command of the client on the reader's socket, as zbus 6.4's server
    /// answers it. A client that claims to be another user is rejected, and may try again. The
    /// other tasks of the bus have their turn after each answer. The handshake fails, without an
    /// answer, on:
    ///
    /// - a line that holds no command that zbus knows, such as `AUTH` with a mechanism that zbus
    ///   doesn't support;
    /// - a line that isn't UTF-8;
    /// - a first line that doesn't start with the 0 byte that a client sends first;
    /// - a user that isn't a number;
    /// - a line that doesn't end with `\r\n`, or that doesn't fit in 4 KiB;
    /// - the fourth read of the handshake that brings file descriptors;
    /// - EOF.
    pub(super) async fn authenticate(&mut self, guid: &OwnedGuid, uid: u32) -> zbus::Result<bool> {
        let mut server = Server::new(guid, uid);
        loop {
            let line = self.read_line().await?;
            let Some(answer) = server.answer_line(&line)? else {
                return Ok(server.fd_passing());
            };
            trace!("Answering `{answer}`");
            write_answer(&self.socket, &answer).await?;
            // The client may have sent many lines at once.
            yield_now().await;
        }
    }

    /// The next line of the handshake, without the `\r\n` that ends it, as soon as it is whole.
    ///
    /// The line is read into the same buffer as the messages. So the first message is read from
    /// what the client sends after the last line of the handshake, and from the file descriptors
    /// that come with it.
    ///
    /// A line that has a `\n` without a `\r` before it is an error, and so is a line that doesn't
    /// fit in the 4 KiB buffer. EOF is an error too.
    async fn read_line(&mut self) -> zbus::Result<Vec<u8>> {
        let line = self.read_whole(Self::take_line).await?;

        line.ok_or_else(|| handshake("The input ended in the handshake"))
    }

    /// The next message, as soon as it is whole, or none at EOF.
    async fn read_message(&mut self) -> zbus::Result<Option<Message>> {
        let msg = self.read_whole(Self::take_message).await?;
        if msg.is_none() && self.start < self.end {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the input ended in the middle of a message",
            )
            .into());
        }

        Ok(msg)
    }

    /// What `take` takes out of the buffer, as soon as the buffer holds it whole, or nothing at
    /// EOF.
    async fn read_whole<T>(
        &mut self,
        take: fn(&mut Self) -> zbus::Result<Option<T>>,
    ) -> zbus::Result<Option<T>> {
        let mut read = false;
        loop {
            if let Some(whole) = take(self)? {
                return Ok(Some(whole));
            }
            if read && self.queued == Some(0) {
                // The client may write the rest as fast as the bus reads it.
                yield_now().await;
            }
            if self.read().await? == 0 {
                return Ok(None);
            }
            read = true;
        }
    }

    /// Take the next line of the handshake out of the buffer, without the `\r\n` that ends it, if
    /// the buffer holds it whole.
    fn take_line(&mut self) -> zbus::Result<Option<Vec<u8>>> {
        let buffered = &self.buffer[self.start..self.end];
        let Some(lf) = buffered.iter().position(|&byte| byte == b'\n') else {
            if buffered.len() >= BUFFER_SIZE {
                return Err(handshake("A line of the handshake is longer than 4 KiB"));
            }

            return Ok(None);
        };
        let Some(cr) = lf.checked_sub(1).filter(|&cr| buffered[cr] == b'\r') else {
            return Err(handshake(
                "A line of the handshake doesn't end with `\\r\\n`",
            ));
        };
        let line = buffered[..cr].to_vec();
        self.start += lf + 1;

        Ok(Some(line))
    }

    /// Take the next message out of the buffer, if the buffer holds it whole.
    ///
    /// If the message is longer than [`BUFFER_SIZE`] and not whole yet, this gives it its own
    /// allocation, and charges its length.
    fn take_message(&mut self) -> zbus::Result<Option<Message>> {
        let buffered = &self.buffer[self.start..self.end];
        if buffered.len() < MIN_MESSAGE_SIZE {
            return Ok(None);
        }
        let (_, len) = PrimaryHeader::parse_with_len(buffered)?;
        if buffered.len() < len {
            if len > BUFFER_SIZE && self.long_message.is_none() {
                let start = self.add_sender(buffered).unwrap_or_else(|| {
                    let mut start = Vec::with_capacity(len);
                    start.extend_from_slice(buffered);

                    start
                });
                // The message is as much longer than it was as its start is.
                let len = len + start.len() - buffered.len();
                self.long_message = Some(self.charge(Resources::bytes(len))?);
                self.size = len;
                self.start = 0;
                self.end = start.len();
                self.buffer = start;
            }

            return Ok(None);
        }

        self.size = if len > BUFFER_SIZE {
            BUFFER_SIZE
        } else {
            LARGE_BUFFER_SIZE
        };
        self.long_message = None;
        let message = if len > BUFFER_SIZE && len == self.buffer.len() {
            // The message has the buffer to itself, and takes its allocation.
            Cow::Owned(mem::take(&mut self.buffer))
        } else {
            // The message gets a copy of its bytes, which it keeps as its own allocation.
            Cow::Borrowed(&self.buffer[self.start..][..len])
        };
        let bytes = self
            .add_sender(&message)
            .unwrap_or_else(|| message.into_owned());
        self.start += len;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }

        self.frame(bytes).map(Some)
    }

    /// `start`, the start of a message, with the sender field that the reader adds to it, if it
    /// does: see [`add_sender`].
    fn add_sender(&self, start: &[u8]) -> Option<Vec<u8>> {
        add_sender(start, self.sender.as_ref()?)
    }

    /// Read what the socket holds into the buffer with [`Reader::fill`], as soon as the socket has
    /// anything.
    async fn read(&mut self) -> io::Result<usize> {
        let socket = self.socket.clone();

        poll_fn(|cx| socket.poll_read_with(cx, |_| self.fill())).await
    }

    /// Read what the socket holds into the room after the bytes in the buffer, and return how many
    /// bytes came, 0 at EOF.
    ///
    /// The file descriptors that came join those that wait, as their own set. They are charged to
    /// the client's user. If [`MAX_FD_SETS`] sets wait already, that is an error. Once the kernel
    /// dropped some that came in, those that come close instead: see [`Reader`].
    ///
    /// A read is made only once the buffer holds no whole message or line. What it holds then is
    /// shorter than [`BUFFER_SIZE`], or the start of a message with its own allocation. So the
    /// buffer isn't full.
    fn fill(&mut self) -> io::Result<usize> {
        self.compact();
        let short = self.queued == Some(0);
        let queued = match self.queued {
            Some(queued) => queued,
            None => num_queued(&self.socket)?,
        };
        // This makes room for a byte at least. A read into no room would bring nothing, like a read
        // at EOF.
        let room = if short { SHORT_READ } else { queued }.clamp(1, self.size - self.end);
        let filled = self.end + room;
        if self.buffer.len() < filled {
            // `resize` alone can allocate twice as much as the buffer needs.
            self.buffer.reserve_exact(filled - self.buffer.len());
            self.buffer.resize(filled, 0);
        }
        let received = match Socket::new(&self.socket).recv(&mut self.buffer[self.end..filled]) {
            Ok(received) => received,
            Err(e) => {
                if e.kind() == io::ErrorKind::WouldBlock {
                    // The socket is empty, even if it counts some bytes: see `num_queued`.
                    self.queued = Some(0);
                }

                return Err(e);
            }
        };
        let read = received.bytes().len();
        let control_truncated = received.is_control_truncated();
        let mut fds = received.into_fds();
        self.end += read;
        self.queued = if short && read == room {
            None
        } else {
            Some(queued.saturating_sub(read))
        };
        if self.fds_dropped {
            fds.clear();
        } else if control_truncated {
            self.fds_dropped = true;
        }
        if !fds.is_empty() {
            if self.fd_sets.len() == MAX_FD_SETS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many file descriptors that no message counts",
                ));
            }
            let charge = self.charge(Resources::fds(fds.len()))?;
            self.fd_sets.push_back(charge);
            self.fds.append(&mut fds);
        }

        Ok(read)
    }

    /// Charge `amounts` to the client's user, for what the bus keeps of what the client sent.
    ///
    /// This first writes what is left for the client, as far as the client's socket takes it at
    /// once. It fails with [`io::ErrorKind::QuotaExceeded`] if the bus would still keep more for
    /// the user than it may.
    fn charge(&self, amounts: Resources) -> io::Result<Charge> {
        self.write_outgoing();

        self.user
            .charge(&self.user, amounts)
            .map_err(|e| io::Error::new(io::ErrorKind::QuotaExceeded, e))
    }

    /// Write what is left to write to the client, as far as the client's socket takes it at once.
    ///
    /// If the write fails, the bus disconnects the client. If Linux refuses to pass the file
    /// descriptors of a message, that message stays in the queue. The bus drops it later.
    fn write_outgoing(&self) {
        let mut outgoing = self.outgoing.borrow_mut();
        match outgoing.write(self.socket.as_fd()) {
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || refuses_fds(&e) => (),
            Err(e) => {
                debug!(
                    "Disconnecting a client of the user {}, as a write to it failed: {e}",
                    self.user.uid()
                );
                outgoing.disconnect(&self.socket);
            }
        }
    }

    /// Move the bytes in the buffer to its start.
    fn compact(&mut self) {
        if self.start == 0 {
            return;
        }
        self.buffer.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
    }

    /// The message of `bytes`, which hold exactly one message, without the flags that the bus
    /// doesn't know, and with the file descriptors that its header counts, taken from the front of
    /// the waiting FDs.
    fn frame(&mut self, mut bytes: Vec<u8>) -> zbus::Result<Message> {
        bytes[FLAGS] &= Flags::all().bits();
        // Fewer FDs than the header counts are an error of the message, which takes none of them.
        let waiting = self.fds.len();
        let msg = match Message::from_parts(bytes, &mut self.fds) {
            // The message lacks FDs that the kernel dropped, or those of the reads after them,
            // which closed.
            Err(zbus::Error::MissingParameter(_)) if self.fds_dropped => {
                return Err(fds_dropped_error())
            }
            msg => msg?,
        };
        let mut taken = waiting - self.fds.len();
        while let Some(set) = self.fd_sets.front_mut() {
            let num_fds = set.amounts().num_fds;
            if num_fds > taken {
                set.release(Resources::fds(taken));
                break;
            }
            taken -= num_fds;
            self.fd_sets.pop_front();
        }

        Ok(msg)
    }
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader")
            .field("socket", &self.socket)
            .field("user", &self.user.uid())
            .field("sender", &self.sender)
            .field("buffered", &(self.end - self.start))
            .field("size", &self.size)
            .field("long_message", &self.long_message)
            .field("queued", &self.queued)
            .field("fds", &self.fds.len())
            .field("fd_sets", &self.fd_sets)
            .field("fds_dropped", &self.fds_dropped)
            .field("ended", &self.ended)
            .finish()
    }
}

/// What a [`Reader`] read and no message took.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Unread {
    /// The bytes, from the start of a message.
    pub(super) bytes: Vec<u8>,
    /// The file descriptors that came with the bytes, in the order that they came in.
    pub(super) fds: Vec<OwnedFd>,
    /// Whether the kernel dropped file descriptors that came in, after which those that come
    /// close: see [`Reader`].
    pub(super) fds_dropped: bool,
    /// Whether the reader charged the client's user for the message that the bytes are the start
    /// of.
    pub(super) message_charged: bool,
}

/// The error of a message that lacks file descriptors, once the kernel dropped some that came in.
pub(super) fn fds_dropped_error() -> zbus::Error {
    io::Error::other("the kernel dropped file descriptors that came in over the socket").into()
}

/// The error of a handshake that went wrong, as `what` says.
fn handshake(what: &str) -> zbus::Error {
    zbus::Error::Handshake(what.to_string())
}

/// The size of the start of a message that tells its length: the primary header, and the length of
/// the header fields, which [`PrimaryHeader::parse_with_len`] reads. No message is shorter.
const MIN_MESSAGE_SIZE: usize = 16;

/// Where the flags of a message lie in its bytes.
const FLAGS: usize = 2;

/// How many bytes the buffer of a [`Reader`] holds at first, and after a message longer than this.
///
/// A client that sent a long message often sends another one next. Such a message costs a copy of
/// no more than this out of the buffer, before the rest of it is read straight into its own
/// allocation. The sender field can cost a copy of the whole message: see [`Reader`].
pub(super) const BUFFER_SIZE: usize = 4 * 1024;

/// How many bytes the buffer of a [`Reader`] holds after a message of at most [`BUFFER_SIZE`].
///
/// Most messages are much shorter than this. So one read brings many of those that come in quick
/// succession, about as many as the bus forwards in one batch.
pub(super) const LARGE_BUFFER_SIZE: usize = 16 * 1024;

/// How many bytes a [`Reader`] reads at most without asking the socket how many it holds.
///
/// Such a read may last for as long as the client takes to write as many, a byte at a time.
pub(super) const SHORT_READ: usize = 1024;

/// How many sets of file descriptors may wait for messages to take them, as zbus lets wait.
///
/// Each set holds the FDs that came with one read. See [`Reader`] for why a client that sends the
/// FDs of each message with the message never has more sets waiting than this.
const MAX_FD_SETS: usize = 3;
