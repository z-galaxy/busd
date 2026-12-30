use std::collections::HashMap;

use ntest::timeout;
use zbus::{
    fdo::RequestNameFlags,
    message,
    names::{UniqueName, WellKnownName},
    wire::Endian,
    Message, ObjectPath, Signature, Variant,
};

use super::*;
use crate::user::Users;

/// The bus takes as many rules as it may keep for the user of the client, whether they are of one
/// client or of several, and as many more as the client then removes.
#[test]
fn rules_of_a_user() {
    let user = user(Resources {
        num_match_rules: 3,
        ..Resources::MAX_PER_USER
    });
    let is_quota_exceeded = |result| matches!(result, Err(Error::LimitsExceeded(_)));
    let mut first = MatchRules::new(&["arg0='1'", "arg0='2'"], &user).unwrap();
    {
        let mut second = MatchRules::default();
        assert!(second.add("arg0='1'", &user).unwrap());

        assert!(is_quota_exceeded(second.add("arg0='2'", &user)));
        assert!(is_quota_exceeded(first.add("arg0='3'", &user)));
        assert_eq!((first.len(), second.len()), (2, 1));

        first.remove("arg0='1'").unwrap();
        assert!(second.add("arg0='2'", &user).unwrap());
        assert!(is_quota_exceeded(first.add("arg0='1'", &user)));
    }
    assert!(first.add("arg0='1'", &user).unwrap());
}

/// A client has a rule until it removed the rule as many times as it added it. The rule counts once
/// meanwhile.
#[test]
fn rule_added_several_times() {
    let user = user(Resources {
        num_match_rules: 1,
        ..Resources::MAX_PER_USER
    });
    let mut rules = MatchRules::default();
    let rule = "arg0='1'";

    assert!(rules.add(rule, &user).unwrap());
    assert!(!rules.add(rule, &user).unwrap());
    assert!(!rules.add(rule, &user).unwrap());
    assert_eq!(rules.len(), 1);
    assert!(!rules.remove(rule).unwrap());
    // The next instance of the bus goes on with the count.
    #[cfg(target_os = "linux")]
    let mut rules = MatchRules::taken_over(rules.into_hand_over(), &user);
    assert!(!rules.remove(rule).unwrap());
    assert_eq!(rules.len(), 1);
    assert!(rules.remove(rule).unwrap());
    assert!(rules.is_empty());
    assert!(rules.add(rule, &user).unwrap());
}

/// The rules that a client removed take up no room any more, however many they were.
#[test]
fn removed_rules_take_no_room() {
    let user = user(Resources::MAX_PER_USER);
    let mut rules = MatchRules::default();
    let added: Vec<_> = (0..1000).map(|i| format!("arg0='{i}'")).collect();
    for rule in &added {
        rules.add(rule, &user).unwrap();
    }

    for rule in &added[10..] {
        rules.remove(rule).unwrap();
    }
    assert!(rules.0.capacity() < 50, "{}", rules.0.capacity());
}

/// The rules that another instance of the bus handed over count for the user of the client, however
/// many they are.
#[test]
#[cfg(target_os = "linux")]
fn rules_taken_over() {
    let user = user(Resources {
        num_match_rules: 1,
        ..Resources::MAX_PER_USER
    });
    let rules = ["arg0='1'", "arg0='2'"].map(|rule| (OwnedMatchRule::try_from(rule).unwrap(), 1));
    let mut rules = MatchRules::taken_over(rules.into(), &user);
    assert_eq!(rules.len(), 2);

    rules.remove("arg0='1'").unwrap();
    let added = rules.add("arg0='3'", &user);
    assert!(matches!(added, Err(Error::LimitsExceeded(_))), "{added:?}");
    rules.remove("arg0='2'").unwrap();
    assert!(rules.add("arg0='3'", &user).unwrap());
}

/// A rule can be as long as the other buses take it, and no longer. The bus adds and removes no
/// rule that isn't valid.
#[test]
fn invalid_rules() {
    let user = user(Resources::MAX_PER_USER);
    let mut rules = MatchRules::default();
    let of_len = |len| format!("arg0='{}'", "x".repeat(len - "arg0=''".len()));

    assert!(rules.add(&of_len(MAX_LEN), &user).unwrap());
    for rule in [
        &*of_len(MAX_LEN + 1),
        "no rule",
        "path='a'",
        "path='/a',path_namespace='/a'",
        "arg0pathfoo='/a'",
        "arg+1='x'",
        "x='y'",
    ] {
        let added = rules.add(rule, &user);
        assert!(
            matches!(added, Err(Error::MatchRuleInvalid(_))),
            "{added:?}"
        );
        let removed = rules.remove(rule);
        assert!(
            matches!(removed, Err(Error::MatchRuleInvalid(_))),
            "{removed:?}"
        );
    }
    let removed = rules.remove("arg0='y'");
    assert!(
        matches!(removed, Err(Error::MatchRuleNotFound(_))),
        "{removed:?}"
    );
}

/// Each key of a rule is checked against the part of the message that it's about, and all of them
/// have to match.
#[test]
fn keys() {
    let path = ObjectPath::try_from("/x/y").unwrap();
    let msg = signal()
        .build(&("a.b.c", &path, 3u32, "z", ("nested",)))
        .unwrap();

    for rule in [
        "",
        "type='signal'",
        "sender=':busd.1'",
        "sender='org.zbus.Owned'",
        "destination=':busd.2'",
        "path='/a/b/c'",
        "path_namespace='/a/b/c'",
        "path_namespace='/a/b'",
        "path_namespace='/'",
        "interface='org.zbus.Test'",
        "member='Changed'",
        "arg0='a.b.c'",
        "arg0namespace='a.b.c'",
        "arg0namespace='a.b'",
        "arg0namespace='a'",
        "arg1path='/x/y'",
        "arg3='z'",
        "type='signal',sender='org.zbus.Owned',path='/a/b/c',interface='org.zbus.Test',\
         member='Changed',arg0='a.b.c',arg1path='/x/y',arg3='z'",
    ] {
        assert!(matches(rule, &msg), "{rule}");
    }
    for rule in [
        "type='method_call'",
        "sender=':busd.2'",
        "sender='org.zbus.OwnedByAnother'",
        "sender='org.zbus.NotOwned'",
        "path='/a/b'",
        "path_namespace='/a/c'",
        "path_namespace='/a/b/cd'",
        "path_namespace='/a/b/c/d'",
        "interface='org.zbus.Test2'",
        "member='Change'",
        "arg0='a.b'",
        "arg0namespace='a.b.c.d'",
        "arg0namespace='a.b.cd'",
        "arg0path='/x/y'",
        // A string doesn't match a path, nor any other type.
        "arg1='/x/y'",
        "arg2='3'",
        "arg4='nested'",
        "arg63=''",
        "type='signal',member='Changed',arg3='a'",
    ] {
        assert!(!matches(rule, &msg), "{rule}");
    }
}

/// Only a bus name or an interface name is within a namespace. A string that merely starts like one
/// isn't. A rule for the string itself matches it all the same.
#[test]
fn argument_in_a_namespace() {
    let signal = |argument: &str| signal().build(&(argument,)).unwrap();

    for name in ["org.example", "org.example.App", "org.example.App-1.Window"] {
        assert!(
            matches("arg0namespace='org.example'", &signal(name)),
            "{name}"
        );
    }
    for argument in [
        "org.example.App/Window",
        "org.example.App Window",
        "org.example.",
        "org.example..App",
        "org.example.1",
    ] {
        let msg = signal(argument);
        assert!(!matches("arg0namespace='org.example'", &msg), "{argument}");
        assert!(matches(&format!("arg0='{argument}'"), &msg), "{argument}");
    }
}

/// A rule with a destination matches the messages for the owner of that unique name, also where
/// they go to a well-known name of it.
#[test]
fn destination() {
    let matches = |destination| {
        let msg = signal().destination(destination).build(&()).unwrap();

        matches("destination=':busd.1'", &msg)
    };

    assert!(matches(":busd.1"));
    assert!(matches("org.zbus.Owned"));
    assert!(!matches(":busd.2"));
    assert!(!matches("org.zbus.OwnedByAnother"));
    assert!(!matches("org.zbus.NotOwned"));
}

/// The object of a message is in the namespaces of the objects above it, and not in those whose
/// path only starts like its own.
#[test]
fn path_namespace() {
    let matches = |path| {
        let msg = Message::signal(path, "org.zbus.Test", "Changed")
            .sender(":busd.1")
            .build(&())
            .unwrap();

        matches("path_namespace='/a/b'", &msg)
    };

    assert!(matches("/a/b"));
    assert!(matches("/a/b/c"));
    assert!(!matches("/a/bc"));
    assert!(!matches("/a"));
}

/// An argument matches a path that it's equal to, whether it's a string or a path. It also matches
/// one that it's a prefix of, if it ends with a `/`.
#[test]
fn path_arguments() {
    let path = |path| {
        signal()
            .build(&ObjectPath::try_from(path).unwrap())
            .unwrap()
    };
    let string = |string| signal().build(&string).unwrap();

    for msg in [path("/a/b"), string("/a/b"), string("/a/"), path("/")] {
        assert!(matches("arg0path='/a/b'", &msg), "{msg:?}");
    }
    for msg in [path("/a"), path("/a/bc"), string("/a/b/"), string("/a/b/c")] {
        assert!(!matches("arg0path='/a/b'", &msg), "{msg:?}");
    }
    // The root is the only path that ends with a `/`.
    for msg in [path("/"), path("/a"), string("/a/b")] {
        assert!(matches("arg0path='/'", &msg), "{msg:?}");
    }
    assert!(!matches("arg0path='/'", &string("a")));
    // The path of a rule can end with a `/` though it's not the root.
    for msg in [path("/a/b"), path("/"), string("/a/"), string("/a/b/c")] {
        assert!(matches("arg0path='/a/'", &msg), "{msg:?}");
    }
    for msg in [path("/a"), path("/ab"), string("/ab/")] {
        assert!(!matches("arg0path='/a/'", &msg), "{msg:?}");
    }
}

/// A rule finds an argument after arguments of every other type, in both byte orders.
#[test]
fn argument_after_others() {
    let path = ObjectPath::try_from("/a").unwrap();
    let signature = Signature::try_from("a{sv}").unwrap();
    let dict = HashMap::from([("key", Variant::from("value"))]);
    let no_numbers = Vec::<u64>::new();
    let no_entries = HashMap::<u8, u8>::new();
    let structure = (1u8, ("x", vec![2u16]), 3u8);
    let variants = [
        Variant::from("x"),
        Variant::from(4.0f64),
        Variant::from(vec![5u64]),
        Variant::from(dict.clone()),
        Variant::from(structure.clone()),
        Variant::new(Variant::from(6u8)),
    ];
    for endian in [Endian::Little, Endian::Big] {
        let signal = || signal().endian(endian);
        let mut msgs = vec![
            signal().build(&("found",)),
            signal().build(&(1u8, true, 2i16, 3u32, 4u64, 5.0f64, "found")),
            signal().build(&("x", &path, &signature, "found")),
            signal().build(&(vec!["x"], vec![1u8; 3], &no_numbers, "found")),
            signal().build(&(&dict, 1u8, &no_entries, "found")),
            signal().build(&(1u8, &structure, "found")),
        ];
        msgs.extend(
            variants
                .iter()
                .map(|variant| signal().build(&(1u8, variant, "found"))),
        );
        for msg in msgs {
            let msg = msg.unwrap();
            let last = match msg.body().signature() {
                Signature::Structure(arguments) => arguments.iter().count() - 1,
                _ => 0,
            };

            assert!(matches(&format!("arg{last}='found'"), &msg), "{msg:?}");
        }
    }
}

/// A rule finds the only argument of a message, but not one within a structure, and no argument in
/// a message without any.
#[test]
fn single_argument() {
    assert!(matches("arg0='x'", &signal().build(&"x").unwrap()));
    assert!(!matches("arg0='x'", &signal().build(&(("x",),)).unwrap()));
    assert!(!matches("arg0='x'", &signal().build(&()).unwrap()));
}

/// Rules that look at the arguments don't each read the whole body of a message.
#[test]
#[timeout(10000)]
fn many_rules_and_a_large_body() {
    let mut rules = MatchRules::default();
    let user = user(Resources::MAX_PER_USER);
    for i in 0..1000 {
        rules.add(&format!("arg1='{i}'"), &user).unwrap();
    }
    let msg = signal().build(&(vec![0u8; 16 * 1024 * 1024], "x")).unwrap();

    assert!(!rules.matches(&Facts::new(&msg, &msg.header()), &names()));
}

/// Whether `rule` matches `msg`, with the owners of [`names`].
fn matches(rule: &str, msg: &Message) -> bool {
    let rules = MatchRules::new(&[rule], &user(Resources::MAX_PER_USER)).unwrap();

    rules.matches(&Facts::new(msg, &msg.header()), &names())
}

/// A user that the bus keeps up to `max` for.
fn user(max: Resources) -> User {
    Users::new(max).user(1)
}

/// The names that `:busd.1` and `:busd.2` own.
fn names() -> NameRegistry {
    let mut names = NameRegistry::default();
    for (name, owner) in [
        ("org.zbus.Owned", ":busd.1"),
        ("org.zbus.OwnedByAnother", ":busd.2"),
    ] {
        names
            .request_name(
                WellKnownName::try_from(name).unwrap(),
                UniqueName::try_from(owner).unwrap(),
                RequestNameFlags::empty(),
                &user(Resources::MAX_PER_USER),
            )
            .unwrap();
    }

    names
}

/// A signal of `:busd.1`.
fn signal() -> message::Builder<'static> {
    Message::signal("/a/b/c", "org.zbus.Test", "Changed").sender(":busd.1")
}
