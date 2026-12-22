use std::{
    env::current_dir,
    ffi::OsString,
    fs::{read_dir, read_to_string},
    io,
    path::{Path, PathBuf},
    str::FromStr,
};

use crate::{debug, warn};
use anyhow::{Context, Error, Result};

use super::{
    rule::{
        Access, ConnectOperation, MessageMatch, NameOwnership, Operation, ReceiveOperation, Rule,
        SendOperation,
    },
    BusType, MessageType, Name, Policy,
};

mod parser;

/// The bus configuration.
///
/// This is currently only loaded from the [XML configuration files] defined by the specification.
/// We plan to add support for other formats (e.g JSON) in the future.
///
/// [XML configuration files]: https://dbus.freedesktop.org/doc/dbus-daemon.1.html#configuration_file
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub busconfig: Vec<Element>,
    file_path: Option<PathBuf>,
}

impl FromStr for Document {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parser::parse(s)
    }
}

impl Document {
    pub fn read_file(file_path: impl AsRef<Path>) -> Result<Document> {
        let file_path = file_path.as_ref();
        let text = read_to_string(file_path)
            .with_context(|| format!("cannot read '{}'", file_path.display()))?;

        Document::parse_file(&text, file_path, &mut Vec::new())
    }

    /// The document of `text`, that of the file at `file_path`, which the files of `ancestors` led
    /// to: each of them includes the next, and the last one includes this file. They go by their
    /// canonical paths.
    fn parse_file(text: &str, file_path: &Path, ancestors: &mut Vec<PathBuf>) -> Result<Document> {
        let mut doc = Document::from_str(text)
            .with_context(|| format!("cannot parse '{}'", file_path.display()))?;
        doc.file_path = Some(file_path.to_path_buf());
        let doc = doc.resolve_includedirs()?;
        let Ok(canonical) = file_path.canonicalize() else {
            return doc.resolve_includes(ancestors);
        };
        // The file is one of the ancestors of the files that it includes.
        ancestors.push(canonical);
        let doc = doc.resolve_includes(ancestors);
        ancestors.pop();

        doc
    }

    fn resolve_includedirs(self) -> Result<Document> {
        let base_path = self.base_path()?;
        let Document {
            busconfig,
            file_path,
        } = self;

        let mut doc = Document {
            busconfig: vec![],
            file_path: None,
        };

        for el in busconfig {
            match el {
                Element::Includedir(dir_path) => {
                    let dir_path = resolve_include_path(&base_path, &dir_path);
                    // The entries go by the canonical path of the directory, which is absolute,
                    // as the path of an `<include>` that is relative is taken for one relative to
                    // the file that holds it.
                    let entries = match dir_path.canonicalize().and_then(read_dir) {
                        Ok(entries) => entries,
                        // The configuration of the reference implementation names directories
                        // that many systems lack. As dbus-broker does, busd leaves out one that is
                        // missing or that names a file, but no other that fails to be read.
                        Err(err) if is_missing(&err) => {
                            debug!(
                                "ignoring '<includedir>{}</includedir>': {err}",
                                dir_path.display()
                            );
                            continue;
                        }
                        Err(err) => {
                            return Err(Error::new(err).context(format!(
                                "cannot read '<includedir>{}</includedir>'",
                                dir_path.display()
                            )));
                        }
                    };
                    let mut files = Vec::new();
                    for entry in entries {
                        let path = entry?.path();
                        // Whatever has a name that ends in `.conf` is included, as dbus-broker
                        // includes it, so one that is a directory is an error.
                        if path.extension() == Some(&OsString::from("conf")) {
                            files.push(path);
                        }
                    }
                    // The order that a directory lists its entries in depends on the file system.
                    // Within a policy context, later rules take precedence, so the files are
                    // included in the order of their names, as dbus-broker includes them.
                    files.sort();
                    for file_path in files {
                        doc.busconfig.push(Element::Include(IncludeElement {
                            file_path,
                            ..Default::default()
                        }));
                    }
                }
                _ => doc.busconfig.push(el),
            }
        }

        doc.file_path = file_path;
        Ok(doc)
    }

    /// The document, with the elements of each file that it includes in place of the `<include>`.
    ///
    /// `ancestors` are the files that are being read on the way to this document, its own included.
    /// An `<include>` of one of them is ignored, with a warning, as dbus-broker does, since reading
    /// the file again would never end. A file that several files include is no such thing, and is
    /// read each time.
    fn resolve_includes(self, ancestors: &mut Vec<PathBuf>) -> Result<Document> {
        let base_path = self.base_path()?;
        let Document {
            busconfig,
            file_path,
        } = self;

        let mut doc = Document {
            busconfig: vec![],
            file_path: None,
        };

        for el in busconfig {
            match el {
                Element::Include(include) => {
                    if include.if_selinux_enable == IncludeOption::Yes
                        || include.selinux_root_relative == IncludeOption::Yes
                    {
                        // TODO: implement SELinux support
                        continue;
                    }

                    let ignore_missing = include.ignore_missing == IncludeOption::Yes;
                    let file_path = resolve_include_path(&base_path, &include.file_path);
                    let (file_path, text) = match read_include(&file_path, ancestors) {
                        Ok(Some(read)) => read,
                        Ok(None) => continue,
                        // The configuration of the reference implementation names files that it
                        // does without, and that many systems lack. As dbus-broker does, busd
                        // leaves out such a file only where it is missing.
                        Err(err) if ignore_missing && is_missing(&err) => {
                            debug!(
                                "ignoring '<include>{}</include>': {err}",
                                file_path.display()
                            );
                            continue;
                        }
                        Err(err) => {
                            let context = format!("cannot read '{}'", file_path.display());
                            return Err(Error::new(err).context(context));
                        }
                    };
                    // A file that is there and fails to be parsed is an error, and so is a file
                    // that it includes that is missing, `ignore_missing` or not, as they are to
                    // dbus-broker.
                    let mut included = Document::parse_file(&text, &file_path, ancestors)?;
                    doc.busconfig.append(&mut included.busconfig);
                }
                _ => doc.busconfig.push(el),
            }
        }

        doc.file_path = file_path;
        Ok(doc)
    }

    fn base_path(&self) -> Result<PathBuf> {
        match &self.file_path {
            Some(some) => Ok(some
                .parent()
                .ok_or_else(|| Error::msg("`<include>` path should contain a file name"))?
                .to_path_buf()),
            None => {
                warn!("cannot determine file path for this XML document, using current working directory");
                current_dir().map_err(Error::msg)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Element {
    AllowAnonymous,
    Auth,
    Fork,
    /// Include a file at this point. If the filename is relative, it is located relative to the
    /// configuration file doing the including.
    Include(IncludeElement),
    /// Files in the directory are included in the order of their names.
    /// Only files ending in ".conf" are included.
    Includedir(PathBuf),
    KeepUmask,
    Listen(String),
    Limit,
    Pidfile(PathBuf),
    Policy(PolicyElement),
    Servicedir(PathBuf),
    Servicehelper(PathBuf),
    /// Requests a standard set of session service directories.
    /// Its effect is similar to specifying a series of `<servicedir/>` elements for each of the
    /// data directories, in the order given here.
    StandardSessionServicedirs,
    /// Specifies the standard system-wide activation directories that should be searched for
    /// service files.
    StandardSystemServicedirs,
    Syslog,
    Type(BusType),
    User(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IncludeElement {
    ignore_missing: IncludeOption,

    // TODO: implement SELinux
    if_selinux_enable: IncludeOption,
    selinux_root_relative: IncludeOption,

    file_path: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum IncludeOption {
    #[default]
    No,
    Yes,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PolicyContext {
    Default,
    Mandatory,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolicyElement {
    pub at_console: Option<String>,
    pub context: Option<PolicyContext>,
    pub group: Option<String>,
    pub rules: Vec<RuleElement>,
    pub user: Option<String>,
}

impl PolicyElement {
    /// The policy that the element represents, or `None` if the policy is left out.
    pub(super) fn into_policy(self) -> Result<Option<Policy>> {
        match self {
            // Ignore the rules of the unsupported `at_console` context, but keep a placeholder for
            // the policy. Otherwise, a configuration of a bus other than a system bus that has
            // only such policies would fall back to the open policy.
            PolicyElement {
                at_console: Some(_),
                context: None,
                group: None,
                user: None,
                ..
            } => {
                warn!(
                    "Ignoring the rules of an `at_console` policy, which the bus doesn't support"
                );

                Ok(Some(Policy::Unsupported))
            }
            PolicyElement {
                at_console: None,
                context: Some(c),
                group: None,
                rules,
                user: None,
            } => Ok(Some(match c {
                PolicyContext::Default => Policy::DefaultContext(rules_of(rules)?),
                PolicyContext::Mandatory => Policy::MandatoryContext(rules_of(rules)?),
            })),
            PolicyElement {
                at_console: None,
                context: None,
                group: Some(group),
                rules,
                user: None,
            } => Ok(Some(Policy::Group(rules_of(rules)?, group))),
            PolicyElement {
                at_console: None,
                context: None,
                group: None,
                rules,
                user: Some(user),
            } => Ok(Some(Policy::User(rules_of(rules)?, user))),
            _ => Err(Error::msg(format!(
                "policy contains conflicting attributes: {self:?}"
            ))),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuleAttributes {
    pub max_fds: Option<u32>,
    pub min_fds: Option<u32>,

    pub receive_error: Option<String>,
    pub receive_interface: Option<String>,
    /// deprecated and ignored
    pub receive_member: Option<String>,
    pub receive_path: Option<String>,
    pub receive_sender: Option<String>,
    pub receive_type: Option<MessageType>,

    pub send_broadcast: Option<bool>,
    pub send_destination: Option<String>,
    pub send_destination_prefix: Option<String>,
    pub send_error: Option<String>,
    pub send_interface: Option<String>,
    pub send_member: Option<String>,
    pub send_path: Option<String>,
    pub send_type: Option<MessageType>,

    /// deprecated and ignored
    pub receive_requested_reply: Option<bool>,
    /// deprecated and ignored
    pub send_requested_reply: Option<bool>,

    /// deprecated and ignored
    pub eavesdrop: Option<bool>,

    pub own: Option<String>,
    pub own_prefix: Option<String>,

    pub group: Option<String>,
    pub user: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RuleElement {
    Allow(RuleAttributes),
    Deny(RuleAttributes),
}

impl RuleElement {
    /// The rule that the element represents, or `None` if the rule is left out.
    pub(super) fn into_rule(self) -> Result<Option<Rule>> {
        match self {
            RuleElement::Allow(RuleAttributes {
                group: Some(_),
                user: Some(_),
                ..
            })
            | RuleElement::Deny(RuleAttributes {
                group: Some(_),
                user: Some(_),
                ..
            }) => Err(Error::msg(format!(
                "`group` cannot be combined with `user` in the same rule: {self:?}"
            ))),
            RuleElement::Allow(RuleAttributes {
                own: Some(_),
                own_prefix: Some(_),
                ..
            })
            | RuleElement::Deny(RuleAttributes {
                own: Some(_),
                own_prefix: Some(_),
                ..
            }) => Err(Error::msg(format!(
                "`own_prefix` cannot be combined with `own` in the same rule: {self:?}"
            ))),
            RuleElement::Allow(RuleAttributes {
                send_destination: Some(_),
                send_destination_prefix: Some(_),
                ..
            })
            | RuleElement::Deny(RuleAttributes {
                send_destination: Some(_),
                send_destination_prefix: Some(_),
                ..
            }) => Err(Error::msg(format!(
                "`send_destination_prefix` cannot be combined with `send_destination` in the same rule: {self:?}"
            ))),
            RuleElement::Allow(attrs) => Ok(attrs.into_operation()?.map(|operation| Rule {
                access: Access::Allow,
                operation,
            })),
            RuleElement::Deny(RuleAttributes {
                eavesdrop: Some(true),
                ..
            }) => {
                // Such a rule only concerns eavesdropping, which the bus does not do.
                Ok(None)
            }
            RuleElement::Deny(attrs) => Ok(attrs.into_operation()?.map(|operation| Rule {
                access: Access::Deny,
                operation,
            })),
        }
    }
}

impl RuleAttributes {
    /// The operation that the attributes represent, or `None` if the rule is left out.
    fn into_operation(self) -> Result<Option<Operation>> {
        let has_connect = self.group.is_some() || self.user.is_some();
        let has_own = self.own.is_some() || self.own_prefix.is_some();
        // The `*_requested_reply` attributes make a send or receive rule, but are ignored
        // otherwise: they only concern replies, which the policy of the bus does not apply to.
        let has_send = self.send_broadcast.is_some()
            || self.send_destination.is_some()
            || self.send_destination_prefix.is_some()
            || self.send_error.is_some()
            || self.send_interface.is_some()
            || self.send_member.is_some()
            || self.send_path.is_some()
            || self.send_requested_reply.is_some()
            || self.send_type.is_some();
        let has_receive = self.receive_error.is_some()
            || self.receive_interface.is_some()
            || self.receive_member.is_some()
            || self.receive_path.is_some()
            || self.receive_sender.is_some()
            || self.receive_requested_reply.is_some()
            || self.receive_type.is_some();

        let operations_count: i8 = vec![has_connect, has_own, has_receive, has_send]
            .into_iter()
            .map(i8::from)
            .sum();

        if operations_count > 1 {
            return Err(Error::msg(format!("do not mix rule attributes for connect, own, receive, and/or send attributes in the same rule: {self:?}")));
        }

        if has_connect {
            Ok(Some(Operation::Connect(self.into_connect())))
        } else if has_own {
            Ok(Some(Operation::Own(self.into_own())))
        } else if has_receive {
            Ok(Some(Operation::Receive(self.into_receive())))
        } else if has_send {
            Ok(Some(Operation::Send(self.into_send())))
        } else if self.eavesdrop.is_some() {
            // `eavesdrop` is ignored, so a rule that has nothing else is a receive rule for every
            // message: `<allow eavesdrop="true"/>` is how the stock session.conf lets everyone
            // receive everything.
            Ok(Some(Operation::Receive(self.into_receive())))
        } else {
            Err(Error::msg(format!("rule must specify supported attributes for connect, own, receive, or send operations: {self:?}")))
        }
    }

    fn into_connect(self) -> ConnectOperation {
        ConnectOperation {
            group: self.group,
            user: self.user,
        }
    }

    fn into_own(self) -> NameOwnership {
        let own = match self {
            RuleAttributes {
                own: Some(some),
                own_prefix: None,
                ..
            } if some == "*" => Some(Name::Any),
            RuleAttributes {
                own: Some(some),
                own_prefix: None,
                ..
            } => Some(Name::Exact(some)),
            RuleAttributes {
                own: None,
                own_prefix: Some(some),
                ..
            } => Some(Name::Prefix(some)),
            _ => None,
        };
        NameOwnership { own }
    }

    fn into_receive(self) -> ReceiveOperation {
        let sender = self.receive_sender.map(|sender| match sender.as_str() {
            "*" => Name::Any,
            _ => Name::Exact(sender),
        });
        ReceiveOperation {
            sender,
            message: MessageMatch {
                r#type: self.receive_type,
                error: self.receive_error,
                path: self.receive_path,
                interface: self.receive_interface,
                member: self.receive_member,
                min_fds: self.min_fds,
                max_fds: self.max_fds,
            },
        }
    }

    fn into_send(self) -> SendOperation {
        let destination = match self {
            RuleAttributes {
                send_destination: Some(some),
                send_destination_prefix: None,
                ..
            } if some == "*" => Some(Name::Any),
            RuleAttributes {
                send_destination: Some(some),
                send_destination_prefix: None,
                ..
            } => Some(Name::Exact(some)),
            RuleAttributes {
                send_destination: None,
                send_destination_prefix: Some(some),
                ..
            } => Some(Name::Prefix(some)),
            _ => None,
        };
        SendOperation {
            destination,
            broadcast: self.send_broadcast,
            message: MessageMatch {
                r#type: self.send_type,
                error: self.send_error,
                path: self.send_path,
                interface: self.send_interface,
                member: self.send_member,
                min_fds: self.min_fds,
                max_fds: self.max_fds,
            },
        }
    }
}

/// The rules of `elements`, without those that are left out.
fn rules_of(elements: Vec<RuleElement>) -> Result<Vec<Rule>> {
    elements
        .into_iter()
        .filter_map(|element| element.into_rule().transpose())
        .collect()
}

/// The canonical path and the text of the file at `file_path`, which an `<include>` names, or
/// `None`, with a warning, if it is one of `ancestors`, the files that are being read on the way to
/// the `<include>`.
fn read_include(file_path: &Path, ancestors: &[PathBuf]) -> io::Result<Option<(PathBuf, String)>> {
    let file_path = file_path.canonicalize()?;
    if ancestors.contains(&file_path) {
        warn!(
            "ignoring '<include>{}</include>': the file is being read already, so including it \
             again would never end",
            file_path.display()
        );

        return Ok(None);
    }
    // The file may go away once its path is resolved, so this may find it missing as well.
    let text = read_to_string(&file_path)?;

    Ok(Some((file_path, text)))
}

/// Whether `error`, that of a file or a directory that fails to be read, says that it is missing,
/// as dbus-broker has it: that it isn't there, or a directory on its path isn't, or that a file is
/// where a directory should be.
fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn resolve_include_path(base_path: impl AsRef<Path>, include_path: impl AsRef<Path>) -> PathBuf {
    let p = include_path.as_ref();
    if p.is_absolute() {
        return p.to_path_buf();
    }

    base_path.as_ref().join(p)
}

#[cfg(test)]
mod tests;
