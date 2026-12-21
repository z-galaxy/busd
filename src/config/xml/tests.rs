//! The XML syntax of the configuration files, as [`Config::parse`] reads it.
//!
//! Each test is a table of documents and what they parse into: the parts of the [`Config`] that
//! they set, or an error. dbus-daemon is stricter in places, which the comments say where it
//! matters.

use crate::config::{
    Access, BusType, Config, MessageMatch, MessageType, Name, NameOwnership, Operation, Policy,
    ReceiveOperation, Rule, SendOperation,
};

/// What surrounds the root element is skipped, but for text before it other than whitespace. The
/// root's attributes are parsed, and then ignored, and its name and whatever follows it are left
/// unchecked.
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
        "<busconfig><fork/></busconfig >",
        // The name of the root element is not checked, and its attributes are ignored once
        // parsed. dbus-daemon requires `<busconfig>`.
        "<foo><fork/></foo>",
        r#"<busconfig foo="bar"><fork/></busconfig>"#,
        // Whatever follows the root element is ignored.
        "<busconfig><fork/></busconfig><busconfig><syslog/></busconfig>",
        "<busconfig><fork/></busconfig>junk",
        "<busconfig><fork/></busconfig><!DOCTYPE busconfig>",
    ] {
        assert_eq!(parse(document), fork, "{document:?}");
    }
    assert_eq!(parse("<busconfig/>"), Config::default());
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

/// Elements that busd takes no value from have their content ignored, whatever it is. dbus-daemon
/// reads the mechanism of `<auth>` and the number of `<limit>`, which must have a name, rejects
/// text in the elements that hold nothing, such as `<fork/>` and `<allow_anonymous/>`, and rejects
/// child elements in any of them.
#[test]
fn the_content_of_elements_without_values_is_ignored() {
    for (content, expected) in [
        (
            "<allow_anonymous>yes</allow_anonymous><auth>EXTERNAL</auth>",
            Config::default(),
        ),
        ("<auth><x/></auth>", Config::default()),
        (
            r#"<limit name="max_incoming_bytes">1000</limit><limit>1</limit><limit name="x"/>"#,
            Config::default(),
        ),
        (
            "<fork>yes</fork>",
            Config {
                fork: true,
                ..Default::default()
            },
        ),
        (
            r#"<keep_umask foo="bar"/>"#,
            Config {
                keep_umask: true,
                ..Default::default()
            },
        ),
        // The `<keep_umask/>` inside `<syslog>` is no element of `<busconfig>`.
        (
            "<syslog><keep_umask/></syslog>",
            Config {
                syslog: true,
                ..Default::default()
            },
        ),
    ] {
        assert_eq!(parse(&busconfig(content)), expected, "{content:?}");
    }
    let deep = format!(
        "<syslog>{}{}</syslog>",
        "<a>".repeat(2000),
        "</a>".repeat(2000)
    );
    assert_eq!(
        parse(&busconfig(&deep)),
        Config {
            syslog: true,
            ..Default::default()
        }
    );
    for content in ["<fork><a></b></fork>", "<fork><a>", "<fork><!-- c </fork>"] {
        assert_fails(&busconfig(content));
    }
}

#[test]
fn unknown_elements_and_text_in_busconfig_are_rejected() {
    for content in [
        "<foo/>",
        "<Fork/>",
        "<keep-umask/>",
        // dbus-daemon supports these.
        r#"<apparmor mode="enabled"/>"#,
        r#"<selinux><associate own="org.example" context="c"/></selinux>"#,
        "hello",
        "<![CDATA[hello]]>",
        "&#65;",
        // Malformed markup, rather than a comment, a CDATA section or a declaration.
        "<!- c -->",
        "<![CDATA [x]]>",
        "<!ELEMENT fork ANY>",
    ] {
        assert_fails(&busconfig(content));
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
    // The attributes of an element of text are ignored.
    assert_eq!(
        parse(&busconfig(r#"<user foo="bar">alice</user>"#))
            .user
            .as_deref(),
        Some("alice"),
    );
}

#[test]
fn malformed_element_text_is_rejected() {
    for text in [
        "a & b",
        "a&amp b",
        "&foo;",
        "&#0;",
        "&#xD800;",
        "&#x110000;",
        "&#+65;",
        "&#X41;",
        "a<b/>c",
    ] {
        assert_fails(&busconfig(&format!("<user>{text}</user>")));
    }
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
        "<listen><a/>unix:path=/tmp/x</listen>",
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

/// Attributes that busd doesn't know are ignored, such as dbus-daemon's `log`, values and all:
/// only the values of those that it knows have their references resolved, which must be valid.
/// Each attribute must be well-formed, and given once.
#[test]
fn unknown_attributes_are_ignored() {
    for attributes in [
        r#"own="x" foo="y""#,
        r#"own="x" foo="a&foo;b""#,
        r#"own="x" log="true""#,
        r#"OWN="y" own="x""#,
    ] {
        let document = policy(&format!("<allow {attributes}/>"));
        assert_eq!(
            parse(&document).policies,
            [allow_own(Name::Exact("x".into()))],
            "{attributes:?}"
        );
    }
    let document = busconfig(r#"<policy context="default" foo="bar"><allow own="x"/></policy>"#);
    assert_eq!(
        parse(&document).policies,
        [allow_own(Name::Exact("x".into()))]
    );

    for attributes in [
        r#"own="x" own="y""#,
        r#"own="a&foo;b""#,
        r#"own="a & b""#,
        r#"own="&#0;""#,
        "own=x",
        "own",
        r#"own "x""#,
        r#"="x" own="y""#,
        // Only attributes that busd doesn't know, so no rule.
        r#"OWN="x""#,
    ] {
        assert_fails(&policy(&format!("<allow {attributes}/>")));
    }
}

/// Numbers are trimmed, and booleans take `1` and `0` too, as XML Schema's do, but the other
/// values are taken exactly. dbus-daemon takes `true` and `false` alone.
#[test]
fn typed_attribute_values() {
    for (attributes, max_fds) in [
        (r#"max_fds="12""#, 12),
        (r#"max_fds=" 12 ""#, 12),
        (r#"max_fds="+12""#, 12),
        (r#"max_fds="4294967295""#, u32::MAX),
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
        (r#"send_broadcast=" true ""#, true),
        (r#"send_broadcast="1""#, true),
        (r#"send_broadcast="false""#, false),
        (r#"send_broadcast="0""#, false),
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

    for rule in [
        r#"<allow receive_type="signal" max_fds="x"/>"#,
        r#"<allow receive_type="signal" max_fds="-1"/>"#,
        r#"<allow receive_type="signal" max_fds="4294967296"/>"#,
        r#"<allow receive_type="signal" min_fds=""/>"#,
        r#"<allow send_broadcast="yes"/>"#,
        r#"<allow send_broadcast="TRUE"/>"#,
        r#"<allow send_broadcast="False"/>"#,
        r#"<allow send_type=" signal "/>"#,
        r#"<allow send_type="Signal"/>"#,
    ] {
        assert_fails(&policy(rule));
    }
    for content in [
        r#"<policy context=" default "><allow own="x"/></policy>"#,
        r#"<include ignore_missing=" yes ">/nonexistent</include>"#,
        r#"<include ignore_missing="maybe">/nonexistent</include>"#,
    ] {
        assert_fails(&busconfig(content));
    }
}

/// A policy holds `<allow>` and `<deny>` rules alone, whose own content is ignored.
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
            r#"<allow own="x">text</allow>"#,
            vec![own(Access::Allow, "x")],
        ),
        (
            r#"<allow own="x"><deny own="y"/></allow>"#,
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

    for rules in [
        "hello",
        "&#65;",
        "<![CDATA[x]]>",
        "<foo/>",
        r#"<policy user="x"/>"#,
        r#"<Allow own="x"/>"#,
    ] {
        assert_fails(&policy(rules));
    }
}

/// Today, the prefix of a name is dropped, and the attributes of an element need no space between
/// them. dbus-daemon rejects both.
#[test]
fn namespaces_and_attributes_without_spaces_between() {
    assert_eq!(
        parse(&busconfig("<x:fork/>")),
        Config {
            fork: true,
            ..Default::default()
        }
    );
    assert_eq!(
        parse(&policy(r#"<allow x:own="x"/>"#)).policies,
        [allow_own(Name::Exact("x".into()))],
    );
    assert_eq!(
        parse(&policy(
            r#"<allow send_destination="x"send_type="signal"/>"#
        ))
        .policies,
        [Policy::DefaultContext(vec![Rule {
            access: Access::Allow,
            operation: Operation::Send(SendOperation {
                destination: Some(Name::Exact("x".into())),
                broadcast: None,
                message: MessageMatch {
                    r#type: Some(MessageType::Signal),
                    ..Default::default()
                },
            }),
        }])],
    );
}

/// The configuration that `document` parses into.
fn parse(document: &str) -> Config {
    Config::parse(document).unwrap_or_else(|e| panic!("{document:?} should parse: {e:#}"))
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
