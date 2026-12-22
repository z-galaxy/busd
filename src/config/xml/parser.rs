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
//! attributes, and policies and rules whose attributes don't say what they are about. An attribute
//! that is ignored doesn't narrow its rule, which then means more than it says. The bus makes no
//! use of `<auth>`, `<limit>` and the `log` of a rule, so busd skips them without checking what
//! they say. It still fails on an `<apparmor>` or a `<selinux>`, which it doesn't support, on a
//! `<type>` that it doesn't know, and on an `<include>` that names no file.
//!
//! It is lenient about the XML too, where the configuration is unambiguous all the same: whatever
//! follows the root element is ignored; the XML declaration is skipped unchecked, as any processing
//! instruction is; names are read up to the next delimiter, unchecked against the grammar of XML;
//! characters that XML leaves out, such as U+0001, are taken as they stand, as only those that
//! references stand for are checked; an attribute value may hold a `<`; and the content of the
//! elements that are ignored or that take none is skipped, its text unchecked, and its elements
//! checked no further than their tags, which must nest.

use std::borrow::Cow;

use anyhow::{Error, Result};
use winnow::{
    ascii::Caseless,
    combinator::{alt, delimited, opt, preceded},
    error::ParserError,
    stream::{AsChar, LocatingSlice, Location, Stateful, Stream},
    token::{any, take_till, take_until, take_while},
    Parser,
};

use super::{Document, Element, IncludeElement, IncludeOption, RuleAttributes};
use crate::config::{Access, BusType, MessageType, Policy, Rule};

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
    let busconfig = busconfig(&mut input).map_err(|error| Error::msg(error.message_in(&text)))?;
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
type PResult<O> = Result<O, ParseError>;

/// The elements of the `<busconfig>` of the document, its root element: all that the document
/// holds, but for what may stand before it, which is skipped (the XML declaration, a doctype,
/// comments, processing instructions and whitespace, which references and CDATA sections may stand
/// for too), and whatever follows it, which is ignored. A root element of any other name is ignored
/// too, with all that it holds.
fn busconfig(input: &mut Input<'_>) -> PResult<Vec<Element>> {
    let before_root = |offset| ParseError::new("content before the root element", offset);
    let root = loop {
        let offset = input.current_token_start();
        match token(input)? {
            Token::Text(text) | Token::Cdata(text) if is_blank(text) => (),
            Token::Text(raw) if is_blank(&character_data(raw, offset)?) => (),
            Token::Ignored => (),
            Token::StartTag(root) => break root,
            Token::Text(raw) => return Err(before_root(past_whitespace(raw, offset))),
            Token::Cdata(_) | Token::EndTag(_) => return Err(before_root(offset)),
            Token::End => return Err(ParseError::new("no root element", offset)),
        }
    };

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
/// each from its start tag on, given `tag` too, and gives `None` for one that is ignored. Between
/// them, whitespace may stand, which references and CDATA sections may stand for too. Comments and
/// processing instructions are skipped, and other text is ignored.
fn elements<'i, T>(
    input: &mut Input<'i>,
    tag: &Tag<'i>,
    element: impl Fn(&mut Input<'i>, &Tag<'i>, Tag<'i>) -> PResult<Option<T>>,
) -> PResult<Vec<T>> {
    let mut elements = Vec::new();
    if tag.self_closing {
        return Ok(elements);
    }
    let ignored_text = || format!("unexpected text in `<{}>` ignored", tag.name);
    loop {
        let offset = input.current_token_start();
        match token(input)? {
            Token::Text(text) | Token::Cdata(text) if is_blank(text) => (),
            Token::Text(raw) if is_blank(&character_data(raw, offset)?) => (),
            Token::Ignored => (),
            Token::StartTag(child) => elements.extend(element(input, tag, child)?),
            Token::EndTag(name) => {
                tag.end(name, offset)?;

                return Ok(elements);
            }
            Token::Text(raw) => warn(input, ignored_text(), past_whitespace(raw, offset)),
            Token::Cdata(_) => warn(input, ignored_text(), offset),
            Token::End => return Err(tag.unterminated(offset)),
        }
    }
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
        // The bus makes no use of these two, whatever they hold.
        "auth" => skip(input, &tag).map(|_| Element::Auth),
        "limit" => skip(input, &tag).map(|_| Element::Limit),
        "include" => include(input, &tag).map(Element::Include),
        "includedir" => text_element(input, &tag).map(|path| Element::Includedir(path.into())),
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
        name @ ("apparmor" | "selinux") => Err(ParseError::new(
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
        return Err(ParseError::new("`<include>` names no file", tag.offset));
    }
    include.file_path = file_path.into();

    Ok(include)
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
        name => Err(ParseError::new(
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
    let mut text = String::new();
    if tag.self_closing {
        return Ok(text);
    }
    loop {
        let offset = input.current_token_start();
        match token(input)? {
            Token::Text(raw) => text.push_str(&character_data(raw, offset)?),
            Token::Cdata(raw) => text.push_str(raw),
            Token::Ignored => (),
            Token::EndTag(name) => {
                tag.end(name, offset)?;

                return Ok(text);
            }
            Token::StartTag(child) => ignore(input, tag, &child)?,
            Token::End => return Err(tag.unterminated(offset)),
        }
    }
}

/// Reads the element whose start tag is `tag`, which takes no content, through its end tag. What it
/// holds all the same is ignored.
fn no_content<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<()> {
    if skip(input, tag)? {
        let message = format!("unexpected content of `<{}>` ignored", tag.name);
        warn(input, message, tag.offset);
    }

    Ok(())
}

/// Ignores the element whose start tag is `tag`, which the element whose start tag is `parent`
/// doesn't take: skips it through its end tag.
fn ignore<'i>(input: &mut Input<'i>, parent: &Tag<'i>, tag: &Tag<'i>) -> PResult<()> {
    let message = format!(
        "unexpected element `<{}>` in `<{}>` ignored",
        tag.name, parent.name,
    );
    warn(input, message, tag.offset);
    skip(input, tag)?;

    Ok(())
}

/// Ignores the element whose start tag is `tag`, whose attributes don't make sense, as `reason`
/// says: skips it through its end tag.
fn malformed<'i>(input: &mut Input<'i>, tag: &Tag<'i>, reason: &str) -> PResult<()> {
    let message = format!("malformed element `<{}>` ignored: {reason}", tag.name);
    warn(input, message, tag.offset);
    skip(input, tag)?;

    Ok(())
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
/// holds. Returns whether that is more than comments, processing instructions and whitespace, which
/// references and CDATA sections may stand for too.
fn skip<'i>(input: &mut Input<'i>, tag: &Tag<'i>) -> PResult<bool> {
    if tag.self_closing {
        return Ok(false);
    }
    let mut has_content = false;
    // The elements that are open, the innermost last, in a vector rather than on the stack, so that
    // no document nests them too deep.
    let mut open = vec![tag.name];
    while let Some(&name) = open.last() {
        let offset = input.current_token_start();
        match token(input)? {
            Token::Text(raw) => has_content |= past_whitespace(raw, 0) < raw.len(),
            Token::Cdata(text) => has_content |= !is_blank(text),
            Token::Ignored => (),
            Token::StartTag(child) => {
                has_content = true;
                if !child.self_closing {
                    open.push(child.name);
                }
            }
            Token::EndTag(end) => {
                if end != name {
                    return Err(mismatched_end_tag(end, name, offset));
                }
                open.pop();
            }
            Token::End => return Err(unterminated_element(name, offset)),
        }
    }

    Ok(has_content)
}

/// A piece of a document.
enum Token<'i> {
    /// Character data, as it stands.
    Text(&'i str),
    /// The content of a CDATA section.
    Cdata(&'i str),
    /// A comment, a processing instruction or a doctype: nothing that the configuration takes
    /// from.
    Ignored,
    StartTag(Tag<'i>),
    /// An end tag, of the element of this name.
    EndTag(&'i str),
    /// The end of the document.
    End,
}

/// The next token of `input`.
fn token<'i>(input: &mut Input<'i>) -> PResult<Token<'i>> {
    if input.is_empty() {
        Ok(Token::End)
    } else if !input.starts_with(b"<") {
        text_of(take_till(1.., b'<'))
            .map(Token::Text)
            .parse_next(input)
    } else if input.starts_with(b"</") {
        end_tag(input).map(Token::EndTag)
    } else if input.starts_with(b"<!--") {
        enclosed(input, "<!--", "-->", "comment").map(|_| Token::Ignored)
    } else if input.starts_with(b"<![CDATA[") {
        enclosed(input, "<![CDATA[", "]]>", "CDATA section").map(Token::Cdata)
    } else if input.starts_with(b"<?") {
        enclosed(input, "<?", "?>", "processing instruction").map(|_| Token::Ignored)
    } else if input.starts_with(b"<!") {
        doctype(input).map(|()| Token::Ignored)
    } else {
        start_tag(input).map(Token::StartTag)
    }
}

/// A document type declaration, such as `<!DOCTYPE busconfig PUBLIC "…" "…">`, from its `<!` on.
/// It ends at the first `>` that stands outside of its quoted literals and of its internal subset,
/// `[…]`, which holds declarations, comments and processing instructions of its own.
fn doctype(input: &mut Input<'_>) -> PResult<()> {
    let offset = input.current_token_start();
    Caseless("<!DOCTYPE")
        .parse_next(input)
        .map_err(|_: ParseError| ParseError::new("malformed markup", offset))?;
    let unterminated = |_: ParseError| ParseError::new("unterminated doctype", offset);
    let mut in_subset = false;
    loop {
        if in_subset && input.starts_with(b"<!--") {
            enclosed(input, "<!--", "-->", "comment")?;
        } else if in_subset && input.starts_with(b"<?") {
            enclosed(input, "<?", "?>", "processing instruction")?;
        } else {
            match any.parse_next(input).map_err(unterminated)? {
                quote @ (b'"' | b'\'') => {
                    (take_until(0.., quote), any)
                        .parse_next(input)
                        .map_err(unterminated)?;
                }
                b'[' => in_subset = true,
                b']' => in_subset = false,
                b'>' if !in_subset => return Ok(()),
                _ => (),
            }
        }
    }
}

/// Reads `what`, a comment, a CDATA section or a processing instruction, which `input` starts
/// with, from its `open` through the first `close`, and returns what stands between the two.
fn enclosed<'i>(
    input: &mut Input<'i>,
    open: &'static str,
    close: &'static str,
    what: &str,
) -> PResult<&'i str> {
    let offset = input.current_token_start();
    let rest = &input.state.document[offset + open.len()..];
    // `str::find` skips ahead to `close`, where `take_until` would compare it with what stands at
    // every offset, which makes long comments slow to read.
    let Some(len) = rest.find(close) else {
        return Err(ParseError::new(format!("unterminated {what}"), offset));
    };
    input.next_slice(open.len() + len + close.len());

    Ok(&rest[..len])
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

impl Tag<'_> {
    /// Checks that `name`, of an end tag at `offset`, is the name of this element.
    fn end(&self, name: &str, offset: usize) -> PResult<()> {
        if name != self.name {
            return Err(mismatched_end_tag(name, self.name, offset));
        }

        Ok(())
    }

    /// The error of a document that ends at `offset`, within this element.
    fn unterminated(&self, offset: usize) -> ParseError {
        unterminated_element(self.name, offset)
    }
}

/// A start tag, from its `<` on.
fn start_tag<'i>(input: &mut Input<'i>) -> PResult<Tag<'i>> {
    let offset = input.current_token_start();
    let name = preceded(b'<', xml_name).parse_next(input)?;
    let attributes = attributes(input)?;
    let self_closing = preceded(whitespace, alt(("/>".value(true), b'>'.value(false))))
        .parse_next(input)
        .map_err(|_: ParseError| {
            ParseError::new(
                format!("malformed start tag of `<{name}>`"),
                input.current_token_start(),
            )
        })?;

    Ok(Tag {
        name,
        attributes,
        self_closing,
        offset,
    })
}

/// An end tag, such as `</policy>`, from its `<` on: the name of its element.
fn end_tag<'i>(input: &mut Input<'i>) -> PResult<&'i str> {
    delimited("</", xml_name, (whitespace, b'>')).parse_next(input)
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
    let mut attributes: Vec<Attribute<'i>> = Vec::new();
    while let Some((name, span)) =
        opt(preceded(whitespace1, xml_name.with_span())).parse_next(input)?
    {
        let malformed =
            |_: ParseError| ParseError::new(format!("malformed attribute `{name}`"), span.start);
        (whitespace, b'=', whitespace)
            .parse_next(input)
            .map_err(malformed)?;
        let (raw, value_span) = alt((
            delimited(b'"', text_of(take_until(0.., b'"')).with_span(), b'"'),
            delimited(b'\'', text_of(take_until(0.., b'\'')).with_span(), b'\''),
        ))
        .parse_next(input)
        .map_err(malformed)?;
        if attributes.iter().any(|attribute| attribute.name == name) {
            return Err(ParseError::new(
                format!("attribute `{name}` given twice"),
                span.start,
            ));
        }
        let value = attribute_value(raw)
            .map_err(|(message, at)| ParseError::new(message, value_span.start + at))?;
        attributes.push(Attribute {
            name,
            value,
            offset: span.start,
        });
    }

    Ok(attributes)
}

/// The name of an element or an attribute: all that stands up to a delimiter. Names are only ever
/// compared with those of the configuration, so they aren't checked against the grammar of XML.
fn xml_name<'i>(input: &mut Input<'i>) -> PResult<&'i str> {
    text_of(take_while(1.., |b| {
        !is_whitespace(b) && !matches!(b, b'=' | b'/' | b'>' | b'<')
    }))
    .parse_next(input)
}

/// Whitespace, if any.
fn whitespace<'i>(input: &mut Input<'i>) -> PResult<&'i [u8]> {
    take_while(0.., is_whitespace).parse_next(input)
}

/// Whitespace, of one character at least.
fn whitespace1<'i>(input: &mut Input<'i>) -> PResult<&'i [u8]> {
    take_while(1.., is_whitespace).parse_next(input)
}

/// `raw`, an attribute value as it stands between its quotes, with its references resolved and
/// each of its whitespace characters a space, as XML has it, but for those of references. On
/// failure, the error, and the offset in `raw` of the reference that it is about.
fn attribute_value(raw: &str) -> Result<Cow<'_, str>, (String, usize)> {
    if !raw.contains(['&', '\t', '\n']) {
        return Ok(Cow::Borrowed(raw));
    }

    let mut value = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find(['&', '\t', '\n']) {
        value.push_str(&rest[..i]);
        let (c, len) = if rest.as_bytes()[i] == b'&' {
            reference(&rest[i..]).map_err(|e| (e, raw.len() - rest.len() + i))?
        } else {
            (' ', 1)
        };
        value.push(c);
        rest = &rest[i + len..];
    }
    value.push_str(rest);

    Ok(Cow::Owned(value))
}

/// `raw`, character data as it stands at `offset` in the document, with its references resolved.
fn character_data(raw: &str, offset: usize) -> PResult<Cow<'_, str>> {
    if !raw.contains('&') {
        return Ok(Cow::Borrowed(raw));
    }

    let mut text = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        text.push_str(&rest[..i]);
        let (c, len) = reference(&rest[i..])
            .map_err(|e| ParseError::new(e, offset + raw.len() - rest.len() + i))?;
        text.push(c);
        rest = &rest[i + len..];
    }
    text.push_str(rest);

    Ok(Cow::Owned(text))
}

/// The offset of what stands in `raw`, text at `offset`, past the whitespace that it starts with,
/// which references may stand for too.
fn past_whitespace(raw: &str, offset: usize) -> usize {
    let mut rest = raw;
    loop {
        rest = rest.trim_start_matches(is_whitespace);
        match rest.starts_with('&').then(|| reference(rest)) {
            Some(Ok((c, len))) if is_whitespace(c) => rest = &rest[len..],
            _ => return offset + raw.len() - rest.len(),
        }
    }
}

/// The character of the reference that `rest` starts with, and the length of the reference: one of
/// the five entities of XML, such as `&amp;`, or a character reference, such as `&#65;` or
/// `&#x41;`.
fn reference(rest: &str) -> Result<(char, usize), String> {
    let len = rest[1..]
        .find(|c| matches!(c, ';' | '&' | '<') || is_whitespace(c))
        .unwrap_or(rest.len() - 1);
    let name = &rest[1..1 + len];
    if !rest[1 + len..].starts_with(';') {
        return Err(format!("unterminated reference `&{name}`"));
    }
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let code = if let Some(hex) = name.strip_prefix("#x") {
                hex.bytes()
                    .all(|b| b.is_ascii_hexdigit())
                    .then(|| u32::from_str_radix(hex, 16).ok())
                    .flatten()
            } else if let Some(decimal) = name.strip_prefix('#') {
                decimal
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| decimal.parse().ok())
                    .flatten()
            } else {
                return Err(format!("unknown entity `&{name};`"));
            };
            let Some(c) = code.and_then(char::from_u32).filter(|c| is_char(*c)) else {
                return Err(format!("invalid character reference `&{name};`"));
            };
            c
        }
    };

    Ok((c, len + 2))
}

/// The part of the document that `parser` reads, as text.
///
/// Both of its ends must be character boundaries, as those next to ASCII characters are, or this
/// panics.
fn text_of<'i, O>(
    parser: impl Parser<Input<'i>, O, ParseError>,
) -> impl Parser<Input<'i>, &'i str, ParseError> {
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

/// The error of an end tag of `name`, at `offset`, where that of `open` is expected.
fn mismatched_end_tag(name: &str, open: &str, offset: usize) -> ParseError {
    ParseError::new(format!("expected `</{open}>`, found `</{name}>`"), offset)
}

/// The error of a document that ends at `offset`, within the element `name`.
fn unterminated_element(name: &str, offset: usize) -> ParseError {
    ParseError::new(format!("`<{name}>` has no end tag"), offset)
}

/// Adds `message`, about what stands at `offset` in the document, to the warnings of `input`.
fn warn(input: &mut Input<'_>, message: impl Into<Cow<'static, str>>, offset: usize) {
    input.state.warnings.push(ParseError::new(message, offset));
}

/// What a document has wrong, and where.
#[derive(Debug)]
struct ParseError {
    message: Cow<'static, str>,
    /// The offset in the document of what is wrong.
    offset: usize,
}

impl ParseError {
    fn new(message: impl Into<Cow<'static, str>>, offset: usize) -> Self {
        Self {
            message: message.into(),
            offset,
        }
    }

    /// The message, which says where in `text`, the document, it is about: on which line, and in
    /// which column.
    fn message_in(&self, text: &str) -> String {
        let before = text.get(..self.offset).unwrap_or(text);
        let line = before.matches('\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap_or(before).chars().count() + 1;

        format!("{} at line {line}, column {column}", self.message)
    }
}

impl<'i> ParserError<Input<'i>> for ParseError {
    type Inner = Self;

    fn from_input(input: &Input<'i>) -> Self {
        Self::new("malformed markup", input.current_token_start())
    }

    fn into_inner(self) -> Result<Self::Inner, Self> {
        Ok(self)
    }
}
