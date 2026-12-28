use std::{
    fmt, io,
    os::fd::{AsFd, OwnedFd},
    task::{ready, Poll},
};

use crate::trace;
use anyhow::anyhow;
use zbus::{
    message,
    names::{InterfaceName, OwnedUniqueName, UniqueName},
    Message, ObjectPath,
};

use crate::{
    connection::Reader,
    peer::{Peer, MAX_MESSAGE_FDS},
};

/// Message stream for a peer.
///
/// This stream ensures the following for each message produced:
///
/// * It has no header fields that the bus doesn't know: the stream removes them, as the
///   specification recommends to a bus. Nor has it such flags, which its [`Reader`] clears.
/// * Its body holds what its signature says.
/// * It carries no more file descriptors than the bus can pass on, [`MAX_MESSAGE_FDS`].
/// * It has neither the interface nor the path that the specification reserves for local use.
/// * The destination field is present and readable for non-signals.
/// * The sender field is present and set to the unique name of the peer.
pub struct Stream {
    reader: Reader,
    unique_name: OwnedUniqueName,
}

impl Stream {
    /// The messages of `peer`, which `reader` reads.
    pub fn for_peer(peer: &Peer, reader: Reader) -> Self {
        Self {
            reader: reader.with_sender(peer.client().unique_name().clone()),
            unique_name: peer.client().unique_name().clone(),
        }
    }

    /// The next message: see [`Reader::next`].
    pub async fn next(&mut self) -> Option<Result<Message, Invalid>> {
        let msg = self.reader.next().await?;

        Some(self.check(msg))
    }

    /// What this stream yields next, if it came with the messages before it: see
    /// [`Reader::try_next`].
    pub fn try_next(&mut self) -> Poll<Option<Result<Message, Invalid>>> {
        let msg = ready!(self.reader.try_next());

        Poll::Ready(msg.map(|msg| self.check(msg)))
    }

    /// Whether the peer has sent more than the messages that this stream yielded: see
    /// [`Reader::has_input`].
    pub fn has_input(&self) -> bool {
        self.reader.has_input()
    }

    /// The reader from which this stream takes the peer's messages.
    ///
    /// The reader goes on with the message after the last one that this stream yielded. The monitor
    /// that the peer becomes takes it, and so does a hand-over of the connection.
    pub fn into_inner(self) -> Reader {
        self.reader
    }

    /// What this stream yields for `msg`, a message that the reader yielded.
    fn check(&self, msg: zbus::Result<Message>) -> Result<Message, Invalid> {
        match msg {
            Ok(msg) => checked(msg, &self.unique_name),
            Err(zbus::Error::InputOutput(e)) if e.kind() == io::ErrorKind::QuotaExceeded => {
                Err(Invalid::QuotaExceeded)
            }
            Err(e) => Err(Invalid::Unreadable(e)),
        }
    }
}

/// A message of a peer that the bus doesn't pass on.
#[derive(Debug)]
pub enum Invalid {
    /// Its body, or a header field that the bus doesn't know, doesn't hold what its signature
    /// says: the bus disconnects the peer, as dbus-broker does. The bus passes bodies on without
    /// reading them, and the specification requires such fields to be valid, though ignored.
    Body(zbus::Error),
    /// It carries more file descriptors than the bus can pass on, [`MAX_MESSAGE_FDS`]: the bus
    /// disconnects the peer.
    TooManyFds,
    /// It has the interface or the path that the specification reserves for the `Disconnected`
    /// signal that a D-Bus library raises locally as its connection goes, which clients are not
    /// to send: the bus disconnects the peer, as the reference implementation and dbus-broker do.
    Local,
    /// It isn't whole yet, and the bus keeps as much for the user of the peer as it may without
    /// it. Like dbus-broker, the bus disconnects the peer.
    QuotaExceeded,
    /// The bus can't read it, nor anything after it: what the peer sent isn't a message, the peer
    /// went in the middle of one, or a read failed. The bus disconnects the peer.
    Unreadable(zbus::Error),
    /// Anything else that is wrong with it: the bus drops the message, and serves the peer on.
    Dropped(anyhow::Error),
}

impl fmt::Display for Invalid {
    /// What is wrong, to go on from "Disconnecting the peer, as".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Body(e) => write!(
                f,
                "it sent a message whose body or header fields don't hold what their signatures \
                 say: {e}"
            ),
            Self::TooManyFds => write!(
                f,
                "it sent a message with more than {MAX_MESSAGE_FDS} file descriptors"
            ),
            Self::Local => write!(
                f,
                "it sent a message with the interface or the path that the specification reserves \
                 for local use, `{LOCAL_INTERFACE}`"
            ),
            Self::QuotaExceeded => write!(f, "it sent more than the bus may keep for its user"),
            Self::Unreadable(e) => write!(f, "the bus failed to read its next message: {e}"),
            Self::Dropped(e) => write!(f, "{e}"),
        }
    }
}

/// `msg`, which the peer `unique_name` sent, without the header fields that the bus doesn't know,
/// and with its sender field set if it has none.
fn checked(msg: Message, unique_name: &OwnedUniqueName) -> Result<Message, Invalid> {
    // The bus passes the bodies of messages on without deserializing them, so it checks each body
    // here. It disconnects a peer that sends a body that doesn't hold what its signature says, as
    // dbus-broker does. This also checks the header fields that the bus doesn't know, which it
    // removes below.
    msg.body().validate().map_err(Invalid::Body)?;

    // Passing such a message on would fail, and get its recipients disconnected.
    if msg.data().fds().len() > MAX_MESSAGE_FDS {
        return Err(Invalid::TooManyFds);
    }

    let header = msg.header();

    // A recipient that goes by such a message, as libdbus has its applications do, would take it
    // for the loss of its connection.
    if header
        .interface()
        .is_some_and(|interface| *interface == LOCAL_INTERFACE)
        || header.path().is_some_and(|path| *path == LOCAL_PATH)
    {
        return Err(Invalid::Local);
    }

    // Ensure destination field is present and readable for non-signals.
    if msg.message_type() != message::Type::Signal && header.destination().is_none() {
        return Err(Invalid::Dropped(anyhow!("missing destination field")));
    }

    // Ensure sender field is present. Most clients leave it out, and the reader adds it to their
    // messages, but not to one with header fields that the bus doesn't know. Such fields go here,
    // and the sender is added at the same time, so that the bus copies the message only once.
    match header.sender() {
        Some(sender) if *sender != *unique_name => Err(Invalid::Dropped(anyhow!(
            "failed to parse message: Invalid sender field"
        ))),
        Some(_) if !msg.has_unknown_header_fields() => Ok(msg),
        _ => {
            let new_msg =
                remove_unknown_fields(&msg, unique_name).map_err(|e| Invalid::Dropped(e.into()))?;
            trace!("Wrote a new header for message: {:?}", new_msg);

            Ok(new_msg)
        }
    }
}

/// `msg` without the header fields that the bus doesn't know, and with `sender` for its sender
/// field.
///
/// Its header is written anew from its [`message::Header`], which leaves such fields out.
fn remove_unknown_fields(msg: &Message, sender: &UniqueName<'_>) -> zbus::Result<Message> {
    let body = msg.body();
    let fds = duplicate_fds(msg)?.into_iter().map(Into::into).collect();
    let builder = message::Builder::from(msg.header()).sender(sender);

    // SAFETY: The body is that of `msg`, and so are its signature, its file descriptors and its
    // byte order, which the header holds. So the new message is as valid as `msg`.
    unsafe { builder.build_raw_body(body.data(), body.signature().clone(), fds) }
}

/// Duplicates of the file descriptors of `msg`, for a copy of it, which carries as many. `msg` goes
/// with its own, as with zbus's `Message::with_sender`.
fn duplicate_fds(msg: &Message) -> io::Result<Vec<OwnedFd>> {
    msg.data()
        .fds()
        .iter()
        .map(|fd| fd.as_fd().try_clone_to_owned())
        .collect()
}

/// The interface that the specification reserves for the signal that a library raises locally.
const LOCAL_INTERFACE: InterfaceName<'static> =
    InterfaceName::from_static_str_unchecked("org.freedesktop.DBus.Local");

/// The path that the specification reserves for the signal that a library raises locally.
const LOCAL_PATH: ObjectPath<'static> =
    ObjectPath::from_static_str_unchecked("/org/freedesktop/DBus/Local");

#[cfg(test)]
mod tests {
    use std::{fs::File, num::NonZeroU32, rc::Rc};

    use ntest::timeout;
    use zbus::wire::{Endian, Fd};
    use zocket::Socket;
    use zruntime::net::unix::UnixStream;

    use super::*;
    use crate::{
        runtime,
        testing::within,
        user::{Resources, Users},
    };

    /// A message with header fields that the bus doesn't know comes out as it is but for them, and
    /// with the sender field of its peer, whether or not it came with that.
    #[test]
    fn unknown_header_fields_are_removed() {
        let peer = OwnedUniqueName::try_from(":busd.42").unwrap();
        let files = [(); 2].map(|()| File::open("/dev/null").unwrap());
        for endian in [Endian::Little, Endian::Big] {
            // The signature of a body of one structure differs from that of a body of its fields.
            let structure = Message::signal("/a", "a.b", "C")
                .endian(endian)
                .build(&((1u32, "abc"),))
                .unwrap();
            for msg in messages(endian, &files).into_iter().chain([structure]) {
                let with_sender = checked(msg.clone(), &peer).unwrap();
                for msg in [msg, with_sender] {
                    let passed = checked(with_unknown_fields(&msg, 1), &peer).unwrap();

                    assert!(!passed.has_unknown_header_fields(), "{passed:?}");
                    assert_eq!(passed.header().sender(), Some(&peer.as_ref()));
                    assert_eq!(but_sender(&passed.header()), but_sender(&msg.header()));
                    assert_eq!(passed.body().data().bytes(), msg.body().data().bytes());
                    assert_eq!(passed.data().fds().len(), msg.data().fds().len());
                }
            }
        }
    }

    /// A header field that the bus doesn't know whose value isn't what its signature says (a
    /// boolean of 2) is a violation.
    #[test]
    fn unknown_header_fields_are_checked() {
        let peer = OwnedUniqueName::try_from(":busd.42").unwrap();
        let msg = Message::signal("/org/busd/Test", "org.busd.Test", "Bool")
            .build(&())
            .unwrap();

        let refused = checked(with_unknown_fields(&msg, 2), &peer);
        assert!(matches!(refused, Err(Invalid::Body(_))), "{refused:?}");
    }

    /// A message whose body doesn't hold what its signature says (a boolean of 2) is a violation,
    /// even a message that the bus would otherwise only drop. A message whose body does (a boolean
    /// of 1) passes, with the sender field of its peer.
    #[test]
    fn bodies_are_checked() {
        let peer = OwnedUniqueName::try_from(":busd.1").unwrap();
        let with_body = |builder: message::Builder<'_>, body: &[u8]| {
            let builder = builder.endian(Endian::Little);
            // SAFETY: The body is 4 bytes, the size of a boolean, and carries no file descriptors.
            // At worst it holds a number other than 0 or 1, and `checked` is to refuse that before
            // anything reads the body.
            unsafe { builder.build_raw_body(body, "b", vec![]) }.unwrap()
        };
        let signal = || Message::signal("/org/busd/Test", "org.busd.Test", "Bool");

        // A message without a sender field, one with the peer's sender field, and two that the bus
        // would otherwise only drop, serving the peer on. Those two are a call without a
        // destination, and a signal with the sender field of another peer.
        for builder in [
            signal(),
            signal().sender(":busd.1"),
            Message::method_call("/org/busd/Test", "Bool"),
            signal().sender(":busd.2"),
        ] {
            let refused = checked(with_body(builder, &[2, 0, 0, 0]), &peer);
            assert!(matches!(refused, Err(Invalid::Body(_))), "{refused:?}");
        }
        let passed = checked(with_body(signal(), &[1, 0, 0, 0]), &peer).unwrap();
        assert_eq!(passed.header().sender(), Some(&peer.as_ref()));
        assert!(passed.body().deserialize::<bool>().unwrap());
    }

    /// A message without a sender field comes out with that of its peer, whatever its byte order,
    /// and with its file descriptors.
    ///
    /// The field comes after the other header fields, byte for byte as zbus 6.5's
    /// `Message::with_sender` added it. `WITH_SENDER` holds the bytes that it made.
    #[test]
    #[timeout(30000)]
    fn sender_is_added() {
        crate::testing::block_on(async {
            let peer = OwnedUniqueName::try_from(":busd.42").unwrap();
            let files = [(); 2].map(|()| File::open("/dev/null").unwrap());
            let user = Users::new(Resources::MAX_PER_USER).user(1);
            let (bus, client) = UnixStream::pair(&runtime::local().unwrap()).unwrap();
            let mut stream = Stream {
                reader: Reader::new(Rc::new(bus), user).with_sender(peer.clone()),
                unique_name: peer.clone(),
            };
            for (endian, pinned) in [Endian::Little, Endian::Big].into_iter().zip(WITH_SENDER) {
                for (msg, pinned) in messages(endian, &files).iter().zip(pinned) {
                    let bytes = msg.data().bytes();
                    let fds: Vec<_> = msg.data().fds().iter().map(|fd| fd.as_fd()).collect();
                    let sent = zocket::Message::new(bytes).with_fds(&fds);
                    assert_eq!(Socket::new(&client).send(&sent).unwrap(), bytes.len());

                    let ours = within(stream.next()).await.unwrap().unwrap();
                    assert_eq!(ours.data().bytes(), bytes_of(pinned), "{msg:?}");
                    assert_eq!(ours.header().sender(), Some(&peer.as_ref()));
                    assert_eq!(but_sender(&ours.header()), but_sender(&msg.header()));
                    assert_eq!(ours.data().fds().len(), msg.data().fds().len());
                }
            }
        });
    }

    /// `msg` with two more header fields, whose codes the bus doesn't know: one before the others,
    /// and one after them. Each holds a boolean of `value`.
    fn with_unknown_fields(msg: &Message, value: u32) -> Message {
        let data = msg.data();
        let endian = data.context().endian();
        let fields_end = 16 + endian.read_u32(&data[12..16]) as usize;
        let field = |code| {
            let mut field = [code, 1, b'b', 0, 0, 0, 0, 0];
            endian.write_u32(&mut field[4..], value);

            field
        };
        let mut bytes = data[..16].to_vec();
        bytes.extend_from_slice(&field(10));
        bytes.extend_from_slice(&data[16..fields_end]);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        bytes.extend_from_slice(&field(255));
        let fields_len = bytes.len() - 16;
        endian.write_u32(&mut bytes[12..16], fields_len as u32);
        bytes.extend_from_slice(msg.body().data());

        Message::from_parts(bytes, &mut duplicate_fds(msg).unwrap()).unwrap()
    }

    /// Four messages of `endian` without a sender field, each with its own serial:
    ///
    /// - a call with a body of several types;
    /// - a signal without a body;
    /// - a call to a unique name whose body ends off an 8-byte boundary;
    /// - a signal that brings `files`.
    fn messages(endian: Endian, files: &[File; 2]) -> [Message; 4] {
        let serial = |n| NonZeroU32::new(n).unwrap();

        [
            Message::method_call("/org/zbus/Test", "Ping")
                .destination("org.zbus.Test")
                .interface("org.zbus.Test")
                .serial(serial(1))
                .endian(endian)
                .build(&(1u8, "abc", vec![1u32, 2, 3])),
            Message::signal("/a", "a.b", "C")
                .serial(serial(2))
                .endian(endian)
                .build(&()),
            Message::method_call("/", "X")
                .destination(":1.7")
                .serial(serial(3))
                .endian(endian)
                .build(&("x".repeat(13),)),
            Message::signal("/org/zbus/Test", "org.zbus.Test", "Fds")
                .serial(serial(4))
                .endian(endian)
                .build(&(Fd::from(&files[0]), Fd::from(&files[1]))),
        ]
        .map(Result::unwrap)
    }

    /// What `header` holds except its sender field: its primary header and its other fields.
    fn but_sender(header: &message::Header<'_>) -> String {
        format!(
            "{:?}",
            (
                header.primary(),
                header.path(),
                header.interface(),
                header.member(),
                header.error_name(),
                header.reply_serial(),
                header.destination(),
                header.signature(),
                header.unix_fds(),
            )
        )
    }

    /// The bytes that `hex` holds, two hexadecimal digits for each.
    fn bytes_of(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// The bytes that zbus 6.5's `Message::with_sender` gave each of [`messages`] with the sender
    /// field of `:busd.42`, in hexadecimal. The little-endian messages come first, then the
    /// big-endian ones.
    const WITH_SENDER: [[&str; 4]; 2] = [
        [
            concat!(
                "6c0100011c000000010000007900000001016f000e0000002f6f72672f7a6275732f546573740000",
                "020173000d0000006f72672e7a6275732e54657374000000030173000400000050696e6700000000",
                "060173000d0000006f72672e7a6275732e5465737400000008016700047973617500000000000000",
                "07017300080000003a627573642e343200000000000000000100000003000000616263000c000000",
                "010000000200000003000000",
            ),
            concat!(
                "6c04000100000000020000004100000001016f00020000002f610000000000000201730003000000",
                "612e6200000000000301730001000000430000000000000007017300080000003a627573642e3432",
                "0000000000000000",
            ),
            concat!(
                "6c01000112000000030000004900000001016f00010000002f000000000000000301730001000000",
                "580000000000000006017300040000003a312e370000000008016700017300000701730008000000",
                "3a627573642e343200000000000000000d0000007878787878787878787878787800",
            ),
            concat!(
                "6c04000108000000040000006100000001016f000e0000002f6f72672f7a6275732f546573740000",
                "020173000d0000006f72672e7a6275732e5465737400000003017300030000004664730000000000",
                "0801670002686800090175000200000007017300080000003a627573642e34320000000000000000",
                "0000000001000000",
            ),
        ],
        [
            concat!(
                "420100010000001c000000010000007901016f000000000e2f6f72672f7a6275732f546573740000",
                "020173000000000d6f72672e7a6275732e54657374000000030173000000000450696e6700000000",
                "060173000000000d6f72672e7a6275732e5465737400000008016700047973617500000000000000",
                "07017300000000083a627573642e343200000000000000000100000000000003616263000000000c",
                "000000010000000200000003",
            ),
            concat!(
                "4204000100000000000000020000004101016f00000000022f610000000000000201730000000003",
                "612e6200000000000301730000000001430000000000000007017300000000083a627573642e3432",
                "0000000000000000",
            ),
            concat!(
                "4201000100000012000000030000004901016f00000000012f000000000000000301730000000001",
                "580000000000000006017300000000043a312e370000000008016700017300000701730000000008",
                "3a627573642e343200000000000000000000000d7878787878787878787878787800",
            ),
            concat!(
                "4204000100000008000000040000006101016f000000000e2f6f72672f7a6275732f546573740000",
                "020173000000000d6f72672e7a6275732e5465737400000003017300000000034664730000000000",
                "0801670002686800090175000000000207017300000000083a627573642e34320000000000000000",
                "0000000000000001",
            ),
        ],
    ];
}
