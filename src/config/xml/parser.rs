//! The parser of the XML of configuration files.
//!
//! The configuration only takes elements, their attributes and their text, so rather than a
//! general-purpose XML library, this is a small [`winnow`] parser of the elements of
//! `<busconfig>`, which builds the [`Document`] directly: a function for each kind of element says
//! which attributes it takes, and what content. What else a document may hold (the XML
//! declaration, a doctype, comments and processing instructions) is recognised only well enough to
//! be skipped.
//!
//! busd takes only numeric character references, such as `&#65;`, and the five entities that XML
//! predefines, such as `&amp;`. That holds in the text that it reads and in every attribute value,
//! even those of the attributes that it ignores. Unlike dbus-daemon, it skips the doctype, so it
//! can't resolve the entities that the doctype declares.
//!
//! A document is read as XML 1.0, whatever version its declaration names, as dbus-daemon reads it:
//! NEL (U+0085) and U+2028, which XML 1.1 takes for line ends, are characters like any other, and
//! a character reference may stand for no character that XML 1.0 leaves out, such as `&#1;`.
//!
//! As dbus-broker does, busd ignores what the configuration doesn't take, with a warning: unknown
//! or misplaced elements, along with all that they hold, misplaced text, unknown or invalid
//! attributes, policies and rules whose attributes don't say what they are about, and limits that
//! it doesn't know. An attribute that is ignored doesn't narrow its rule, which then means more
//! than it says. The bus makes no use of `<auth>`, of some limits and of the `log` of a rule, so
//! busd skips them without checking what they say. It still fails on an `<apparmor>` or a
//! `<selinux>`, which it doesn't support, on a `<type>` that it doesn't know, and on an `<include>`
//! that names no file.
//!
//! busd also ignores a `<limit>` that doesn't hold a number, with a warning. The limit then keeps
//! the value that a `<limit>` before it set, or else its default. dbus-broker sets it to 0.
//!
//! It is lenient about the XML too, where the configuration is unambiguous all the same: whatever
//! follows the root element is ignored; the XML declaration is skipped unchecked, as any processing
//! instruction is; names are read up to the next delimiter, unchecked against the grammar of XML;
//! characters that XML leaves out, such as U+0001, are taken as they stand, as only those that
//! references stand for are checked; an attribute value may hold a `<`; and the content of the
//! elements that are ignored or that take none is skipped, its text unchecked, and its elements
//! checked no further than their tags, which must nest.

use std::{borrow::Cow, iter};

use anyhow::{Error, Result};
use winnow::{
    ascii::{digit1, hex_digit1, Caseless},
    combinator::{
        alt, backtrack_err, cond, cut_err, delimited, dispatch, eof, not, peek, preceded, repeat,
        repeat_till, seq, terminated,
    },
    error::{AddContext, ErrMode, FromExternalError, ParserError},
    stream::{AsChar, LocatingSlice, Location, Offset, Stateful, Stream},
    token::{any, one_of, rest, take_till, take_while},
    ModalResult, Parser,
};

use super::{Document, Element, IncludeElement, IncludeOption, RuleAttributes};
use crate::config::{limits::Limit, Access, BusType, MessageType, Policy, Rule};

/// The document of `text`, the XML of a configuration file, and a warning about each part of it
/// that is ignored and shouldn't go unnoticed.
pub(super) fn parse(text: &str) -> Result<(Document, Vec<String>)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // XML 1.0 folds the line ends of a document, `\r\n` or `\r`, to `\n` before anything else. The
    // document is read as XML 1.0 whatever version it names, so the line ends that only XML 1.1
    // has, NEL and U+2028, stand as they are.
    let text = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    };
    let mut input = Input {
        input: LocatingSlice::new(text.as_bytes()),
        state: State {
            document: &text,
            warnings: Vec::new(),
        },
    };
    let busconfig = match busconfig(&mut input) {
        Ok(busconfig) => busconfig,
        Err(ErrMode::Backtrack(error) | ErrMode::Cut(error)) => {
            return Err(Error::msg(error.message_in(&text)));
        }
        Err(ErrMode::Incomplete(_)) => return Err(Error::msg("incomplete document")),
    };
    let document = Document {
        busconfig,
        file_path: None,
    };
    let warnings = input.state.warnings.iter();

    Ok((
        document,
        warnings.map(|warning| warning.message_in(&text)).collect(),
    ))
}

/// The bytes of a document, which know the offset of each of its parts, for errors, and what the
/// parsers share.
type Input<'i> = Stateful<LocatingSlice<&'i [u8]>, State<'i>>;

/// What the parsers share.
#[derive(Debug)]
struct State<'i> {
    /// The string whose bytes are the input: the document without a BOM, its line ends folded.
    /// `text_of` slices names, values and text out of it by their offsets in the input.
    document: &'i str,
    /// The warnings about what has been read of it.
    warnings: Vec<ParseError>,
}

/// The result of a parser, which fails with a [`ParseError`].
type PResult<O> = ModalResult<O, ParseError>;

/// The elements of the `<busconfig>` of the document, its root element: all that the document
/// holds, but for what may stand before it, which is skipped (the XML declaration, a doctype,
/// comments, processing instructions and whitespace, which references and CDATA sections may stand
/// for too), and whatever follows it, which is ignored. A root element of any other name is ignored
/// too, with all that it holds.
fn busconfig(input: &mut Input<'_>) -> PResult<Vec<Element>> {
    let root = preceded(
        (ignorable, not(eof).context("no root element")),
        start_tag.context("content before the root element"),
    )
    .parse_next(input)?;

    if root.name != "busconfig" {
        let message = format!("unexpected root element `<{}>` ignored", root.name);
        warn(input, message, root.offset);
        skip(input, &root)?;

        return Ok(Vec::new());
    }

    no_attributes(input, &root);

    elements(input, &root, element)
}

/// The elements in the element whose start tag is `tag`, read through its end tag. `element` reads
/// each from its start tag on, given `tag` too, and gives `None` for one that is ignored. Text
/// between them is ignored.
fn elements<'i, T>(
    input: &mut Input<'i>,
    tag: &Tag<'i>,
    element: impl Fn(&mut Input<'i>, &Tag<'i>, Tag<'i>) -> PResult<Option<T>>,
) -> PResult<Vec<T>> {
    let mut element = |input: &mut Input<'i>| {
        let child = start_tag(input)?;

        element(input, tag, child)
    };
    let mut text = |input: &mut Input<'i>| ignored_text(input, tag).map(|()| None);
    let part = dispatch! {ahead;
        // A CDATA section.
        [b'<', b'!', ..] => text,
        [b'<', ..] => element,
        _ => text,
    };
    let elements =
        repeat(0.., terminated(part, ignorable)).fold(Vec::new, |mut elements, element| {
            elements.extend(element);

            elements
        });

    content(tag, preceded(ignorable, elements)).parse_next(input)
}

/// Skips text in the element whose start tag is `tag`, which takes none.
fn ignored_text<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<()> {
    let text = alt((character_data.void(), cdata.void()));
    let span = text.span().parse_next(input)?;
    let message = format!("unexpected text in `<{}>` ignored", tag.name);
    warn(input, message, span.start);

    Ok(())
}

/// The element whose start tag is `tag`, of the `<busconfig>` whose start tag is `busconfig`, read
/// through its end tag, or `None` if it is ignored.
fn element<'i>(
    input: &mut Input<'i>,
    busconfig: &Tag<'i>,
    tag: Tag<'i>,
) -> PResult<Option<Element>> {
    if let Some(element) = element_without_content(tag.name) {
        no_attributes(input, &tag);
        no_content(input, &tag)?;

        return Ok(Some(element));
    }

    let element = match tag.name {
        // The bus makes no use of it, whatever it holds.
        "auth" => skip(input, &tag).map(|()| Element::Auth),
        "include" => include(input, &tag).map(Element::Include),
        "includedir" => text_element(input, &tag).map(|path| Element::Includedir(path.into())),
        "limit" => return limit(input, &tag),
        "listen" => text_element(input, &tag).map(Element::Listen),
        "pidfile" => text_element(input, &tag).map(|path| Element::Pidfile(path.into())),
        "policy" => return Ok(policy(input, &tag)?.map(Element::Policy)),
        "servicedir" => text_element(input, &tag).map(|path| Element::Servicedir(path.into())),
        "servicehelper" => {
            text_element(input, &tag).map(|path| Element::Servicehelper(path.into()))
        }
        "type" => bus_type(input, &tag).map(Element::Type),
        "user" => text_element(input, &tag).map(Element::User),
        // A configuration with either of these counts on the bus to enforce it, which it can't.
        name @ ("apparmor" | "selinux") => Err(ParseError::cut(
            format!("`<{name}>` is not supported"),
            tag.offset,
        )),
        _ => {
            ignore(input, busconfig, &tag)?;

            return Ok(None);
        }
    };

    element.map(Some)
}

/// The element of `<busconfig>` named `name`, if it is one that takes no content.
fn element_without_content(name: &str) -> Option<Element> {
    let element = match name {
        "allow_anonymous" => Element::AllowAnonymous,
        "fork" => Element::Fork,
        "keep_umask" => Element::KeepUmask,
        "standard_session_servicedirs" => Element::StandardSessionServicedirs,
        "standard_system_servicedirs" => Element::StandardSystemServicedirs,
        "syslog" => Element::Syslog,
        _ => return None,
    };

    Some(element)
}

/// The `<include>` whose start tag is `tag`, read through its end tag: the file that it names,
/// and how.
fn include<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<IncludeElement> {
    let mut include = IncludeElement::default();
    for attribute in &tag.attributes {
        let option = match attribute.name {
            "ignore_missing" => &mut include.ignore_missing,
            "if_selinux_enabled" => &mut include.if_selinux_enable,
            "selinux_root_relative" => &mut include.selinux_root_relative,
            _ => {
                unknown_attribute(input, tag, attribute);

                continue;
            }
        };
        if let Some(value) = attribute.parse(input, tag, include_option) {
            *option = value;
        }
    }
    let file_path = text(input, tag)?;
    if is_blank(&file_path) {
        return Err(ParseError::cut("`<include>` names no file", tag.offset));
    }
    include.file_path = file_path.into();

    Ok(include)
}

/// The `<limit>` whose start tag is `tag`, read through its end tag, or `None` if it is ignored.
fn limit<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<Option<Element>> {
    let mut name = None;
    for attribute in &tag.attributes {
        match attribute.name {
            "name" => name = Some(attribute),
            _ => unknown_attribute(input, tag, attribute),
        }
    }
    let Some(name) = name else {
        malformed(input, tag, "missing attribute `name`")?;

        return Ok(None);
    };
    let Some(Some(limit)) = name.parse(input, tag, limit_name) else {
        skip(input, tag)?;

        return Ok(None);
    };
    let value = text(input, tag)?;
    // Text often has whitespace after a number, such as a line break. `number` takes none.
    let limit = number(value.trim_end_matches(is_whitespace))
        .inspect_err(|expected| {
            let message = format!(
                "invalid value `{}` of the limit `{}` ignored: expected {expected}",
                value.escape_debug(),
                name.value,
            );
            warn(input, message, tag.offset);
        })
        .map(|value| Element::Limit(limit, value));

    Ok(limit.ok())
}

/// The `<policy>` whose start tag is `tag`, read through its end tag: whom it applies to, and its
/// rules. `None` if it is ignored.
fn policy<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<Option<Policy>> {
    // The attribute that says whom the policy applies to, and the policy that it makes, which has
    // no rules yet: they are the content of the element.
    let mut policy: Option<(&Attribute<'_>, Policy)> = None;
    for attribute in &tag.attributes {
        let new = match attribute.name {
            "at_console" => attribute
                .parse(input, tag, boolean)
                .map(|_| Policy::Unsupported),
            "context" => attribute.parse(input, tag, policy_context),
            "group" => Some(Policy::Group(Vec::new(), attribute.value.to_string())),
            "user" => Some(Policy::User(Vec::new(), attribute.value.to_string())),
            _ => {
                unknown_attribute(input, tag, attribute);

                None
            }
        };
        let Some(new) = new else {
            continue;
        };
        // The last one counts, as it does for dbus-broker.
        if let Some((old, _)) = policy.replace((attribute, new)) {
            replaced(input, tag, old, attribute.name);
        }
    }
    let Some((_, mut policy)) = policy else {
        let reason = "missing attribute `context`, `user`, `group` or `at_console`";
        malformed(input, tag, reason)?;

        return Ok(None);
    };
    match &mut policy {
        Policy::DefaultContext(rules)
        | Policy::Group(rules, _)
        | Policy::MandatoryContext(rules)
        | Policy::User(rules, _) => *rules = elements(input, tag, rule)?,
        // Ignore the rules of the unsupported `at_console` context, but keep a placeholder for
        // the policy. Otherwise, a configuration of a bus other than a system bus that has only
        // such policies would fall back to the open policy.
        Policy::Unsupported => {
            let message = "unsupported rules of an `at_console` policy ignored";
            warn(input, message, tag.offset);
            skip(input, tag)?;
        }
    }

    Ok(Some(policy))
}

/// The rule, an `<allow>` or a `<deny>`, whose start tag is `tag`, of the `<policy>` whose start
/// tag is `policy`, read through its end tag, or `None` if it is ignored.
fn rule<'i>(input: &mut Input<'i>, policy: &Tag<'i>, tag: Tag<'i>) -> PResult<Option<Rule>> {
    let access = match tag.name {
        "allow" => Access::Allow,
        "deny" => Access::Deny,
        _ => {
            ignore(input, policy, &tag)?;

            return Ok(None);
        }
    };
    let mut attributes = RuleAttributes::default();
    let mut destination_prefix = None;
    for attribute in &tag.attributes {
        let text = || Some(attribute.value.to_string());
        match attribute.name {
            "max_fds" => attributes.max_fds = attribute.parse(input, &tag, number),
            "min_fds" => attributes.min_fds = attribute.parse(input, &tag, number),
            "receive_error" => attributes.receive_error = text(),
            "receive_interface" => attributes.receive_interface = text(),
            "receive_member" => attributes.receive_member = text(),
            "receive_path" => attributes.receive_path = text(),
            "receive_sender" => attributes.receive_sender = text(),
            "receive_type" => attributes.receive_type = attribute.parse(input, &tag, message_type),
            "send_broadcast" => attributes.send_broadcast = attribute.parse(input, &tag, boolean),
            "send_destination" => attributes.send_destination = text(),
            "send_destination_prefix" => {
                attributes.send_destination_prefix = text();
                destination_prefix = Some(attribute);
            }
            "send_error" => attributes.send_error = text(),
            "send_interface" => attributes.send_interface = text(),
            "send_member" => attributes.send_member = text(),
            "send_path" => attributes.send_path = text(),
            "send_type" => attributes.send_type = attribute.parse(input, &tag, message_type),
            "receive_requested_reply" => {
                attributes.receive_requested_reply = attribute.parse(input, &tag, boolean)
            }
            "send_requested_reply" => {
                attributes.send_requested_reply = attribute.parse(input, &tag, boolean)
            }
            "eavesdrop" => attributes.eavesdrop = attribute.parse(input, &tag, boolean),
            "own" => attributes.own = text(),
            "own_prefix" => attributes.own_prefix = text(),
            "group" => attributes.group = text(),
            "user" => attributes.user = text(),
            // The bus makes no use of it, whatever its value.
            "log" => (),
            _ => unknown_attribute(input, &tag, attribute),
        }
    }
    if let (Some(_), Some(prefix)) = (&attributes.send_destination, destination_prefix) {
        replaced(input, &tag, prefix, "send_destination");
    }
    let rule = match attributes.into_rule(access) {
        Ok(rule) => rule,
        Err(reason) => {
            malformed(input, &tag, reason)?;

            return Ok(None);
        }
    };
    no_content(input, &tag)?;

    Ok(rule)
}

/// The bus type of the `<type>` whose start tag is `tag`, read through its end tag.
fn bus_type<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<BusType> {
    match text_element(input, tag)?.as_str() {
        "session" => Ok(BusType::Session),
        "system" => Ok(BusType::System),
        name => Err(ParseError::cut(
            format!("unknown type of bus `{name}`"),
            tag.offset,
        )),
    }
}

/// The text of the element whose start tag is `tag`, which takes no attributes, read through its
/// end tag.
fn text_element<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<String> {
    no_attributes(input, tag);

    text(input, tag)
}

/// The text of the element whose start tag is `tag`, read through its end tag: its character data,
/// with its references resolved, and the content of its CDATA sections, as it stands. Comments and
/// processing instructions are left out, and elements are ignored.
fn text<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<String> {
    let element = |input: &mut Input<'i>| {
        let child = start_tag(input)?;

        ignore(input, tag, &child)
    };
    let part = dispatch! {ahead;
        [b'<', b'!' | b'?', ..] => alt((
            cdata.map(Cow::Borrowed),
            alt((comment, processing_instruction, doctype)).default_value(),
        )),
        [b'<', ..] => element.default_value(),
        _ => character_data,
    };

    content(tag, repeat(0.., part)).parse_next(input)
}

/// Reads the element whose start tag is `tag`, which takes no content, through its end tag. What it
/// holds all the same is ignored.
fn no_content<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<()> {
    let ignored = |input: &mut Input<'i>| {
        let message = format!("unexpected content of `<{}>` ignored", tag.name);
        warn(input, message, tag.offset);

        skip(input, tag)
    };

    alt((backtrack_err(content(tag, ignorable)), ignored)).parse_next(input)
}

/// Runs `content` on what the element whose start tag is `tag` holds, and then reads the end tag.
/// A self-closing tag is followed by neither, and gives the default value.
fn content<'i, O: Default>(
    tag: &Tag<'i>,
    content: impl Parser<Input<'i>, O, ErrMode<ParseError>>,
) -> impl Parser<Input<'i>, O, ErrMode<ParseError>> {
    let content = terminated(content, cut_err(end_tag(tag.name)));

    cond(!tag.self_closing, content).map(Option::unwrap_or_default)
}

/// Skips what may stand before the root element, and between elements: whitespace, which references
/// and CDATA sections may stand for too, comments, processing instructions, such as the XML
/// declaration, and a doctype.
fn ignorable(input: &mut Input<'_>) -> PResult<()> {
    let part = dispatch! {ahead;
        [b'<', b'!' | b'?', ..] => alt((
            comment,
            processing_instruction,
            doctype,
            cdata.verify(|text: &str| is_blank(text)).void(),
        )),
        [b'&', ..] => reference.verify(|c| is_whitespace(*c)).void(),
        _ => whitespace1,
    };

    repeat(0.., part).parse_next(input)
}

/// Ignores the element whose start tag is `tag`, which the element whose start tag is `parent`
/// doesn't take: skips it through its end tag.
fn ignore<'i>(input: &mut Input<'i>, parent: &Tag<'i>, tag: &Tag<'i>) -> PResult<()> {
    let message = format!(
        "unexpected element `<{}>` in `<{}>` ignored",
        tag.name, parent.name,
    );
    warn(input, message, tag.offset);

    skip(input, tag)
}

/// Ignores the element whose start tag is `tag`, whose attributes don't make sense, as `reason`
/// says: skips it through its end tag.
fn malformed<'i>(input: &mut Input<'i>, tag: &Tag<'i>, reason: &str) -> PResult<()> {
    let message = format!("malformed element `<{}>` ignored: {reason}", tag.name);
    warn(input, message, tag.offset);

    skip(input, tag)
}

/// Ignores the attributes of the element whose start tag is `tag`, which takes none.
fn no_attributes(input: &mut Input<'_>, tag: &Tag<'_>) {
    for attribute in &tag.attributes {
        unknown_attribute(input, tag, attribute);
    }
}

/// Ignores `attribute`, which the element whose start tag is `tag` doesn't take.
fn unknown_attribute(input: &mut Input<'_>, tag: &Tag<'_>, attribute: &Attribute<'_>) {
    let message = format!(
        "unexpected attribute `{}` on `<{}>` ignored",
        attribute.name, tag.name,
    );
    warn(input, message, attribute.offset);
}

/// Ignores `attribute`, of the element whose start tag is `tag`, whose attribute `by` counts
/// instead.
fn replaced(input: &mut Input<'_>, tag: &Tag<'_>, attribute: &Attribute<'_>, by: &str) {
    let message = format!(
        "attribute `{}` on `<{}>` ignored: `{by}` replaces it",
        attribute.name, tag.name,
    );
    warn(input, message, attribute.offset);
}

/// Skips the content of the element whose start tag is `tag`, through its end tag, whatever it
/// holds.
fn skip<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<()> {
    // The elements that are open, the innermost last, in a vector rather than on the stack, so that
    // no document nests them too deep.
    let mut open = Vec::from_iter(tag.opens());
    while let Some(name) = open.last() {
        let tag = alt((start_tag.map(Some), end_tag(name).map(|()| None)));
        match preceded(anything_but_tags, cut_err(tag)).parse_next(input)? {
            Some(child) => open.extend(child.opens()),
            None => _ = open.pop(),
        }
    }

    Ok(())
}

/// Skips what stands before the next tag, whatever it is.
fn anything_but_tags(input: &mut Input<'_>) -> PResult<()> {
    let part = dispatch! {ahead;
        [b'<', b'!' | b'?', ..] => alt((comment, processing_instruction, doctype, cdata.void())),
        _ => take_till(1.., b'<').void(),
    };

    repeat(0.., part).parse_next(input)
}

/// What is left of the document.
fn ahead<'i>(input: &mut Input<'i>) -> PResult<&'i [u8]> {
    peek(rest).parse_next(input)
}

/// A document type declaration, such as `<!DOCTYPE busconfig PUBLIC "…" "…">`. It ends at the first
/// `>` that stands outside of its quoted literals and of its internal subset.
fn doctype(input: &mut Input<'_>) -> PResult<()> {
    let part = alt((
        take_till(1.., (b'"', b'\'', b'[', b'>')).void(),
        quoted,
        internal_subset,
    ));

    delimited(
        Caseless("<!DOCTYPE"),
        cut_err(repeat(0.., part)),
        cut_err(b'>'),
    )
    .context("malformed doctype")
    .parse_next(input)
}

/// The internal subset of a doctype, `[…]`, which holds declarations, comments and processing
/// instructions of its own.
fn internal_subset(input: &mut Input<'_>) -> PResult<()> {
    let part = dispatch! {peek(any);
        b'"' | b'\'' => quoted,
        b'<' => alt((comment, processing_instruction, b'<'.void())),
        _ => take_till(1.., (b'"', b'\'', b']', b'<')).void(),
    };

    delimited(b'[', repeat(0.., part), b']').parse_next(input)
}

/// A quoted literal of a doctype.
fn quoted(input: &mut Input<'_>) -> PResult<()> {
    alt((enclosed("\"", "\""), enclosed("'", "'")))
        .void()
        .parse_next(input)
}

/// A comment.
fn comment(input: &mut Input<'_>) -> PResult<()> {
    enclosed("<!--", "-->")
        .void()
        .context("unterminated comment")
        .parse_next(input)
}

/// The content of a CDATA section.
fn cdata<'i>(input: &mut Input<'i>) -> PResult<&'i str> {
    enclosed("<![CDATA[", "]]>")
        .context("unterminated CDATA section")
        .parse_next(input)
}

/// A processing instruction, or the XML declaration.
fn processing_instruction(input: &mut Input<'_>) -> PResult<()> {
    enclosed("<?", "?>")
        .void()
        .context("unterminated processing instruction")
        .parse_next(input)
}

/// What stands between `open` and the first `close` after it.
fn enclosed<'i>(
    open: &'static str,
    close: &'static str,
) -> impl Parser<Input<'i>, &'i str, ErrMode<ParseError>> {
    // This goes from one first byte of `close` to the next, where `take_until` would compare
    // `close` with what stands at every offset, which makes long comments slow to read.
    let step = (any, take_till(0.., close.as_bytes()[0]));
    let enclosed = repeat_till(0.., step, peek(close)).map(|((), _)| ());

    delimited(open, cut_err(text_of(enclosed)), close)
}

/// The start tag of an element, such as `<allow own="org.example">`, or `<allow … />` for an
/// element without content.
struct Tag<'i> {
    name: &'i str,
    attributes: Vec<Attribute<'i>>,
    self_closing: bool,
    /// The offset of the tag in the document.
    offset: usize,
}

impl<'i> Tag<'i> {
    /// The name of the element that this opens, if an end tag is to close it.
    fn opens(&self) -> Option<&'i str> {
        (!self.self_closing).then_some(self.name)
    }
}

/// A start tag, from its `<` on.
fn start_tag<'i>(input: &mut Input<'i>) -> PResult<Tag<'i>> {
    seq! {Tag {
        offset: offset,
        // An end tag, a comment and the like start with a `<` too.
        _: (b'<', not(one_of((b'/', b'!', b'?')))),
        name: cut_err(xml_name.context("malformed start tag")),
        attributes: cut_err(attributes),
        _: whitespace,
        self_closing: cut_err(alt(("/>".value(true), b'>'.value(false))))
            .context("malformed start tag"),
    }}
    .parse_next(input)
}

/// The end tag of the element `name`, such as `</policy>`.
fn end_tag<'i>(name: &'i str) -> impl Parser<Input<'i>, (), ErrMode<ParseError>> {
    ("</", name, whitespace, b'>')
        .void()
        .context_with(move || iter::once(format!("expected `</{name}>`")))
}

/// An attribute of a start tag.
struct Attribute<'i> {
    name: &'i str,
    /// The value, its references resolved and its whitespace normalized.
    value: Cow<'i, str>,
    /// The offset of the attribute in the document.
    offset: usize,
}

impl Attribute<'_> {
    /// The value, as `parse` reads it. If that fails, with what it expects, the attribute, of the
    /// element whose start tag is `tag`, is ignored.
    fn parse<T>(
        &self,
        input: &mut Input<'_>,
        tag: &Tag<'_>,
        parse: impl FnOnce(&str) -> Result<T, &'static str>,
    ) -> Option<T> {
        parse(&self.value)
            .inspect_err(|expected| {
                let message = format!(
                    "invalid value `{}` of `{}` on `<{}>` ignored: expected {expected}",
                    self.value.escape_debug(),
                    self.name,
                    tag.name,
                );
                warn(input, message, self.offset);
            })
            .ok()
    }
}

/// The attributes of a start tag, after its name: each after whitespace, as XML requires, and none
/// given twice.
fn attributes<'i>(input: &mut Input<'i>) -> PResult<Vec<Attribute<'i>>> {
    repeat(0.., preceded(whitespace1, attribute))
        .try_fold(Vec::new, |mut attributes: Vec<Attribute<'i>>, attribute| {
            if attributes.iter().any(|other| other.name == attribute.name) {
                let message = format!("attribute `{}` given twice", attribute.name);

                return Err(ParseError::new(message, attribute.offset));
            }
            attributes.push(attribute);

            Ok(attributes)
        })
        .parse_next(input)
}

/// An attribute, such as `own="org.example"`.
fn attribute<'i>(input: &mut Input<'i>) -> PResult<Attribute<'i>> {
    seq! {Attribute {
        offset: offset,
        name: xml_name,
        _: cut_err((whitespace, b'=', whitespace)),
        value: cut_err(attribute_value),
    }}
    .context("malformed attribute")
    .parse_next(input)
}

/// The offset in the document of what comes next.
fn offset(input: &mut Input<'_>) -> PResult<usize> {
    Ok(input.current_token_start())
}

/// The name of an element or an attribute: all that stands up to a delimiter. Names are only ever
/// compared with those of the configuration, so they aren't checked against the grammar of XML.
fn xml_name<'i>(input: &mut Input<'i>) -> PResult<&'i str> {
    text_of(take_while(1.., |b| {
        !is_whitespace(b) && !matches!(b, b'=' | b'/' | b'>' | b'<')
    }))
    .parse_next(input)
}

/// Whitespace, of one character at least.
fn whitespace1(input: &mut Input<'_>) -> PResult<()> {
    // This is faster than `take_while(1.., is_whitespace)`, which the compiler doesn't inline.
    (one_of(is_whitespace), whitespace).void().parse_next(input)
}

/// Whitespace, if any.
fn whitespace<'i>(input: &mut Input<'i>) -> PResult<&'i [u8]> {
    take_while(0.., is_whitespace).parse_next(input)
}

/// The value of an attribute, in quotes, with its references resolved and each of its whitespace
/// characters a space, as XML has it, but for those of references.
fn attribute_value<'i>(input: &mut Input<'i>) -> PResult<Cow<'i, str>> {
    one_of((b'"', b'\'')).flat_map(value_in).parse_next(input)
}

/// An attribute value in quotes of this kind, past the first of them.
fn value_in<'i>(quote: u8) -> impl Parser<Input<'i>, Cow<'i, str>, ErrMode<ParseError>> {
    let special = move |b| b == quote || matches!(b, b'&' | b'\t' | b'\n');
    let part = dispatch! {peek(any);
        b'&' => reference.map(|c| Cow::Owned(c.into())),
        b'\t' | b'\n' => any.value(Cow::Borrowed(" ")),
        _ => text_of(take_till(1.., special)).map(Cow::Borrowed),
    };

    repeat_till(0.., part, quote).map(|(value, _)| value)
}

/// Character data, up to the next tag, with its references resolved.
fn character_data<'i>(input: &mut Input<'i>) -> PResult<Cow<'i, str>> {
    let part = dispatch! {peek(any);
        b'&' => reference.map(|c| Cow::Owned(c.into())),
        _ => text_of(take_till(1.., (b'<', b'&'))).map(Cow::Borrowed),
    };

    repeat(1.., part).parse_next(input)
}

/// A reference, such as `&amp;`, `&#65;` or `&#x41;`: the character that it stands for.
fn reference(input: &mut Input<'_>) -> PResult<char> {
    let character = delimited("&#", cut_err(character_number), cut_err(b';'))
        .context("invalid character reference");
    let entity =
        delimited(b'&', cut_err(entity), cut_err(b';')).context("invalid entity reference");

    alt((character, entity)).parse_next(input)
}

/// The name of an entity that XML predefines, such as `amp`: the character that it stands for.
fn entity(input: &mut Input<'_>) -> PResult<char> {
    alt((
        "amp".value('&'),
        "lt".value('<'),
        "gt".value('>'),
        "quot".value('"'),
        "apos".value('\''),
    ))
    .parse_next(input)
}

/// The number of a character reference, such as `65` or, in hexadecimal, `x41`: the character that
/// it stands for.
fn character_number(input: &mut Input<'_>) -> PResult<char> {
    let hexadecimal = text_of(hex_digit1).verify_map(|n| u32::from_str_radix(n, 16).ok());

    alt((preceded(b'x', hexadecimal), digit1.parse_to()))
        .verify_map(char::from_u32)
        .verify(|c| is_char(*c))
        .parse_next(input)
}

/// The part of the document that `parser` reads, as text.
///
/// Both of its ends must be character boundaries, as those next to ASCII characters are, or this
/// panics.
fn text_of<'i, O>(
    parser: impl Parser<Input<'i>, O, ErrMode<ParseError>>,
) -> impl Parser<Input<'i>, &'i str, ErrMode<ParseError>> {
    let mut parser = parser.span();

    move |input: &mut Input<'i>| {
        let span = parser.parse_next(input)?;

        Ok(&input.state.document[span])
    }
}

/// Whether `c` is a character that an XML 1.0 document may hold.
fn is_char(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

/// Whether `text` is whitespace alone.
fn is_blank(text: &str) -> bool {
    text.chars().all(is_whitespace)
}

/// The number of `value`, which whitespace may precede. On failure, what it expects.
fn number(value: &str) -> Result<u64, &'static str> {
    value
        .trim_start_matches(is_whitespace)
        .parse()
        .map_err(|_| "a number from 0 to 18446744073709551615")
}

/// The limit that `value` names, or `None` if the bus makes no use of the limit. On failure, what
/// it expects.
fn limit_name(value: &str) -> Result<Option<Limit>, &'static str> {
    let limit = match value {
        "max_connections_per_user" => Limit::MaxConnectionsPerUser,
        "max_match_rules_per_connection" => Limit::MaxMatchRulesPerConnection,
        "max_outgoing_bytes" => Limit::MaxOutgoingBytes,
        "max_outgoing_unix_fds" => Limit::MaxOutgoingUnixFds,
        // Those that only dbus-daemon goes by.
        "auth_timeout"
        | "max_completed_connections"
        | "max_connections_per_container"
        | "max_container_metadata_bytes"
        | "max_containers"
        | "max_containers_per_user"
        | "max_incoming_bytes"
        | "max_incoming_unix_fds"
        | "max_incomplete_connections"
        | "max_message_size"
        | "max_message_unix_fds"
        | "max_names_per_connection"
        | "max_pending_service_starts"
        | "max_replies_per_connection"
        | "pending_fd_timeout"
        | "reply_timeout"
        | "service_start_timeout" => return Ok(None),
        _ => return Err("the name of a limit"),
    };

    Ok(Some(limit))
}

/// The boolean of `value`. On failure, what it expects.
fn boolean(value: &str) -> Result<bool, &'static str> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err("`true` or `false`"),
    }
}

/// Whether `c` is whitespace, as XML has it.
fn is_whitespace(c: impl AsChar) -> bool {
    matches!(c.as_char(), ' ' | '\t' | '\n' | '\r')
}

/// The type of messages that `value` names: `*` for any. On failure, what it expects.
fn message_type(value: &str) -> Result<MessageType, &'static str> {
    match value {
        "*" => Ok(MessageType::Any),
        "method_call" => Ok(MessageType::MethodCall),
        "method_return" => Ok(MessageType::MethodReturn),
        "signal" => Ok(MessageType::Signal),
        "error" => Ok(MessageType::Error),
        _ => Err("`method_call`, `method_return`, `signal`, `error` or `*`"),
    }
}

/// The policy, without its rules, of the context that `value` names. On failure, what it expects.
fn policy_context(value: &str) -> Result<Policy, &'static str> {
    match value {
        "default" => Ok(Policy::DefaultContext(Vec::new())),
        "mandatory" => Ok(Policy::MandatoryContext(Vec::new())),
        _ => Err("`default` or `mandatory`"),
    }
}

/// The option of an `<include>` that `value` gives. On failure, what it expects.
fn include_option(value: &str) -> Result<IncludeOption, &'static str> {
    match value {
        "yes" => Ok(IncludeOption::Yes),
        "no" => Ok(IncludeOption::No),
        _ => Err("`yes` or `no`"),
    }
}

/// Adds `message`, about what stands at `offset` in the document, to the warnings of `input`.
fn warn(input: &mut Input<'_>, message: impl Into<Cow<'static, str>>, offset: usize) {
    input.state.warnings.push(ParseError::new(message, offset));
}

/// What a document has wrong, and where.
#[derive(Debug)]
struct ParseError {
    /// What is wrong, unless no parser has said it yet.
    message: Option<Cow<'static, str>>,
    /// The offset in the document of what is wrong.
    offset: usize,
}

impl ParseError {
    fn new(message: impl Into<Cow<'static, str>>, offset: usize) -> Self {
        Self {
            message: Some(message.into()),
            offset,
        }
    }

    /// The same, as an error that ends the parsing.
    fn cut(message: impl Into<Cow<'static, str>>, offset: usize) -> ErrMode<Self> {
        ErrMode::Cut(Self::new(message, offset))
    }

    /// The message, which says where in `text`, the document, it is about: on which line, and in
    /// which column.
    fn message_in(&self, text: &str) -> String {
        let before = text.get(..self.offset).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap_or(before).chars().count() + 1;

        let message = self.message.as_deref().unwrap_or("malformed markup");

        format!("{message} at line {line}, column {column}")
    }
}

impl<'i> ParserError<Input<'i>> for ParseError {
    type Inner = Self;

    fn from_input(input: &Input<'i>) -> Self {
        Self {
            message: None,
            offset: input.current_token_start(),
        }
    }

    fn into_inner(self) -> Result<Self::Inner, Self> {
        Ok(self)
    }
}

impl<'i, C> AddContext<Input<'i>, C> for ParseError
where
    C: Into<Cow<'static, str>>,
{
    /// Keeps the message and the offset that a parser of a part has given, if any. Otherwise, the
    /// message is `context`, and the offset that of `start`.
    fn add_context(
        self,
        input: &Input<'i>,
        start: &<Input<'i> as Stream>::Checkpoint,
        context: C,
    ) -> Self {
        match self.message {
            Some(_) => self,
            None => Self::new(
                context,
                input.current_token_start() - input.offset_from(start),
            ),
        }
    }
}

impl<'i> FromExternalError<Input<'i>, Self> for ParseError {
    fn from_external_error(_: &Input<'i>, error: Self) -> Self {
        error
    }
}
