//! The XML syntax of the configuration files, as [`Config::parse`] reads it.
//!
//! Each test is a table of documents and what they parse into: the parts of the [`Config`] that
//! they set, with any warnings about what is ignored of them, or an error. dbus-daemon is stricter
//! in places, which the comments say where it matters.

use anyhow::Result;

use super::{parser, Element, IncludeElement};
use crate::config::{
    Access, BusType, Config, ConnectOperation, Limits, MessageMatch, Name, NameOwnership,
    Operation, Policy, ReceiveOperation, Rule, SendOperation,
};

/// What surrounds the root element is skipped, but for text before it other than whitespace, and
/// whatever follows it is left unchecked.
#[test]
fn the_root_element_is_read_whatever_surrounds_it() {
    let fork = Config {
        fork: true,
        ..Default::default()
    };
    for document in [
        r#"<?xml version="1.0" encoding="UTF-8"?><busconfig><fork/></busconfig>"#,
        "\u{feff}<busconfig><fork/></busconfig>",
        " \n<?xml version=\"1.0\"?>\n<busconfig><fork/></busconfig>\n",
        r#"<!-- c --><?xml version="1.0"?><busconfig><fork/></busconfig>"#,
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
         <busconfig><fork/></busconfig>"#,
        "<!DOCTYPE busconfig [ <!ELEMENT busconfig ANY> ]><busconfig><fork/></busconfig>",
        // A `]>` inside a quoted value, comment or processing instruction does not close the
        // DOCTYPE.
        r#"<!DOCTYPE busconfig [
             <!-- don't ]> --> <?pi ]>'?> <!ENTITY x "a]>b"> <!ATTLIST busconfig x CDATA '>'>
           ]><busconfig><fork/></busconfig>"#,
        "<!doctype busconfig><busconfig><fork/></busconfig>",
        // Before the root element, busd accepts whitespace written as character references or
        // CDATA sections. dbus-daemon rejects both.
        "&#32;<![CDATA[ ]]><busconfig><fork/></busconfig>",
        // The XML declaration is skipped unchecked, as any processing instruction is.
        r#"<?xml version="2.0"?><busconfig><fork/></busconfig>"#,
        "<busconfig><fork/></busconfig >",
        // Whatever follows the root element is ignored.
        "<busconfig><fork/></busconfig><busconfig><syslog/></busconfig>",
        "<busconfig><fork/></busconfig>junk",
        "<busconfig><fork/></busconfig><!DOCTYPE busconfig>",
    ] {
        assert_eq!(parse(document), fork, "{document:?}");
    }
    assert_eq!(parse("<busconfig/>"), Config::default());
}

/// A root element other than `<busconfig>` is ignored with all that it holds, as dbus-broker
/// ignores it, though its tags must still nest. dbus-daemon rejects it.
#[test]
fn a_root_element_of_another_name_is_ignored() {
    for (document, name) in [
        ("<foo><fork/></foo>", "foo"),
        ("<foo><busconfig><fork/></busconfig></foo>", "foo"),
        ("<BusConfig>a & b</BusConfig>", "BusConfig"),
        ("<x:busconfig/>", "x:busconfig"),
        ("<bus'config/>", "bus'config"),
    ] {
        assert_ignores(
            document,
            &format!("unexpected root element `<{name}>` ignored at line 1, column 1"),
            Config::default(),
        );
    }
    assert_fails("<foo><fork></foo>");
}

#[test]
fn a_document_without_a_well_formed_root_element_is_rejected() {
    for document in [
        "",
        " \n",
        r#"<!DOCTYPE busconfig PUBLIC "x" "y">"#,
        "junk<busconfig><fork/></busconfig>",
        "<busconfig><fork/>",
        "<busconfig><fork></syslog></busconfig>",
        "<busconfig><fork></Fork></busconfig>",
        "<busconfig><!-- c </busconfig>",
        "< busconfig/>",
        "<busconfig foo=bar/>",
    ] {
        assert_fails(document);
    }
}

/// Elements that take no content have what they hold ignored, whatever it is, with one warning, and
/// so does a rule. dbus-daemon rejects it.
#[test]
fn the_content_of_elements_that_take_none_is_ignored() {
    let fork = Config {
        fork: true,
        ..Default::default()
    };
    let syslog = Config {
        syslog: true,
        ..Default::default()
    };
    let deep = format!(
        "<syslog>{}{}</syslog>",
        "<a>".repeat(2000),
        "</a>".repeat(2000)
    );
    for (content, name, expected) in [
        ("<fork>yes</fork>", "fork", &fork),
        // Its text is left unchecked, references included.
        ("<fork>a & b<!-- c -->&foo;</fork>", "fork", &fork),
        ("<fork><![CDATA[yes]]></fork>", "fork", &fork),
        // A CDATA section holds no references.
        ("<fork><![CDATA[&#10;]]></fork>", "fork", &fork),
        // The `<keep_umask/>` inside `<syslog>` is no element of `<busconfig>`.
        ("<syslog>a<keep_umask/>b</syslog>", "syslog", &syslog),
        (&deep, "syslog", &syslog),
        (
            "<allow_anonymous>yes</allow_anonymous>",
            "allow_anonymous",
            &Config::default(),
        ),
        (
            r#"<policy context="default"><allow own="x">yes</allow></policy>"#,
            "allow",
            &Config {
                policies: vec![allow_own(Name::Exact("x".into()))],
                ..Default::default()
            },
        ),
    ] {
        let document = busconfig(content);
        let column = 1 + document.find(&format!("<{name}")).unwrap();
        assert_ignores(
            &document,
            &format!("unexpected content of `<{name}>` ignored at line 1, column {column}"),
            expected.clone(),
        );
    }
    for content in [
        "<fork/>",
        "<fork></fork>",
        "<fork> \n<!-- c --><![CDATA[ ]]><?pi?></fork>",
        "<fork>&#10;</fork>",
        "<fork>\t&#x20;&#13; </fork>",
    ] {
        assert_eq!(parse(&busconfig(content)), fork, "{content:?}");
    }

    for content in ["<fork><a></b></fork>", "<fork><a>", "<fork><!-- c </fork>"] {
        assert_fails(&busconfig(content));
    }
}

/// busd makes no use of the mechanism of `<auth>`, and leaves it unread. dbus-daemon checks it.
#[test]
fn auth_is_skipped() {
    for content in [
        "<auth>EXTERNAL</auth>",
        r#"<auth foo="bar"><x/>a & b</auth>"#,
    ] {
        assert_eq!(parse(&busconfig(content)), Config::default(), "{content:?}");
    }
}

/// Each limit is the number that its `<limit>` holds. If there are several `<limit>`s for it, the
/// last one counts. The same is so in dbus-broker. The others are as dbus-broker has them.
#[test]
fn limits_are_numbers() {
    let default = Limits::default();
    for (content, limits) in [
        (
            r#"<limit name="max_connections_per_user">1</limit>"#,
            Limits {
                max_connections_per_user: 1,
                ..default
            },
        ),
        (
            r#"<limit name="max_match_rules_per_connection">2</limit>"#,
            Limits {
                max_match_rules_per_connection: 2,
                ..default
            },
        ),
        (
            r#"<limit name="max_outgoing_bytes">3</limit><fork/>
               <limit name="max_outgoing_unix_fds">0</limit>"#,
            Limits {
                max_outgoing_bytes: 3,
                max_outgoing_unix_fds: 0,
                ..default
            },
        ),
        (
            r#"<limit name="max_outgoing_unix_fds">1</limit>
               <limit name="max_outgoing_unix_fds">18446744073709551615</limit>"#,
            Limits {
                max_outgoing_unix_fds: u64::MAX,
                ..default
            },
        ),
        // dbus-broker takes no whitespace after a number.
        (
            "<limit name='max_outgoing_bytes'>\n  1<!-- c -->&#48;\n</limit>",
            Limits {
                max_outgoing_bytes: 10,
                ..default
            },
        ),
    ] {
        assert_eq!(parse(&busconfig(content)).limits, limits, "{content:?}");
    }
}

/// The limits that the bus makes no use of are skipped, whatever they hold. dbus-broker makes no
/// use of them either.
#[test]
fn limits_without_use_are_skipped() {
    for content in [
        r#"<limit name="max_incoming_bytes">1000</limit>"#,
        r#"<limit name="auth_timeout"/><limit name="max_message_size">foo</limit>"#,
    ] {
        assert_eq!(parse(&busconfig(content)), Config::default(), "{content:?}");
    }
}

/// A `<limit>` whose name is missing or unknown, or that doesn't hold a number, is ignored. The
/// limit is then as if there were no such `<limit>`. dbus-broker takes a limit that isn't a number
/// for 0, and dbus-daemon rejects the configuration.
#[test]
fn malformed_limits_are_ignored() {
    let ten = r#"<limit name="max_outgoing_bytes">10</limit>"#;
    let expected = Config {
        limits: Limits {
            max_outgoing_bytes: 10,
            ..Default::default()
        },
        ..Default::default()
    };
    for (limit, warning) in [
        (
            "<limit>1</limit>",
            "malformed element `<limit>` ignored: missing attribute `name` at line 1, column 55",
        ),
        (
            r#"<limit name="max_fds">1</limit>"#,
            "invalid value `max_fds` of `name` on `<limit>` ignored: expected the name of a limit \
             at line 1, column 62",
        ),
        (
            r#"<limit name="max_outgoing_bytes">8MiB</limit>"#,
            "invalid value `8MiB` of the limit `max_outgoing_bytes` ignored: expected a number \
             from 0 to 18446744073709551615 at line 1, column 55",
        ),
        (
            r#"<limit name="max_outgoing_bytes">-1</limit>"#,
            "invalid value `-1` of the limit `max_outgoing_bytes` ignored: expected a number from \
             0 to 18446744073709551615 at line 1, column 55",
        ),
        (
            r#"<limit name="max_outgoing_bytes"/>"#,
            "invalid value `` of the limit `max_outgoing_bytes` ignored: expected a number from 0 \
             to 18446744073709551615 at line 1, column 55",
        ),
    ] {
        let document = busconfig(&format!("{ten}{limit}"));
        assert_ignores(&document, warning, expected.clone());
    }
}

/// What `<busconfig>` doesn't take is ignored, elements with all that they hold, as dbus-broker
/// ignores it. dbus-daemon rejects it.
#[test]
fn unknown_elements_and_text_in_busconfig_are_ignored() {
    for (content, warning) in [
        ("<foo/>", "element `<foo>`"),
        ("<foo><syslog/>a & b</foo>", "element `<foo>`"),
        ("<Syslog/>", "element `<Syslog>`"),
        ("<keep-umask/>", "element `<keep-umask>`"),
        ("<x:syslog/>", "element `<x:syslog>`"),
        // Known ones, where they don't belong.
        ("<busconfig><syslog/></busconfig>", "element `<busconfig>`"),
        (r#"<allow own="x"/>"#, "element `<allow>`"),
        ("hello", "text"),
        ("<![CDATA[hello]]>", "text"),
        ("&#65;", "text"),
    ] {
        assert_ignores(
            &busconfig(&format!("{content}<fork/>")),
            &format!("unexpected {warning} in `<busconfig>` ignored at line 1, column 12"),
            Config {
                fork: true,
                ..Default::default()
            },
        );
    }
    for content in [
        " \n\t",
        "&#32;&#10;&#x9;",
        "<![CDATA[ ]]>",
        "<!-- c -->",
        "<?pi x?>",
    ] {
        assert_eq!(parse(&busconfig(content)), Config::default(), "{content:?}");
    }

    for content in [
        "a & b",
        "&foo;",
        // Malformed markup, rather than a comment, a CDATA section or a declaration.
        "<!- c -->",
        "<![CDATA [x]]>",
        "<!ELEMENT fork ANY>",
        "<foo><a></foo>",
    ] {
        assert_fails(&busconfig(content));
    }
}

/// The security modules of the kernel that dbus-daemon and dbus-broker let the configuration set
/// up, which busd doesn't support: rather than ignore that, it fails.
#[test]
fn apparmor_and_selinux_are_rejected() {
    for (content, name) in [
        (r#"<apparmor mode="enabled"/>"#, "apparmor"),
        (
            r#"<selinux><associate own="org.example" context="c"/></selinux>"#,
            "selinux",
        ),
    ] {
        let error = Config::parse(&busconfig(content)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("`<{name}>` is not supported at line 1, column 12"),
        );
    }
}

/// The text of an element is its value as it stands, untrimmed, but for references, CDATA
/// sections, comments and processing instructions, and line ends, which XML folds to `\n`.
#[test]
fn element_text_is_taken_as_it_stands() {
    for (text, expected) in [
        ("alice", "alice"),
        (" alice ", " alice "),
        ("   ", "   "),
        ("\n", "\n"),
        ("a\tb", "a\tb"),
        ("a\r\nb", "a\nb"),
        ("a\rb", "a\nb"),
        ("ünïcödé", "ünïcödé"),
        // A character that XML leaves out is taken as it stands, unless a reference stands for it.
        // dbus-daemon rejects it either way.
        ("a\u{1}b", "a\u{1}b"),
        ("a>b", "a>b"),
        ("a&amp;b", "a&b"),
        ("&lt;&gt;&quot;&apos;", "<>\"'"),
        ("&#65;", "A"),
        ("&#x41;", "A"),
        ("a<!-- c -->b", "ab"),
        ("a<?pi x?>b", "ab"),
        ("a<![CDATA[<b>&amp;]]>c", "a<b>&amp;c"),
        ("<![CDATA[a\r\nb\rc]]>", "a\nb\nc"),
        ("a&#13;&#10;b", "a\r\nb"),
        ("", ""),
    ] {
        let document = busconfig(&format!("<user>{text}</user>"));
        assert_eq!(parse(&document).user.as_deref(), Some(expected), "{text:?}");
    }
    assert_eq!(parse(&busconfig("<user/>")).user.as_deref(), Some(""));
}

#[test]
fn malformed_element_text_is_rejected() {
    for text in [
        "a & b",
        "a&amp b",
        "&foo;",
        "&#0;",
        "&#1;",
        "&#xD800;",
        "&#x110000;",
        "&#+65;",
        "&#X41;",
    ] {
        assert_fails(&busconfig(&format!("<user>{text}</user>")));
    }
}

/// An element in the text of another one is ignored, with all that it holds, and leaves the text
/// around it as it is.
#[test]
fn elements_in_text_are_ignored() {
    for (text, expected) in [
        ("a<b/>c", "ac"),
        ("a<b>x</b>c", "ac"),
        ("a<b><user>x</user></b>", "a"),
    ] {
        assert_ignores(
            &busconfig(&format!("<user>{text}</user>")),
            "unexpected element `<b>` in `<user>` ignored at line 1, column 19",
            Config {
                user: Some(expected.into()),
                ..Default::default()
            },
        );
    }
}

/// A document is read as XML 1.0, whatever version its declaration names, as dbus-daemon reads it:
/// NEL and U+2028, which XML 1.1 takes for line ends, are characters like any other, and the
/// control characters that XML 1.1 lets references stand for, such as `&#1;`, are errors.
#[test]
fn documents_are_read_as_xml_1_0_whatever_version_they_name() {
    let xml_1_1 =
        |content: &str| format!(r#"<?xml version="1.1"?><busconfig>{content}</busconfig>"#);
    assert_eq!(
        parse(&xml_1_1("<user>a\u{85}b\u{2028}c\r\u{85}d</user>"))
            .user
            .as_deref(),
        Some("a\u{85}b\u{2028}c\n\u{85}d"),
    );
    assert_eq!(
        parse(&xml_1_1(
            "<policy context=\"default\"><allow own=\"a\u{2028}b\"/></policy>"
        ))
        .policies,
        [allow_own(Name::Exact("a\u{2028}b".into()))],
    );
    for content in ["\u{2028}<fork/>", "\u{85}<fork/>"] {
        assert_ignores(
            &xml_1_1(content),
            "unexpected text in `<busconfig>` ignored at line 1, column 33",
            Config {
                fork: true,
                ..Default::default()
            },
        );
    }
    assert_fails(&xml_1_1("<user>&#1;</user>"));
}

/// Each element of text gives its value as it stands, empty if it has none, but for `<type>`,
/// whose value is one of two names, and `<include>`, whose value is the path of a file, never
/// blank.
#[test]
fn elements_of_text_take_their_text() {
    for (content, expected) in [
        (
            "<listen>unix:path=/tmp/a&amp;b</listen>",
            Config {
                listen: Some("unix:path=/tmp/a&b".parse().unwrap()),
                ..Default::default()
            },
        ),
        (
            "<listen>unix:<![CDATA[path=/tmp/x]]></listen>",
            Config {
                listen: Some("unix:path=/tmp/x".parse().unwrap()),
                ..Default::default()
            },
        ),
        (
            "<pidfile> /run/busd.pid </pidfile>",
            Config {
                pidfile: Some(" /run/busd.pid ".into()),
                ..Default::default()
            },
        ),
        (
            "<pidfile/>",
            Config {
                pidfile: Some("".into()),
                ..Default::default()
            },
        ),
        (
            "<servicedir></servicedir>",
            Config {
                servicedirs: vec!["".into()],
                ..Default::default()
            },
        ),
        (
            "<servicehelper/>",
            Config {
                servicehelper: Some("".into()),
                ..Default::default()
            },
        ),
        (
            "<type>sys&#116;em</type>",
            Config {
                r#type: Some(BusType::System),
                ..Default::default()
            },
        ),
        (
            "<type>sys<!-- c -->tem</type>",
            Config {
                r#type: Some(BusType::System),
                ..Default::default()
            },
        ),
        (
            "<type><![CDATA[session]]></type>",
            Config {
                r#type: Some(BusType::Session),
                ..Default::default()
            },
        ),
        // `Config::parse` follows no includes.
        ("<includedir/>", Config::default()),
        ("<includedir> /nonexistent </includedir>", Config::default()),
        (
            r#"<include ignore_missing="yes"> /nonexistent/x.conf </include>"#,
            Config::default(),
        ),
    ] {
        assert_eq!(parse(&busconfig(content)), expected, "{content:?}");
    }
    for content in [
        // An address is never empty, and has no spaces. dbus-daemon doesn't trim either.
        "<listen/>",
        "<listen>  unix:path=/tmp/x  </listen>",
        "<type/>",
        "<type> system </type>",
        "<type>System</type>",
        r#"<include ignore_missing="yes"/>"#,
        r#"<include ignore_missing="yes"></include>"#,
        r#"<include ignore_missing="yes"> </include>"#,
        r#"<include ignore_missing="yes">&#32;</include>"#,
        r#"<include ignore_missing="yes"><![CDATA[ ]]></include>"#,
    ] {
        assert_fails(&busconfig(content));
    }
}

/// Attribute values may be quoted either way, take references, and have their whitespace
/// characters turned into spaces, as XML requires: only a reference keeps one as it is.
#[test]
fn attribute_values_are_unescaped_and_normalized() {
    for (attribute, expected) in [
        ("own='x'", "x"),
        ("own = \"x\"", "x"),
        (r#"own='a"b'"#, "a\"b"),
        ("own=\"a'b\"", "a'b"),
        (r#"own="a>b""#, "a>b"),
        (r#"own="a<b""#, "a<b"),
        (r#"own="a&amp;b&#65;&lt;&#x42;""#, "a&bA<B"),
        ("own=\"a\nb\tc\"", "a b c"),
        ("own=\"a\r\nb\"", "a b"),
        ("own=\"a\rb\"", "a b"),
        ("own=\"a&#10;b\"", "a\nb"),
        (r#"own="""#, ""),
    ] {
        let document = policy(&format!("<allow {attribute}/>"));
        assert_eq!(
            parse(&document).policies,
            [allow_own(Name::Exact(expected.into()))],
            "{attribute:?}"
        );
    }
}

/// The attributes that an element doesn't take are ignored, as dbus-broker ignores them. Names are
/// taken whole, so `x:own` isn't `own`. dbus-daemon rejects them.
#[test]
fn unknown_attributes_are_ignored() {
    let fork = Config {
        fork: true,
        ..Default::default()
    };
    let own_x = Config {
        policies: vec![allow_own(Name::Exact("x".into()))],
        ..Default::default()
    };
    for (document, element, attribute, expected) in [
        (
            r#"<busconfig foo="bar"><fork/></busconfig>"#.into(),
            "busconfig",
            "foo",
            &fork,
        ),
        (busconfig(r#"<fork foo="bar"/>"#), "fork", "foo", &fork),
        (
            busconfig(r#"<fork xmlns:x="urn:x"/>"#),
            "fork",
            "xmlns:x",
            &fork,
        ),
        (
            busconfig(r#"<user foo="bar">alice</user>"#),
            "user",
            "foo",
            &Config {
                user: Some("alice".into()),
                ..Default::default()
            },
        ),
        (
            busconfig(r#"<type foo="bar">system</type>"#),
            "type",
            "foo",
            &Config {
                r#type: Some(BusType::System),
                ..Default::default()
            },
        ),
        (
            busconfig(r#"<include foo="bar">/nonexistent</include>"#),
            "include",
            "foo",
            &Config::default(),
        ),
        (
            busconfig(r#"<policy context="default" foo="bar"><allow own="x"/></policy>"#),
            "policy",
            "foo",
            &own_x,
        ),
        (
            policy(r#"<allow own="x" foo="bar"/>"#),
            "allow",
            "foo",
            &own_x,
        ),
        (
            policy(r#"<allow OWN="y" own="x"/>"#),
            "allow",
            "OWN",
            &own_x,
        ),
        (
            policy(r#"<allow own="x" x:own="y"/>"#),
            "allow",
            "x:own",
            &own_x,
        ),
    ] {
        let column = 2 + document.find(&format!(" {attribute}=")).unwrap();
        assert_ignores(
            &document,
            &format!(
                "unexpected attribute `{attribute}` on `<{element}>` ignored at line 1, column \
                 {column}"
            ),
            expected.clone(),
        );
    }
    // Of the attributes of a rule, `log` is one that dbus-daemon and dbus-broker know, and that the
    // bus makes no use of.
    assert_eq!(parse(&policy(r#"<allow own="x" log="true"/>"#)), own_x);
}

/// Each attribute must stand after whitespace, have a name and a quoted value, whose references are
/// valid, and be given once, whether busd takes it or not. busd knows no entity that a doctype
/// declares, so a reference to one is an error too, though dbus-daemon takes it.
#[test]
fn malformed_attributes_are_rejected() {
    for attributes in [
        r#"own="x" own="y""#,
        r#"own="a&foo;b""#,
        r#"own="a & b""#,
        r#"own="&#0;""#,
        r#"own="x" foo="a&foo;b""#,
        r#"own="x"log="true""#,
        "own=x",
        "own",
        r#"own "x""#,
        r#"="x" own="y""#,
    ] {
        assert_fails(&policy(&format!("<allow {attributes}/>")));
    }
    assert_fails(&format!(
        r#"<!DOCTYPE busconfig [<!ENTITY flag "true">]>{}"#,
        policy(r#"<allow own="x" log="&flag;"/>"#),
    ));
}

/// Whitespace may precede a number, as it may for dbus-broker. Other values are taken exactly.
#[test]
fn typed_attribute_values() {
    for (attributes, max_fds) in [
        (r#"max_fds="12""#, 12),
        (r#"max_fds=" 12""#, 12),
        (r#"max_fds="+12""#, 12),
        (r#"max_fds="18446744073709551615""#, u64::MAX),
    ] {
        let document = policy(&format!(r#"<allow receive_type="signal" {attributes}/>"#));
        let [Policy::DefaultContext(rules)] = &parse(&document).policies[..] else {
            panic!("{attributes:?} should make one policy");
        };
        let [Rule {
            operation: Operation::Receive(ReceiveOperation { message, .. }),
            ..
        }] = &rules[..]
        else {
            panic!("{attributes:?} should make one receive rule");
        };
        assert_eq!(message.max_fds, Some(max_fds), "{attributes:?}");
    }
    for (attribute, broadcast) in [
        (r#"send_broadcast="true""#, true),
        (r#"send_broadcast="false""#, false),
    ] {
        let document = policy(&format!("<allow {attribute}/>"));
        let [Policy::DefaultContext(rules)] = &parse(&document).policies[..] else {
            panic!("{attribute:?} should make one policy");
        };
        let [Rule {
            operation: Operation::Send(send),
            ..
        }] = &rules[..]
        else {
            panic!("{attribute:?} should make one send rule");
        };
        assert_eq!(send.broadcast, Some(broadcast), "{attribute:?}");
    }
}

/// An attribute whose value isn't one that it takes is ignored, as dbus-broker ignores it, so it
/// doesn't narrow its rule. dbus-daemon rejects it.
#[test]
fn attributes_with_invalid_values_are_ignored() {
    let number = "a number from 0 to 18446744073709551615";
    let boolean = "`true` or `false`";
    let message_type = "`method_call`, `method_return`, `signal`, `error` or `*`";
    for (attribute, value, expected) in [
        ("max_fds", "x", number),
        // dbus-daemon takes this one, as it ignores whatever follows a number.
        ("max_fds", "12 ", number),
        // dbus-broker wraps negative numbers around, so this one is the largest number to it.
        ("max_fds", "-1", number),
        ("max_fds", "18446744073709551616", number),
        ("min_fds", "", number),
        ("send_broadcast", "yes", boolean),
        ("send_broadcast", "TRUE", boolean),
        ("send_broadcast", "1", boolean),
        ("send_broadcast", "0", boolean),
        ("send_broadcast", " true ", boolean),
        ("send_requested_reply", "False", boolean),
        ("eavesdrop", "", boolean),
        ("send_type", " signal ", message_type),
        ("send_type", "Signal", message_type),
    ] {
        assert_ignores(
            &policy(&format!(
                r#"<allow send_interface="a.B" {attribute}="{value}"/>"#
            )),
            &format!(
                "invalid value `{value}` of `{attribute}` on `<allow>` ignored: expected \
                 {expected} at line 1, column 66"
            ),
            Config {
                policies: vec![Policy::DefaultContext(vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: None,
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some("a.B".into()),
                            ..Default::default()
                        },
                    }),
                }])],
                ..Default::default()
            },
        );
    }

    for (attribute, value) in [
        ("ignore_missing", " yes "),
        ("if_selinux_enabled", "true"),
        ("selinux_root_relative", ""),
    ] {
        let document = busconfig(&format!(
            r#"<include {attribute}="{value}">/nonexistent</include>"#
        ));
        let (document, warnings) = parser::parse(&document).unwrap();
        assert_eq!(
            document.busconfig,
            [Element::Include(IncludeElement {
                file_path: "/nonexistent".into(),
                ..Default::default()
            })],
        );
        assert_eq!(
            warnings,
            [format!(
                "invalid value `{value}` of `{attribute}` on `<include>` ignored: expected `yes` \
                 or `no` at line 1, column 21"
            )],
        );
    }
}

/// A policy holds `<allow>` and `<deny>` rules alone. Anything else in it is ignored, as
/// dbus-broker ignores it. dbus-daemon rejects it.
#[test]
fn policies_hold_rules_alone() {
    for (rules, expected) in [
        ("", vec![]),
        (" \n<!-- c --><![CDATA[ ]]><?pi?>&#32;", vec![]),
        (
            r#"<!-- c --><allow own="x"/><!-- c -->"#,
            vec![own(Access::Allow, "x")],
        ),
        (
            r#"<allow own="x"   /><deny own="y"></deny>"#,
            vec![own(Access::Allow, "x"), own(Access::Deny, "y")],
        ),
    ] {
        assert_eq!(
            parse(&policy(rules)).policies,
            [Policy::DefaultContext(expected)],
            "{rules:?}"
        );
    }
    assert_eq!(
        parse(&busconfig(r#"<policy context="default"/>"#)).policies,
        [Policy::DefaultContext(vec![])]
    );

    for (content, warning) in [
        ("hello", "text"),
        ("&#65;", "text"),
        ("<![CDATA[x]]>", "text"),
        ("<foo/>", "element `<foo>`"),
        (
            r#"<policy user="x"><allow own="y"/></policy>"#,
            "element `<policy>`",
        ),
        (r#"<Allow own="x"/>"#, "element `<Allow>`"),
        // Only an error as an element of `<busconfig>`, where it means something.
        ("<selinux/>", "element `<selinux>`"),
    ] {
        assert_ignores(
            &policy(&format!(r#"{content}<allow own="x"/>"#)),
            &format!("unexpected {warning} in `<policy>` ignored at line 1, column 38"),
            Config {
                policies: vec![allow_own(Name::Exact("x".into()))],
                ..Default::default()
            },
        );
    }
}

/// The bus doesn't support `at_console` policies: it skips their content, whatever that is, with a
/// warning, but keeps the policies, without rules.
#[test]
fn the_content_of_at_console_policies_is_skipped() {
    for (at_console, content) in [
        ("true", ""),
        ("false", r#"<allow own="x"/>"#),
        ("true", r#"<allow own="x" own_prefix="y"/>"#),
        ("true", "a & b<foo><allow/></foo>"),
    ] {
        assert_ignores(
            &busconfig(&format!(
                r#"<policy at_console="{at_console}">{content}</policy>"#
            )),
            "unsupported rules of an `at_console` policy ignored at line 1, column 12",
            Config {
                policies: vec![Policy::Unsupported],
                ..Default::default()
            },
        );
    }
}

/// The last attribute of a policy that says whom it applies to counts, as it does for dbus-broker,
/// and a policy that has none is ignored with all that it holds. dbus-daemon rejects both.
#[test]
fn policies_with_conflicting_or_missing_attributes() {
    let own_x = vec![own(Access::Allow, "x")];
    for (attributes, ignored, by, expected) in [
        (
            r#"user="a" group="b""#,
            "user",
            "group",
            Policy::Group(own_x.clone(), "b".into()),
        ),
        (
            r#"at_console="true" context="mandatory""#,
            "at_console",
            "context",
            Policy::MandatoryContext(own_x.clone()),
        ),
        (
            r#"context="default" user="a""#,
            "context",
            "user",
            Policy::User(own_x.clone(), "a".into()),
        ),
    ] {
        assert_ignores(
            &busconfig(&format!(
                r#"<policy {attributes}><allow own="x"/></policy>"#
            )),
            &format!(
                "attribute `{ignored}` on `<policy>` ignored: `{by}` replaces it at line 1, \
                 column 20"
            ),
            Config {
                policies: vec![expected],
                ..Default::default()
            },
        );
    }

    for policy in [
        "<policy/>",
        r#"<policy><allow own="x"/><allow/>&foo;</policy>"#,
    ] {
        assert_ignores(
            &busconfig(policy),
            "malformed element `<policy>` ignored: missing attribute `context`, `user`, `group` \
             or `at_console` at line 1, column 12",
            Config::default(),
        );
    }

    // An attribute that is ignored counts for nothing.
    for (attributes, expected, ignored) in [
        (
            r#"user="a" context="x&#10;""#,
            vec![Policy::User(own_x.clone(), "a".into())],
            &[
                "invalid value `x\\n` of `context` on `<policy>` ignored: expected `default` or \
                 `mandatory` at line 1, column 29",
            ][..],
        ),
        (
            r#"context="Default" at_console="x" User="a""#,
            vec![],
            &[
                "invalid value `Default` of `context` on `<policy>` ignored: expected `default` \
                 or `mandatory` at line 1, column 20",
                "invalid value `x` of `at_console` on `<policy>` ignored: expected `true` or \
                 `false` at line 1, column 38",
                "unexpected attribute `User` on `<policy>` ignored at line 1, column 53",
                "malformed element `<policy>` ignored: missing attribute `context`, `user`, \
                 `group` or `at_console` at line 1, column 12",
            ],
        ),
    ] {
        let document = busconfig(&format!(
            r#"<policy {attributes}><allow own="x"/></policy>"#
        ));
        let (config, warnings) = parse_with_warnings(&document);
        assert_eq!(config.policies, expected, "{attributes:?}");
        assert_eq!(warnings, ignored, "{attributes:?}");
    }
}

/// A rule is about connecting, owning names, sending or receiving, by its attributes. One that is
/// about none of these, or about more than one, is ignored, as dbus-broker ignores it. dbus-daemon
/// rejects it.
#[test]
fn rules_with_conflicting_or_missing_attributes_are_ignored() {
    let conflicting = "conflicting attributes, of more than one of `user`, `group`, `own`, \
                       `own_prefix`, `send_*` and `receive_*`";
    let missing = "missing attribute `user`, `group`, `own`, `own_prefix`, `send_*`, `receive_*` \
                   or `eavesdrop`";
    for (attributes, reason) in [
        (r#"group="wheel" user="root""#, conflicting),
        (r#"own="x" own_prefix="y""#, conflicting),
        (r#"own="x" user="root""#, conflicting),
        (r#"send_destination="x" receive_sender="y""#, conflicting),
        // Attributes that the bus ignores otherwise.
        (
            r#"send_requested_reply="true" receive_requested_reply="true""#,
            conflicting,
        ),
        (
            r#"eavesdrop="true" own="x" send_type="signal""#,
            conflicting,
        ),
        ("", missing),
        // Attributes that aren't enough to make a rule.
        (r#"min_fds="1" max_fds="2""#, missing),
        (r#"log="true""#, missing),
    ] {
        for rule in ["allow", "deny"] {
            assert_ignores(
                &policy(&format!(
                    r#"<{rule} {attributes}>&foo;</{rule}><allow own="x"/>"#
                )),
                &format!("malformed element `<{rule}>` ignored: {reason} at line 1, column 38"),
                Config {
                    policies: vec![allow_own(Name::Exact("x".into()))],
                    ..Default::default()
                },
            );
        }
    }

    // An attribute that is ignored counts for nothing.
    for (attribute, ignored) in [
        (
            r#"OWN="x""#,
            "unexpected attribute `OWN` on `<allow>` ignored",
        ),
        (
            r#"send_broadcast="x""#,
            "invalid value `x` of `send_broadcast` on `<allow>` ignored: expected `true` or \
             `false`",
        ),
    ] {
        let (config, warnings) = parse_with_warnings(&policy(&format!("<allow {attribute}/>")));
        assert_eq!(config.policies, [Policy::DefaultContext(vec![])]);
        assert_eq!(
            warnings,
            [
                format!("{ignored} at line 1, column 45"),
                format!("malformed element `<allow>` ignored: {missing} at line 1, column 38"),
            ],
        );
    }
}

/// A rule that denies messages to those who eavesdrop is left out, as the bus lets no one
/// eavesdrop. One of owning a name or connecting counts, as `eavesdrop` says nothing about it,
/// which it does for dbus-broker too. dbus-daemon rejects it.
#[test]
fn rules_that_deny_eavesdropping_are_left_out() {
    let connect = Rule {
        access: Access::Deny,
        operation: Operation::Connect(ConnectOperation {
            group: None,
            user: Some("x".into()),
        }),
    };
    for (attributes, expected) in [
        (r#"eavesdrop="true""#, vec![]),
        (r#"eavesdrop="true" send_type="signal""#, vec![]),
        (r#"eavesdrop="true" receive_sender="x""#, vec![]),
        (r#"eavesdrop="true" own="x""#, vec![own(Access::Deny, "x")]),
        (r#"eavesdrop="true" user="x""#, vec![connect]),
    ] {
        let document = policy(&format!("<deny {attributes}/>"));
        assert_eq!(
            parse(&document).policies,
            [Policy::DefaultContext(expected)],
            "{attributes:?}"
        );
    }
}

/// A rule that has both `send_destination` and `send_destination_prefix` goes by the former, as it
/// does for dbus-broker, which doesn't know the latter. dbus-daemon rejects it.
#[test]
fn send_destination_replaces_its_prefix() {
    for (attributes, column, destination) in [
        (
            r#"send_destination="a.B" send_destination_prefix="a""#,
            68,
            Name::Exact("a.B".into()),
        ),
        (
            r#"send_destination_prefix="a" send_destination="*""#,
            45,
            Name::Any,
        ),
    ] {
        assert_ignores(
            &policy(&format!("<allow {attributes}/>")),
            &format!(
                "attribute `send_destination_prefix` on `<allow>` ignored: `send_destination` \
                 replaces it at line 1, column {column}"
            ),
            Config {
                policies: vec![Policy::DefaultContext(vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(destination),
                        broadcast: None,
                        message: MessageMatch::default(),
                    }),
                }])],
                ..Default::default()
            },
        );
    }
}

/// The start tags of the elements that busd ignores, or takes nothing from, are checked all the
/// same: their attributes must be separated by whitespace, given once, and have quoted values
/// with valid references. dbus-daemon checks them too.
#[test]
fn the_start_tags_of_ignored_elements_are_checked() {
    for document in [
        r#"<busconfig foo="a" foo="b"/>"#,
        r#"<busconfig foo="&#0;"/>"#,
        r#"<busconfig foo="a"bar="b"/>"#,
    ] {
        assert_fails(document);
    }
    for content in [
        r#"<fork foo="a" foo="b"/>"#,
        r#"<limit name="max_fds" name="1">1</limit>"#,
        r#"<syslog foo="&bar;"/>"#,
        r#"<auth foo="a & b"/>"#,
        r#"<keep_umask foo"bar"/>"#,
        r#"<user foo="&#0;">alice</user>"#,
        r#"<policy context="default"><allow own="x"><foo a="&b;"/></allow></policy>"#,
        r#"<foo a="b" a="c"/>"#,
    ] {
        assert_fails(&busconfig(content));
    }
}

/// Errors say what is wrong and where, by a line and a column, counted once line ends are folded.
#[test]
fn errors_say_what_is_wrong_and_where() {
    for (document, expected) in [
        ("", "no root element at line 1, column 1"),
        (
            "<!DOCTYPE busconfig",
            "malformed doctype at line 1, column 1",
        ),
        (
            "<!foo><busconfig/>",
            "content before the root element at line 1, column 1",
        ),
        (
            "</busconfig>",
            "content before the root element at line 1, column 1",
        ),
        ("< busconfig/>", "malformed start tag at line 1, column 2"),
        (
            "<busconfig foo></busconfig>",
            "malformed attribute at line 1, column 12",
        ),
        (
            r#"<busconfig foo="a"x></busconfig>"#,
            "malformed start tag at line 1, column 19",
        ),
        (
            r#"<busconfig foo="a" foo="b"></busconfig>"#,
            "attribute `foo` given twice at line 1, column 20",
        ),
        (
            "<busconfig><user>&#0;</user></busconfig>",
            "invalid character reference at line 1, column 18",
        ),
        (
            "<busconfig><user>&amp</user></busconfig>",
            "invalid entity reference at line 1, column 18",
        ),
        (
            "<busconfig><!-- x</busconfig>",
            "unterminated comment at line 1, column 12",
        ),
        (
            "<busconfig><![CDATA[x</busconfig>",
            "unterminated CDATA section at line 1, column 12",
        ),
        (
            "<busconfig><?x</busconfig>",
            "unterminated processing instruction at line 1, column 12",
        ),
        (
            "<busconfig><!foo></busconfig>",
            "expected `</busconfig>` at line 1, column 12",
        ),
        (
            "<busconfig>",
            "expected `</busconfig>` at line 1, column 12",
        ),
        (
            "<busconfig></busconfig",
            "expected `</busconfig>` at line 1, column 12",
        ),
        (
            "<?xml version=\"1.0\"?>\n\t stray<busconfig/>",
            "content before the root element at line 2, column 3",
        ),
        (
            "&#32;\n &#x9;stray<busconfig/>",
            "content before the root element at line 2, column 7",
        ),
        (
            "<busconfig>\r\n<policy context=\"default\">\r\n  &foo;</policy>\r\n</busconfig>",
            "invalid entity reference at line 3, column 3",
        ),
        (
            "<busconfig>\n  <fork>\n</busconfig>",
            "expected `</fork>` at line 3, column 1",
        ),
        (
            "<busconfig>\n<user>ünï &foo;</user></busconfig>",
            "invalid entity reference at line 2, column 11",
        ),
    ] {
        let Err(error) = Config::parse(document) else {
            panic!("{document:?} should fail to parse");
        };
        assert_eq!(error.to_string(), expected, "{document:?}");
    }
}

/// Warnings give a line and a column, as errors do. For text where only whitespace may stand, they
/// point past the whitespace that it starts with, and for an attribute, they point at it, which may
/// be on another line than its tag.
#[test]
fn warnings_say_where_they_are() {
    for (document, expected) in [
        (
            "<busconfig>\n  stray</busconfig>",
            &["unexpected text in `<busconfig>` ignored at line 2, column 3"][..],
        ),
        (
            "<busconfig>\r\n<policy context=\"default\">\r\n  stray</policy>\r\n</busconfig>",
            &["unexpected text in `<policy>` ignored at line 3, column 3"],
        ),
        (
            "<busconfig>&#32;stray&#32;</busconfig>",
            &["unexpected text in `<busconfig>` ignored at line 1, column 17"],
        ),
        (
            "<busconfig>\n  <![CDATA[stray]]></busconfig>",
            &["unexpected text in `<busconfig>` ignored at line 2, column 3"],
        ),
        (
            "<busconfig>\n<user>ünï <foo/></user></busconfig>",
            &["unexpected element `<foo>` in `<user>` ignored at line 2, column 11"],
        ),
        (
            "<busconfig>\n\t<fork>\nyes</fork></busconfig>",
            &["unexpected content of `<fork>` ignored at line 2, column 2"],
        ),
        (
            r#"<busconfig>
  <policy context="default"
          user="a">
    <allow send_destination="a.B"
           send_destination_prefix="a"/>
  </policy>
</busconfig>"#,
            &[
                "attribute `context` on `<policy>` ignored: `user` replaces it at line 2, \
                 column 11",
                "attribute `send_destination_prefix` on `<allow>` ignored: `send_destination` \
                 replaces it at line 5, column 12",
            ],
        ),
        (
            r#"<busconfig>
  <policy context="default">
    <allow send_destination="a.B"
           send_type="x"
           foo="y"/>
  </policy>
</busconfig>"#,
            &[
                "invalid value `x` of `send_type` on `<allow>` ignored: expected `method_call`, \
                 `method_return`, `signal`, `error` or `*` at line 4, column 12",
                "unexpected attribute `foo` on `<allow>` ignored at line 5, column 12",
            ],
        ),
        // Each part that is ignored has a warning of its own.
        (
            "<busconfig>a<foo/>\n<fork>b</fork>c</busconfig>",
            &[
                "unexpected text in `<busconfig>` ignored at line 1, column 12",
                "unexpected element `<foo>` in `<busconfig>` ignored at line 1, column 13",
                "unexpected content of `<fork>` ignored at line 2, column 1",
                "unexpected text in `<busconfig>` ignored at line 2, column 15",
            ],
        ),
    ] {
        let (_, warnings) = parse_with_warnings(document);
        assert_eq!(warnings, expected, "{document:?}");
    }
}

/// The configuration that `document` parses into, with no warning about it.
fn parse(document: &str) -> Config {
    let (config, warnings) = parse_with_warnings(document);
    assert!(warnings.is_empty(), "{document:?}: {warnings:?}");

    config
}

/// Checks that `document` parses into `expected`, with a `warning` about what is ignored of it.
fn assert_ignores(document: &str, warning: &str, expected: Config) {
    let (config, warnings) = parse_with_warnings(document);
    assert_eq!(config, expected, "{document:?}");
    assert_eq!(warnings, [warning], "{document:?}");
}

/// The configuration that `document` parses into, and the warnings about what is ignored of it.
fn parse_with_warnings(document: &str) -> (Config, Vec<String>) {
    let parse = || -> Result<_> {
        let (document, warnings) = parser::parse(document)?;

        Ok((document.try_into()?, warnings))
    };

    parse().unwrap_or_else(|e| panic!("{document:?} should parse: {e:#}"))
}

fn assert_fails(document: &str) {
    if let Ok(config) = Config::parse(document) {
        panic!("{document:?} should fail to parse, not give {config:?}");
    }
}

/// A document of `rules` in a default-context policy, in a `<busconfig>` root element.
fn policy(rules: &str) -> String {
    busconfig(&format!(r#"<policy context="default">{rules}</policy>"#))
}

/// A document of `content` in a `<busconfig>` root element.
fn busconfig(content: &str) -> String {
    format!("<busconfig>{content}</busconfig>")
}

/// A policy for every peer that allows owning `name`.
fn allow_own(name: Name) -> Policy {
    Policy::DefaultContext(vec![Rule {
        access: Access::Allow,
        operation: Operation::Own(NameOwnership { own: Some(name) }),
    }])
}

/// A rule of `access` to owning `name`.
fn own(access: Access, name: &str) -> Rule {
    Rule {
        access,
        operation: Operation::Own(NameOwnership {
            own: Some(Name::Exact(name.into())),
        }),
    }
}
