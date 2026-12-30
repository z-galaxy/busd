//! The sender field, which the bus adds to the messages of its clients.

use winnow::{
    binary::{length_take, u32, u8, Endianness},
    combinator::{dispatch, fail, preceded, repeat, terminated},
    error::EmptyError,
    stream::{LocatingSlice, Location},
    token::take,
    Parser,
};
use zbus::{message::PrimaryHeader, names::UniqueName, wire::Endian};

/// `start`, the start of a message, with a sender field of `sender` after its other header fields.
///
/// This has room for the rest of the message.
///
/// This is `None` in each of these cases:
///
/// - `start` doesn't hold the whole header, up to the body.
/// - The message has a sender field already.
/// - It has a header field that the bus doesn't know, or one whose value isn't of the type that the
///   specification gives it.
/// - It would be longer with the field than the specification allows.
///
/// This doesn't check the values of the header fields. The parser of the message does so later.
pub(super) fn add_sender(start: &[u8], sender: &UniqueName<'_>) -> Option<Vec<u8>> {
    let (primary, len) = PrimaryHeader::parse_with_len(start).ok()?;
    let endian = Endian::from(primary.endian_sig());
    let fields_end = FIELDS + endian.read_u32(&start[FIELDS_LEN..FIELDS]) as usize;
    // Each field starts on an 8-byte boundary, and so does the body.
    let field_start = fields_end.next_multiple_of(8);
    let body = start.get(field_start..)?;
    if !lacks_sender(&start[FIELDS..fields_end], endian) {
        return None;
    }

    // The field: its code and the signature of its value, `s` (4 bytes), the length of the name
    // (4 bytes), then the name and its 0.
    let new_fields_end = field_start + 8 + sender.len() + 1;
    let body_start = new_fields_end.next_multiple_of(8);
    let mut new = Vec::with_capacity(len + body_start - field_start);
    let mut sender_len = [0; 4];
    endian.write_u32(&mut sender_len, sender.len() as u32);
    new.extend_from_slice(&start[..field_start]);
    endian.write_u32(
        &mut new[FIELDS_LEN..FIELDS],
        (new_fields_end - FIELDS) as u32,
    );
    new.extend_from_slice(&[SENDER, 1, b's', 0]);
    new.extend_from_slice(&sender_len);
    new.extend_from_slice(sender.as_bytes());
    new.resize(body_start, 0);
    PrimaryHeader::parse_with_len(&new).ok()?;
    new.extend_from_slice(body);

    Some(new)
}

/// Whether `fields`, the header fields of a message, are all fields that the bus knows, and none of
/// them is the sender.
///
/// This checks the types of their values, but not the values.
fn lacks_sender(fields: &[u8], endian: Endian) -> bool {
    let endian = match endian {
        Endian::Little => Endianness::Little,
        Endian::Big => Endianness::Big,
    };
    // The code of a field and the signature of its value take 4 bytes. So a number after them needs
    // no padding.
    let field = dispatch! {take::<_, LocatingSlice<&[u8]>, EmptyError>(4usize);
        // The path.
        [1, 1, b'o', 0]
        // The interface, the member, the name of the error, and the destination.
        | [2..=4 | 6, 1, b's', 0] => terminated(length_take(u32(endian)), u8).void(),
        // The serial of the call that the message replies to, and the number of file descriptors.
        [5 | 9, 1, b'u', 0] => u32(endian).void(),
        // The signature of the body.
        [8, 1, b'g', 0] => terminated(length_take(u8), u8).void(),
        _ => fail,
    };

    // A message has each of these 8 fields once at most.
    repeat::<_, _, (), _, _>(..=8, preceded(padding, field))
        .parse(LocatingSlice::new(fields))
        .is_ok()
}

/// The padding before a header field.
fn padding<'f>(fields: &mut LocatingSlice<&'f [u8]>) -> Result<&'f [u8], EmptyError> {
    let offset = fields.current_token_start();

    take(offset.next_multiple_of(8) - offset).parse_next(fields)
}

/// Where the length of the header fields lies in a message, after the primary header.
const FIELDS_LEN: usize = 12;

/// Where the header fields of a message start.
const FIELDS: usize = 16;

/// The code of the sender field of a header.
const SENDER: u8 = 7;

#[cfg(test)]
mod tests {
    use zbus::Message;

    use super::{
        super::tests::{name, signal},
        *,
    };

    /// The start of a message gets the field once it holds the whole header, whatever it holds of
    /// the body, and has room for the rest of the message.
    #[test]
    fn starts_of_a_message() {
        let msg = signal(100, 1);
        let bytes = msg.data().bytes();
        let header_len = bytes.len() - msg.body().len();
        let whole = add_sender(bytes, &name()).unwrap();
        let field_len = whole.len() - bytes.len();

        for len in 0..header_len {
            assert_eq!(add_sender(&bytes[..len], &name()), None, "{len}");
        }
        for len in header_len..=bytes.len() {
            let start = add_sender(&bytes[..len], &name()).unwrap();
            assert_eq!(start, whole[..len + field_len]);
            assert!(start.capacity() >= whole.len());
        }
    }

    /// A message gets no field if it has one already, a field that the bus doesn't know, one with a
    /// value of another type than the specification gives it, or more fields than there are.
    #[test]
    fn headers_that_get_no_sender() {
        let with_sender = Message::signal("/a", "a.b", "C")
            .sender(":busd.2")
            .build(&())
            .unwrap();
        assert_eq!(add_sender(with_sender.data(), &name()), None);

        let mut bytes = signal(0, 0).data().to_vec();
        assert!(add_sender(&bytes, &name()).is_some());
        // The first field is the path. These are the codes of a field that the bus doesn't know, of
        // the interface, whose value is a string, and of no field.
        for code in [10, 2, 0] {
            bytes[FIELDS] = code;
            assert_eq!(add_sender(&bytes, &name()), None, "{code}");
        }

        // The number of file descriptors, several times.
        for (num_fields, added) in [(8, true), (9, false)] {
            let fields = [9, 1, b'u', 0, 0, 0, 0, 0].repeat(num_fields);
            set_u32(&mut bytes, BODY_LEN, 0);
            set_u32(&mut bytes, FIELDS_LEN, fields.len());
            bytes.truncate(FIELDS);
            bytes.extend_from_slice(&fields);
            assert_eq!(add_sender(&bytes, &name()).is_some(), added, "{num_fields}");
        }
    }

    /// A message gets the field only if the specification allows a message of the length that it
    /// then has: 128 MiB at most.
    #[test]
    fn longest_message() {
        const MAX_LEN: usize = 128 * 1024 * 1024;

        let msg = signal(0, 0);
        let mut bytes = msg.data().to_vec();
        let header_len = bytes.len() - msg.body().len();
        let field_len = add_sender(&bytes, &name()).unwrap().len() - bytes.len();
        for (len, added) in [(MAX_LEN - field_len, true), (MAX_LEN, false)] {
            set_u32(&mut bytes, BODY_LEN, len - header_len);
            assert_eq!(add_sender(&bytes, &name()).is_some(), added, "{len}");
        }
    }

    /// Set the number at `offset` in `bytes`, the start of a message of the native byte order.
    fn set_u32(bytes: &mut [u8], offset: usize, value: usize) {
        let value = u32::try_from(value).unwrap();
        bytes[offset..][..4].copy_from_slice(&value.to_ne_bytes());
    }

    /// Where the length of the body lies in a message.
    const BODY_LEN: usize = 4;
}
