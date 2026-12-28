use std::{path::PathBuf, str::FromStr};

use busd::config::{
    Access, BusType, Config, ConnectOperation, Limits, MessageMatch, MessageType, Name,
    NameOwnership, Operation, Policy, ReceiveOperation, Rule, SendOperation,
};
use zbus::Address;

#[test]
fn config_read_file_with_includes_ok() {
    let got =
        Config::read_file("./tests/data/valid.conf").expect("should read and parse XML input");

    assert_eq!(
        got,
        Config {
            listen: Some(Address::from_str("unix:path=/tmp/a").expect("should parse address")),
            policies: vec![
                Policy::DefaultContext(vec![
                    Rule {
                        access: Access::Allow,
                        operation: Operation::Own(NameOwnership {
                            own: Some(Name::Any)
                        })
                    },
                    Rule {
                        access: Access::Deny,
                        operation: Operation::Own(NameOwnership {
                            own: Some(Name::Any)
                        })
                    },
                ]),
                Policy::MandatoryContext(vec![
                    Rule {
                        access: Access::Deny,
                        operation: Operation::Own(NameOwnership {
                            own: Some(Name::Any)
                        })
                    },
                    Rule {
                        access: Access::Allow,
                        operation: Operation::Own(NameOwnership {
                            own: Some(Name::Any)
                        })
                    },
                ],),
            ],
            ..Default::default()
        }
    );
}

#[test]
fn config_read_file_example_session_disable_stats_conf_ok() {
    let got = Config::read_file("./tests/data/example-session-disable-stats.conf")
        .expect("should read and parse XML input");

    assert_eq!(
        got,
        Config {
            policies: vec![Policy::DefaultContext(vec![Rule {
                access: Access::Deny,
                operation: Operation::Send(SendOperation {
                    destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                    broadcast: None,
                    message: MessageMatch {
                        interface: Some(String::from("org.freedesktop.DBus.Debug.Stats")),
                        ..Default::default()
                    }
                })
            },]),],
            ..Default::default()
        }
    );
}

#[test]
fn config_read_file_example_system_enable_stats_conf_ok() {
    let got = Config::read_file("./tests/data/example-system-enable-stats.conf")
        .expect("should read and parse XML input");

    assert_eq!(
        got,
        Config {
            policies: vec![Policy::User(
                vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Debug.Stats")),
                            ..Default::default()
                        }
                    })
                }],
                String::from("USERNAME"),
            ),],
            ..Default::default()
        }
    );
}

#[test]
fn config_read_file_session_conf_ok() {
    let mut got =
        Config::read_file("./tests/data/session.conf").expect("should read and parse XML input");

    assert!(!got.servicedirs.is_empty());

    // nuking this to make it easier to `assert_eq!()`
    got.servicedirs = vec![];

    assert_eq!(
        got,
        Config {
            listen: Some(
                Address::from_str("unix:path=/run/user/1000/bus").expect("should parse address")
            ),
            keep_umask: true,
            limits: Limits {
                max_connections_per_user: 100_000,
                max_match_rules_per_connection: 50_000,
                max_outgoing_bytes: 1_000_000_000,
                max_outgoing_unix_fds: 250_000_000,
            },
            policies: vec![Policy::DefaultContext(vec![
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Any),
                        broadcast: None,
                        message: MessageMatch::default()
                    })
                },
                // `<allow eavesdrop="true"/>` is a receive rule with no restriction.
                Rule {
                    access: Access::Allow,
                    operation: Operation::Receive(ReceiveOperation {
                        sender: None,
                        message: MessageMatch::default()
                    })
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Own(NameOwnership {
                        own: Some(Name::Any),
                    })
                },
            ]),],
            r#type: Some(BusType::Session),
            ..Default::default()
        }
    );
}

#[test]
fn config_read_file_system_conf_ok() {
    let want = Config {
        fork: true,
        listen: Some(
            Address::from_str("unix:path=/var/run/dbus/system_bus_socket")
                .expect("should parse address"),
        ),
        pidfile: Some(PathBuf::from("@DBUS_SYSTEM_PID_FILE@")),
        policies: vec![
            Policy::DefaultContext(vec![
                Rule {
                    access: Access::Allow,
                    operation: Operation::Connect(ConnectOperation {
                        group: None,
                        user: Some(String::from("*")),
                    }),
                },
                Rule {
                    access: Access::Deny,
                    operation: Operation::Own(NameOwnership {
                        own: Some(Name::Any),
                    }),
                },
                Rule {
                    access: Access::Deny,
                    operation: Operation::Send(SendOperation {
                        destination: None,
                        broadcast: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::MethodCall),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: None,
                        broadcast: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::Signal),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: None,
                        broadcast: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::MethodReturn),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: None,
                        broadcast: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::Error),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Receive(ReceiveOperation {
                        sender: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::MethodCall),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Receive(ReceiveOperation {
                        sender: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::MethodReturn),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Receive(ReceiveOperation {
                        sender: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::Error),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Receive(ReceiveOperation {
                        sender: None,
                        message: MessageMatch {
                            r#type: Some(MessageType::Signal),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Introspectable")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Properties")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Containers1")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Deny,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus")),
                            member: Some(String::from("UpdateActivationEnvironment")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Deny,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Debug.Stats")),
                            ..Default::default()
                        },
                    }),
                },
                Rule {
                    access: Access::Deny,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.systemd1.Activator")),
                            ..Default::default()
                        },
                    }),
                },
            ]),
            Policy::User(
                vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.systemd1.Activator")),
                            ..Default::default()
                        },
                    }),
                }],
                String::from("root"),
            ),
            Policy::User(
                vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Monitoring")),
                            ..Default::default()
                        },
                    }),
                }],
                String::from("root"),
            ),
            Policy::User(
                vec![Rule {
                    access: Access::Allow,
                    operation: Operation::Send(SendOperation {
                        destination: Some(Name::Exact(String::from("org.freedesktop.DBus"))),
                        broadcast: None,
                        message: MessageMatch {
                            interface: Some(String::from("org.freedesktop.DBus.Debug.Stats")),
                            ..Default::default()
                        },
                    }),
                }],
                String::from("root"),
            ),
        ],
        servicehelper: Some(PathBuf::from("@DBUS_LIBEXECDIR@/dbus-daemon-launch-helper")),
        syslog: true,
        r#type: Some(BusType::System),
        user: Some(String::from("@DBUS_USER@")),
        ..Default::default()
    };

    let mut got =
        Config::read_file("./tests/data/system.conf").expect("should read and parse XML input");

    assert!(!got.servicedirs.is_empty());

    // nuking this to make it easier to `assert_eq!()`
    got.servicedirs = vec![];

    assert_eq!(got, want,);
}

#[test]
fn config_read_file_real_usr_share_dbus1_session_conf_ok() {
    let config_path = PathBuf::from("/usr/share/dbus-1/session.conf");
    if !config_path.exists() {
        return;
    }
    Config::read_file(config_path).expect("should read and parse XML input");
}

#[test]
fn config_read_file_real_usr_share_dbus1_system_conf_ok() {
    let config_path = PathBuf::from("/usr/share/dbus-1/system.conf");
    if !config_path.exists() {
        return;
    }
    Config::read_file(config_path).expect("should read and parse XML input");
}

/// Each typical configuration file parses into a policy for each of its `<policy>` elements, of
/// the same kind, with a rule for each of their `<allow>` and `<deny>` elements, but for an
/// `at_console` policy, which busd doesn't support: it parses into a placeholder, without rules.
#[test]
fn config_parse_typical_ok() {
    for (file, expected) in TYPICAL {
        let config = Config::parse(&read_typical(file)).expect("should parse XML input");
        let policies: Vec<_> = config.policies.iter().map(policy_summary).collect();
        assert_eq!(policies, *expected, "{file}");
    }
}

/// Every prefix of a typical configuration file parses, or fails to, without a panic, wherever it
/// ends. The files over 8 KiB, which would take seconds, have nothing that the others lack.
#[test]
fn config_parse_typical_prefixes_ok() {
    for (file, _) in TYPICAL {
        let text = read_typical(file);
        if text.len() > 8192 {
            continue;
        }
        for end in (0..text.len()).filter(|end| text.is_char_boundary(*end)) {
            let _ = Config::parse(&text[..end]);
        }
    }
}

/// A file that an `<include>` names must be there, and the error names it where it's not.
#[test]
fn config_read_file_with_missing_include_err() {
    let error = Config::read_file("./tests/data/missing_include.conf").unwrap_err();

    assert!(format!("{error:#}").contains("/missing.conf'"), "{error:#}");
}

#[should_panic]
#[test]
fn config_read_file_with_transitive_missing_include_err() {
    Config::read_file("./tests/data/transitive_missing_include.conf")
        .expect("should read and parse XML input");
}

/// `ignore_missing` leaves out a file that is missing, but one that is there and fails to be
/// parsed is an error, as it is to dbus-broker.
#[test]
fn config_read_file_with_ignore_missing_include_of_malformed_file_err() {
    let error = Config::read_file("./tests/data/ignore_missing_malformed.conf").unwrap_err();

    assert!(
        format!("{error:#}").contains("/malformed.conf'"),
        "{error:#}"
    );
}

/// `ignore_missing` is of the `<include>` that it is on alone, as it is to dbus-broker: a file
/// that it includes must include no file that is missing either, unless the `<include>` of that
/// file has `ignore_missing` too.
#[test]
fn config_read_file_with_ignore_missing_include_of_transitive_missing_include_err() {
    let error = Config::read_file("./tests/data/ignore_missing_transitive.conf").unwrap_err();

    assert!(format!("{error:#}").contains("/missing.conf'"), "{error:#}");
}

/// An `<includedir>` that names a file is left out, as one that is missing is, as dbus-broker
/// leaves them out.
#[test]
fn config_read_file_with_includedir_of_file_ok() {
    let got = Config::read_file("./tests/data/includedir_of_file.conf")
        .expect("should read and parse XML input");

    assert_eq!(got, Config::default());
}

/// Whatever has a name that ends in `.conf` in an `<includedir>` is included, as it is by
/// dbus-broker, so one that is a directory is an error.
#[test]
fn config_read_file_with_includedir_with_directory_err() {
    let error = Config::read_file("./tests/data/includedir_with_directory.conf").unwrap_err();

    assert!(
        format!("{error:#}").contains("/directory.conf'"),
        "{error:#}"
    );
}

/// The files of an `<includedir>` are included in the order of their names, as dbus-broker
/// includes them, whatever order the directory lists them in.
#[test]
fn config_read_file_with_includedir_in_order_of_names_ok() {
    let got = Config::read_file("./tests/data/includedir_order.conf")
        .expect("should read and parse XML input");

    assert_eq!(
        got,
        Config {
            policies: ["A", "B", "C", "D", "E"]
                .iter()
                .map(|name| allow_own(&format!("org.example.{name}")))
                .collect(),
            ..Default::default()
        }
    );
}

/// A file that includes itself is read once, and the include is ignored.
#[test]
fn config_read_file_with_self_include_ok() {
    let got = Config::read_file("./tests/data/circular_self.conf")
        .expect("should read and parse XML input");

    assert_eq!(
        got,
        Config {
            listen: Some(Address::from_str("unix:path=/tmp/self").expect("should parse address")),
            ..Default::default()
        }
    );
}

/// Files that include each other are each read once, in the order of the chain from the first.
#[test]
fn config_read_file_with_circular_includes_ok() {
    let got =
        Config::read_file("./tests/data/circular_a.conf").expect("should read and parse XML input");
    assert_eq!(
        got,
        Config {
            policies: vec![allow_own("org.example.A"), allow_own("org.example.B")],
            ..Default::default()
        }
    );

    let got =
        Config::read_file("./tests/data/circular_b.conf").expect("should read and parse XML input");
    assert_eq!(
        got,
        Config {
            policies: vec![allow_own("org.example.B"), allow_own("org.example.A")],
            ..Default::default()
        }
    );
}

/// A file of an `<includedir>` that includes the file with that `<includedir>` is ignored.
#[test]
fn config_read_file_with_circular_includedir_ok() {
    let got = Config::read_file("./tests/data/circular_includedir.conf")
        .expect("should read and parse XML input");
    assert_eq!(
        got,
        Config {
            policies: vec![allow_own("org.example.Dir"), allow_own("org.example.Back")],
            ..Default::default()
        }
    );
}

/// A file that is included from two places is read both times, as it is not circular.
#[test]
fn config_read_file_with_file_included_twice_ok() {
    let got = Config::read_file("./tests/data/included_twice.conf")
        .expect("should read and parse XML input");

    let mandatory = Policy::MandatoryContext(vec![
        Rule {
            access: Access::Deny,
            operation: Operation::Own(NameOwnership {
                own: Some(Name::Any),
            }),
        },
        Rule {
            access: Access::Allow,
            operation: Operation::Own(NameOwnership {
                own: Some(Name::Any),
            }),
        },
    ]);
    assert_eq!(
        got,
        Config {
            policies: vec![mandatory.clone(), mandatory],
            ..Default::default()
        }
    );
}

/// The files of `tests/data/typical`, each with a summary of each of its policies, in order.
const TYPICAL: &[(&str, &[&str])] = &[
    ("session.conf", &["default: 3"]),
    (
        "system.conf",
        &[
            "default: 16",
            "user root: 1",
            "user root: 1",
            "group adm: 1",
            "user root: 1",
        ],
    ),
    ("system-local.conf", &["mandatory: 2"]),
    (
        "system.d/org.example.Authority1.conf",
        &[
            "user example-authority: 2",
            "at_console",
            "default: 2",
            "user example-authority: 1",
        ],
    ),
    (
        "system.d/org.example.Clock1.conf",
        &["user root: 3", "default: 2"],
    ),
    (
        "system.d/org.example.Network1.conf",
        &["user example-network: 3", "group netdev: 1", "default: 4"],
    ),
    (
        "system.d/org.example.Packages.conf",
        &["default: 5", "user root: 1", "group sudo: 1"],
    ),
    (
        "system.d/org.example.Tasks1.conf",
        &["user root: 3", "default: 102"],
    ),
];

/// The text of `file` of `tests/data/typical`.
fn read_typical(file: &str) -> String {
    let path = PathBuf::from("tests/data/typical").join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

/// The kind of `policy`, and the number of its rules.
fn policy_summary(policy: &Policy) -> String {
    match policy {
        Policy::DefaultContext(rules) => format!("default: {}", rules.len()),
        Policy::Group(rules, group) => format!("group {group}: {}", rules.len()),
        Policy::MandatoryContext(rules) => format!("mandatory: {}", rules.len()),
        Policy::User(rules, user) => format!("user {user}: {}", rules.len()),
        Policy::Unsupported => String::from("at_console"),
    }
}

/// A default-context policy that allows owning `name`.
fn allow_own(name: &str) -> Policy {
    Policy::DefaultContext(vec![Rule {
        access: Access::Allow,
        operation: Operation::Own(NameOwnership {
            own: Some(Name::Exact(String::from(name))),
        }),
    }])
}
