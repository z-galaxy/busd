//! The hand-over of a client's connection to the next instance, and its take-over from the previous
//! instance: [`Handover`].
//!
//! The bus hands a connection over in a record in busd's own format. The record goes with the
//! connection's socket and with the file descriptors of the bytes that it holds. The unread bytes
//! of a connection are those that the bus read from its socket and didn't take as messages. If they
//! are the start of a long message, they can include the sender field that the bus added to it.
//!
//! # The record
//!
//! Integers are little-endian, and offsets count from the start of the record. The record is read
//! in place, at any address, so it needs no alignment:
//!
//! ```text
//! offset  size            field
//!      0  8               b"busd-cnx"
//!      8  2               format version, 6
//!     10  2               flags: bit 0 if the client passes file descriptors, bit 1 if the
//!                         kernel dropped file descriptors that came in over the socket, bit 2 if
//!                         the bus charged the client's user for the message that the unread
//!                         bytes are the start of; no other bits
//!     12  4               W, the number of whole messages left to write
//!     16  8               U, the length of the unread bytes
//!     24  8               C, the length of the rest of a partly written message
//!     32  4               F, the number of file descriptors of the unread bytes
//!     36  4               the uid of the user that the bus keeps the rest on behalf of, 0 if there
//!                         is no rest
//!     40  4               the number of file descriptors that the bus wrote, and that the client
//!                         may have yet to read
//!     44  4               the uid of the user that the bus keeps those on behalf of, 0 if there
//!                         are none
//!     48  16 × W          for each whole message: its length, its number of file descriptors, the
//!                         uid of the user that the bus keeps it on behalf of, and 1 if the client
//!                         gets it as a monitor, or 0 if not, 4 bytes each
//!         U               the unread bytes, then zeros up to a multiple of 8
//!         C + the W       the rest, then the whole messages, then zeros up to a multiple of 8,
//!                         to the end of the record
//! ```
//!
//! The file descriptors that go with the record are the socket, then the `F` of the unread bytes,
//! then those of the whole messages, in order.

use std::{
    fmt, io, iter, mem,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
};

use zbus::Message;
use zoter::{Restore, Save};

use super::{
    read::Unread,
    write::{Chunk, Undelivered},
};

/// The hand-over of a client's connection: its socket, its unread bytes, and what is left to write
/// to it, with the file descriptors of both.
///
/// The unread bytes are those that the bus read from the socket and didn't take as messages. They
/// can include a sender field that the bus added. The bytes left to write are those that the bus
/// took to send to the client and didn't write.
///
/// [`Connection::hand_over`](super::Connection::hand_over) makes it, and
/// [`Connection::taken_over`](super::Connection::taken_over) gives the next instance the two halves
/// of the connection back from it. It goes to the next instance as an item of the hand-over, in
/// busd's own record format ([`Save`]), and the next instance restores it from that record
/// ([`Restore`]).
///
/// `Debug` shows how many bytes and file descriptors it holds, not the bytes themselves.
pub struct Handover {
    pub(super) socket: OwnedFd,
    pub(super) fd_passing: bool,
    /// What the bus read from the socket and didn't take as messages.
    pub(super) unread: Unread,
    /// What the bus has yet to deliver to the client.
    pub(super) undelivered: Undelivered,
}

impl Handover {
    /// The socket of the client.
    pub fn socket(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// How many unread bytes are handed over, with the sender field if the bus added it to them.
    pub fn unread_len(&self) -> usize {
        self.unread.bytes.len()
    }

    /// How many bytes are left to write to the client.
    pub fn unwritten_len(&self) -> usize {
        self.undelivered.num_bytes()
    }
}

impl fmt::Debug for Handover {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Handover")
            .field("socket", &self.socket)
            .field("fd_passing", &self.fd_passing)
            .field("unread_len", &self.unread_len())
            .field("unread_fds", &self.unread.fds.len())
            .field("fds_dropped", &self.unread.fds_dropped)
            .field("message_charged", &self.unread.message_charged)
            .field("unwritten_len", &self.unwritten_len())
            .field("unwritten_fds", &self.undelivered.fds().count())
            .field("fds_in_flight", &self.undelivered.fds_in_flight)
            .finish()
    }
}

/// The record of the hand-over, and its file descriptors, for the next instance.
///
/// [`Restore`] gives the hand-over back from them.
impl Save for Handover {
    /// The exact length of the record, a multiple of 8. It is never `None`.
    fn saved_len(&self) -> Option<usize> {
        Some(
            HEADER
                + ENTRY * self.undelivered.kept.len()
                + self.unread_len().next_multiple_of(8)
                + self.unwritten_len().next_multiple_of(8),
        )
    }

    /// Copy the record into `dest`, which can be any memory, at any address.
    ///
    /// # Errors
    ///
    /// Fails with [`zoter::Error::Io`] of kind [`io::ErrorKind::InvalidInput`] if `dest` is not
    /// [`Save::saved_len`] bytes long, or if the hand-over has more messages or file descriptors
    /// than a record can count (4 billion), or a message longer than a record can count (4 GiB).
    /// Nothing is written on an error.
    fn save(&self, dest: &mut [u8]) -> zoter::Result<()> {
        if Some(dest.len()) != self.saved_len() {
            return Err(invalid_input("the memory is not as long as the record").into());
        }
        let count = |count: usize| {
            u32::try_from(count)
                .map_err(|_| invalid_input("too many messages or file descriptors for a record"))
        };
        let kept = &self.undelivered.kept;
        let num_kept = count(kept.len())?;
        let unread_fds = count(self.unread.fds.len())?;
        let (num_fds_in_flight, in_flight_actor) =
            self.undelivered.fds_in_flight.unwrap_or_default();
        let num_fds_in_flight = count(num_fds_in_flight)?;
        let table = kept
            .iter()
            .map(|(chunk, actor)| {
                let monitored = matches!(chunk, Chunk::Monitored(_));

                Ok([
                    count(chunk.bytes().len())?,
                    count(chunk.fds().len())?,
                    *actor,
                    monitored.into(),
                ])
            })
            .collect::<io::Result<Vec<_>>>()?;
        let (rest, rest_actor) = self.undelivered.rest();
        let mut flags = 0;
        if self.fd_passing {
            flags |= FD_PASSING;
        }
        if self.unread.fds_dropped {
            flags |= FDS_DROPPED;
        }
        if self.unread.message_charged {
            flags |= MESSAGE_CHARGED;
        }

        // Nothing fails from here on.
        let mut record = Record(dest);
        record.put(MAGIC);
        record.put(&VERSION.to_le_bytes());
        record.put(&flags.to_le_bytes());
        record.put(&num_kept.to_le_bytes());
        record.put(&(self.unread_len() as u64).to_le_bytes());
        record.put(&(rest.len() as u64).to_le_bytes());
        record.put(&unread_fds.to_le_bytes());
        record.put(&rest_actor.to_le_bytes());
        record.put(&num_fds_in_flight.to_le_bytes());
        record.put(&in_flight_actor.to_le_bytes());
        for field in table.as_flattened() {
            record.put(&field.to_le_bytes());
        }
        record.put(&self.unread.bytes);
        record.zeros(padding(self.unread_len()));
        record.put(rest);
        for (chunk, _) in kept {
            record.put(chunk.bytes());
        }
        record.zeros(padding(self.unwritten_len()));
        debug_assert!(
            record.0.is_empty(),
            "the record is longer than what was copied into it"
        );

        Ok(())
    }

    /// The file descriptors to pass on with the record, in the order that [`Restore::restore`]
    /// takes them.
    ///
    /// They are the socket, then the FDs of the unread bytes, then the FDs of the whole messages
    /// left to write, in their order.
    fn fds(&self) -> Vec<BorrowedFd<'_>> {
        iter::once(self.socket.as_fd())
            .chain(self.unread.fds.iter().map(AsFd::as_fd))
            .chain(self.undelivered.fds())
            .collect()
    }
}

/// The hand-over that a record holds, with its file descriptors.
impl Restore for Handover {
    type Error = io::Error;

    /// The hand-over that [`Save::save`] copied into `record`.
    ///
    /// `record` holds exactly the bytes that `save` wrote, at any address, and `fds` holds the file
    /// descriptors that [`Save::fds`] gave, in their order. This copies what it needs out of
    /// `record` before it returns.
    ///
    /// # Errors
    ///
    /// Fails with [`io::ErrorKind::Unsupported`] for a record of a later format version, and with
    /// [`io::ErrorKind::InvalidData`] for anything else that isn't a record with the file
    /// descriptors that it counts. On an error, the file descriptors close.
    fn restore(record: &[u8], fds: Vec<OwnedFd>) -> io::Result<Self> {
        if record.get(..MAGIC.len()) != Some(MAGIC) {
            return Err(malformed());
        }
        match u16::from_le_bytes(field(record, 8)?) {
            VERSION => (),
            version if version > VERSION => return Err(unsupported()),
            _ => return Err(malformed()),
        }
        let flags = u16::from_le_bytes(field(record, 10)?);
        if flags & !(FD_PASSING | FDS_DROPPED | MESSAGE_CHARGED) != 0 {
            return Err(malformed());
        }
        let kept = count_at(record, 12)?;
        let (unread, rest) = (len_at(record, 16)?, len_at(record, 24)?);
        let unread_fds = count_at(record, 32)?;
        let rest_actor = uid_at(record, 36)?;
        let num_fds_in_flight = count_at(record, 40)?;
        let in_flight_actor = uid_at(record, 44)?;
        let table_len = kept.checked_mul(ENTRY).ok_or_else(malformed)?;
        let table: Vec<_> = bytes(record, HEADER, table_len)?
            .as_chunks()
            .0
            .iter()
            .map(entry)
            .collect::<io::Result<_>>()?;
        let (unread, unread_end) = section(record, HEADER + table_len, unread)?;
        let unwritten = table
            .iter()
            .try_fold(rest, |len, (msg_len, ..)| len.checked_add(*msg_len))
            .ok_or_else(malformed)?;
        let (unwritten, end) = section(record, unread_end, unwritten)?;
        // The socket comes first, then the FDs of the unread bytes, then those of each whole
        // message. The check subtracts each count from the number of FDs instead of adding the
        // counts, since their sum can overflow on a 32-bit target.
        let mut left = fds
            .len()
            .checked_sub(1)
            .and_then(|n| n.checked_sub(unread_fds));
        for (_, count, ..) in &table {
            left = left.and_then(|left| left.checked_sub(*count));
        }
        if end != record.len() || left != Some(0) {
            return Err(malformed());
        }

        let mut fds = fds.into_iter();
        let socket = fds.next().expect("the descriptors were counted");
        let unread_fds = fds.by_ref().take(unread_fds).collect();
        let (rest, mut whole) = unwritten.split_at(rest);
        let kept = table
            .iter()
            .map(|(len, count, actor, monitored)| {
                let (bytes, after) = whole.split_at(*len);
                whole = after;
                let mut fds: Vec<_> = fds.by_ref().take(*count).collect();
                let msg = Message::from_parts(bytes.to_vec(), &mut fds).map_err(|_| malformed())?;
                // The record counts as many FDs for the message as its header does.
                if !fds.is_empty() {
                    return Err(malformed());
                }

                let chunk = if *monitored {
                    Chunk::Monitored(msg)
                } else {
                    Chunk::Message(msg)
                };

                Ok((chunk, *actor))
            })
            .collect::<io::Result<_>>()?;

        Ok(Self {
            socket,
            fd_passing: flags & FD_PASSING != 0,
            unread: Unread {
                bytes: unread.to_vec(),
                fds: unread_fds,
                fds_dropped: flags & FDS_DROPPED != 0,
                message_charged: flags & MESSAGE_CHARGED != 0,
            },
            undelivered: Undelivered {
                rest: (!rest.is_empty()).then(|| (rest.to_vec(), rest_actor)),
                kept,
                fds_in_flight: (num_fds_in_flight > 0)
                    .then_some((num_fds_in_flight, in_flight_actor)),
            },
        })
    }
}

/// Memory that a record is copied into, from its start on.
struct Record<'d>(&'d mut [u8]);

impl Record<'_> {
    /// Copy `bytes` into the memory, after what was copied into it before.
    fn put(&mut self, bytes: &[u8]) {
        let (head, rest) = mem::take(&mut self.0).split_at_mut(bytes.len());
        head.copy_from_slice(bytes);
        self.0 = rest;
    }

    /// Zero the next `len` bytes of the memory.
    fn zeros(&mut self, len: usize) {
        let (head, rest) = mem::take(&mut self.0).split_at_mut(len);
        head.fill(0);
        self.0 = rest;
    }
}

/// The length and the number of file descriptors of a message, the uid of the user that the bus
/// keeps it on behalf of, and whether the client gets it as a monitor, from `entry`, its entry in a
/// record's table.
fn entry(entry: &[u8; ENTRY]) -> io::Result<(usize, usize, u32, bool)> {
    let monitored = match u32::from_le_bytes(field(entry, 12)?) {
        0 => false,
        1 => true,
        _ => return Err(malformed()),
    };

    Ok((
        count_at(entry, 0)?,
        count_at(entry, 4)?,
        uid_at(entry, 8)?,
        monitored,
    ))
}

/// The count of 4 bytes of `record` at `at`.
fn count_at(record: &[u8], at: usize) -> io::Result<usize> {
    Ok(u32::from_le_bytes(field(record, at)?) as usize)
}

/// The uid of 4 bytes of `record` at `at`.
fn uid_at(record: &[u8], at: usize) -> io::Result<u32> {
    Ok(u32::from_le_bytes(field(record, at)?))
}

/// The length of 8 bytes of `record` at `at`.
fn len_at(record: &[u8], at: usize) -> io::Result<usize> {
    usize::try_from(u64::from_le_bytes(field(record, at)?)).map_err(|_| malformed())
}

/// The `N` bytes of `record` at `at`.
fn field<const N: usize>(record: &[u8], at: usize) -> io::Result<[u8; N]> {
    Ok(bytes(record, at, N)?
        .try_into()
        .expect("the bytes of a field are as many as it has"))
}

/// The `len` bytes of `record` at `at`, and the end of the zeros that follow them up to a multiple
/// of 8.
fn section(record: &[u8], at: usize, len: usize) -> io::Result<(&[u8], usize)> {
    let padded = len.checked_next_multiple_of(8).ok_or_else(malformed)?;
    let (section, padding) = bytes(record, at, padded)?.split_at(len);
    if padding.iter().any(|byte| *byte != 0) {
        return Err(malformed());
    }

    Ok((section, at + padded))
}

/// The `len` bytes of `record` at `at`.
fn bytes(record: &[u8], at: usize, len: usize) -> io::Result<&[u8]> {
    at.checked_add(len)
        .and_then(|end| record.get(at..end))
        .ok_or_else(malformed)
}

/// How many zeros follow `len` bytes up to a multiple of 8.
fn padding(len: usize) -> usize {
    len.next_multiple_of(8) - len
}

/// The error of a record, or of file descriptors, from which no hand-over can be restored.
fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "not the record of the hand-over of a connection, with its file descriptors",
    )
}

/// The error of a record of a later format version, which this version can't read.
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "the record of the hand-over of a connection of a later version of its format",
    )
}

/// The error, for `reason`, of a hand-over that [`Save::save`] can't copy into the memory that it
/// is given.
fn invalid_input(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// The bytes that start a record.
const MAGIC: &[u8] = b"busd-cnx";
/// Record format version. Readers reject records with a newer version.
const VERSION: u16 = 6;
/// The flag of a record of a client that passes file descriptors.
const FD_PASSING: u16 = 1;
/// The flag of a record of a connection whose kernel dropped file descriptors that came in over its
/// socket.
const FDS_DROPPED: u16 = 1 << 1;
/// The flag of a record of a connection whose bus charged the client's user for the message that
/// the unread bytes are the start of.
const MESSAGE_CHARGED: u16 = 1 << 2;
/// The length of a record's header, after which comes the table of the whole messages.
const HEADER: usize = 48;
/// The length of an entry of the table, which [`entry`] reads.
const ENTRY: usize = 16;

#[cfg(test)]
mod tests;
