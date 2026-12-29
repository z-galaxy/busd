use std::cell::OnceCell;

use zbus::{
    match_rule::PathSpec,
    message::Header,
    names::{BusName, UniqueName},
    wire::Endian,
    MatchRule, Message, Signature,
};

use crate::name_registry::NameRegistry;

/// What match rules look at in a message.
///
/// The bus checks a message against the rules of all its clients. It reads the arguments of the
/// message once for all of them, when it comes to the first rule that depends on them.
#[derive(Debug)]
pub struct Facts<'m> {
    msg: &'m Message,
    header: &'m Header<'m>,
    arguments: OnceCell<Vec<Argument<'m>>>,
    /// The first argument, if it is a name.
    first_name: OnceCell<Option<BusName<'m>>>,
}

impl<'m> Facts<'m> {
    /// The facts of `msg`, whose header is `header`.
    pub fn new(msg: &'m Message, header: &'m Header<'m>) -> Self {
        Self {
            msg,
            header,
            arguments: OnceCell::new(),
            first_name: OnceCell::new(),
        }
    }

    /// The header of the message.
    pub fn header(&self) -> &'m Header<'m> {
        self.header
    }

    /// Whether the message has all that `rule` asks for. `names` tells the owners of the well-known
    /// names.
    pub(super) fn satisfy(&self, rule: &MatchRule<'_>, names: &NameRegistry) -> bool {
        let header = self.header;

        // The arguments come last because the bus has to read the body for them.
        rule.msg_type()
            .is_none_or(|msg_type| header.message_type() == msg_type)
            && rule
                .interface()
                .is_none_or(|interface| header.interface() == Some(interface))
            && rule
                .member()
                .is_none_or(|member| header.member() == Some(member))
            && rule.path_spec().is_none_or(|spec| self.is_at(spec))
            && rule
                .sender()
                .is_none_or(|sender| self.is_from(sender, names))
            && rule
                .destination()
                .is_none_or(|destination| self.is_for(destination, names))
            && rule
                .arg0ns()
                .is_none_or(|namespace| self.starts_with_name_in(namespace))
            && rule
                .args()
                .iter()
                .all(|(n, value)| self.argument(*n) == Argument::String(value.as_bytes()))
            && rule
                .arg_paths()
                .iter()
                .all(|(n, path)| self.argument(*n).is_path_along(path))
    }

    /// Whether the message is a call to, or a signal of, the object or one of the objects of
    /// `spec`.
    fn is_at(&self, spec: &PathSpec<'_>) -> bool {
        self.header.path().is_some_and(|path| match spec {
            PathSpec::Path(expected) => path == expected,
            PathSpec::PathNamespace(namespace) => {
                *namespace == "/" || is_within(path, namespace, '/')
            }
        })
    }

    /// Whether the message comes from `sender`, by its unique name or by a name that it owns in
    /// `names`. No message comes from a name that has no owner.
    fn is_from(&self, sender: &BusName<'_>, names: &NameRegistry) -> bool {
        match sender {
            BusName::Unique(name) => self.header.sender() == Some(name),
            BusName::WellKnown(name) => names
                .lookup(name)
                .is_some_and(|owner| self.header.sender() == Some(owner)),
        }
    }

    /// Whether the message goes to `destination`, by its unique name or by a name that it owns in
    /// `names`. As in dbus-broker, a message without a destination, such as a broadcast signal,
    /// counts too.
    fn is_for(&self, destination: &UniqueName<'_>, names: &NameRegistry) -> bool {
        match self.header.destination() {
            Some(BusName::Unique(name)) => name == destination,
            Some(BusName::WellKnown(name)) => {
                names.lookup(name).is_some_and(|owner| owner == destination)
            }
            None => true,
        }
    }

    /// Whether the first argument of the message is a name within `namespace`: `namespace` itself,
    /// or `namespace`, a `.` and more.
    fn starts_with_name_in(&self, namespace: &str) -> bool {
        self.first_name()
            .is_some_and(|name| is_within(name, namespace, '.'))
    }

    /// The first argument of the message, if it is a bus name or an interface name. Each valid
    /// interface name is a valid bus name.
    fn first_name(&self) -> Option<&BusName<'m>> {
        let first_name = self.first_name.get_or_init(|| match self.argument(0) {
            Argument::String(name) => str::from_utf8(name).ok()?.try_into().ok(),
            _ => None,
        });

        first_name.as_ref()
    }

    /// The argument `n` of the message.
    fn argument(&self, n: u8) -> Argument<'m> {
        let arguments = self
            .arguments
            .get_or_init(|| arguments(self.msg, self.header));

        arguments
            .get(usize::from(n))
            .copied()
            .unwrap_or(Argument::Other)
    }
}

/// What match rules look at in an argument of a message.
///
/// Strings and paths are bytes here. The bus checked that they are valid as it read the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Argument<'m> {
    String(&'m [u8]),
    Path(&'m [u8]),
    /// An argument of another type, or no argument at all. No rule matches it.
    Other,
}

impl Argument<'_> {
    /// Whether the argument is `path`, below `path` or above it, as a rule with an `arg0path` asks
    /// for.
    ///
    /// The one of the two that is above the other has to end with a `/`. The argument may be a
    /// string.
    fn is_path_along(self, path: &str) -> bool {
        let (Self::String(argument) | Self::Path(argument)) = self else {
            return false;
        };
        let path = path.as_bytes();
        let is_above = |directory: &[u8], path: &[u8]| {
            directory.ends_with(b"/") && path.starts_with(directory)
        };

        argument == path || is_above(path, argument) || is_above(argument, path)
    }
}

/// Whether `name` is `namespace`, or `namespace` followed by `separator` and more.
fn is_within(name: &str, namespace: &str, separator: char) -> bool {
    name.strip_prefix(namespace)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(separator))
}

/// The arguments of `msg`, up to the last one that match rules can look at. The header of `msg` is
/// `header`.
///
/// They end at the first one that isn't what the signature of the body says. The body of a message
/// that the bus passes on has none of those.
fn arguments<'m>(msg: &'m Message, header: &'m Header<'m>) -> Vec<Argument<'m>> {
    let mut values = Values::of_body(msg);
    let mut next = |signature| values.next(signature);

    match header.signature() {
        Signature::Unit => Vec::new(),
        Signature::Structure(arguments) => arguments
            .iter()
            .take(MAX_ARGUMENTS)
            .map_while(next)
            .collect(),
        argument => next(argument).into_iter().collect(),
    }
}

/// The values of a body, one after the other.
struct Values<'m> {
    body: &'m [u8],
    endian: Endian,
    /// Where the next value starts in the body, before its padding.
    position: usize,
}

impl<'m> Values<'m> {
    /// The values of the body of `msg`.
    fn of_body(msg: &'m Message) -> Self {
        let header = msg.primary_header();
        let bytes: &[u8] = msg.data();

        Self {
            body: &bytes[bytes.len() - header.body_len() as usize..],
            endian: header.endian_sig().into(),
            position: 0,
        }
    }

    /// The next value. Its type is `signature`.
    ///
    /// This goes past an array in one step, however long the array is.
    fn next(&mut self, signature: &Signature) -> Option<Argument<'m>> {
        match signature {
            Signature::Str => return self.string().map(Argument::String),
            Signature::ObjectPath => return self.string().map(Argument::Path),
            Signature::Signature => {
                self.signature()?;
            }
            Signature::Variant => {
                let signature = Signature::from_bytes(self.signature()?).ok()?;
                self.next(&signature)?;
            }
            Signature::Array(element) => self.skip_array(element.alignment_dbus())?,
            Signature::Dict { .. } => self.skip_array(8)?,
            Signature::Structure(fields) => {
                self.align(8);
                for field in fields.iter() {
                    self.next(field)?;
                }
            }
            // The other types are of a fixed size, and their alignment is the same as their size.
            fixed => {
                let size = fixed.alignment_dbus();
                self.align(size);
                self.take(size)?;
            }
        }

        Some(Argument::Other)
    }

    /// The bytes of a string or of an object path.
    fn string(&mut self) -> Option<&'m [u8]> {
        let len = self.u32()?;

        self.terminated(len as usize)
    }

    /// The bytes of a signature.
    fn signature(&mut self) -> Option<&'m [u8]> {
        let len = self.take(1)?[0];

        self.terminated(len.into())
    }

    /// Go past an array of elements of `alignment`.
    fn skip_array(&mut self, alignment: usize) -> Option<()> {
        let len = self.u32()?;
        self.align(alignment);

        self.take(len as usize).map(|_| ())
    }

    fn u32(&mut self) -> Option<u32> {
        self.align(4);

        self.take(4).map(|bytes| self.endian.read_u32(bytes))
    }

    /// The next `len` bytes. This goes past the 0 after them too.
    fn terminated(&mut self, len: usize) -> Option<&'m [u8]> {
        let bytes = self.take(len)?;
        self.take(1)?;

        Some(bytes)
    }

    /// Go past the padding of a value of `alignment`.
    fn align(&mut self, alignment: usize) {
        self.position = self.position.next_multiple_of(alignment);
    }

    /// The next `len` bytes.
    fn take(&mut self, len: usize) -> Option<&'m [u8]> {
        let bytes = self.body.get(self.position..)?.get(..len)?;
        self.position += len;

        Some(bytes)
    }
}

/// How many arguments of a message match rules can look at. The specification sets this limit.
const MAX_ARGUMENTS: usize = 64;
