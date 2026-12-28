//! The `org.freedesktop.DBus.Monitoring` interface.

use zbus::{
    fdo::{Error, Result},
    message::Header,
    names::MemberName,
    Message,
};

use super::{args, ensure_args, failed, name_change_signals, unknown_method, Answer, Driver};
use crate::{debug, match_rules::MatchRules, name_registry::NameOwnerChanged, peers::Peers};

impl Driver {
    /// Answer the call of `member` of the `org.freedesktop.DBus.Monitoring` interface, `call`,
    /// whose header is `header`.
    pub(super) fn answer_monitoring(
        &self,
        peers: &Peers,
        call: &Message,
        header: &Header<'_>,
        member: &MemberName<'_>,
    ) -> Result<Answer> {
        match member.as_str() {
            "BecomeMonitor" => peers.become_monitor(call, header),
            _ => Err(unknown_method(member)),
        }
    }
}

impl Peers {
    /// Answer `call`, the call of `BecomeMonitor` whose header is `header`.
    ///
    /// The call makes the peer that sent it a monitor of the messages that its match rules match,
    /// or of every message if it has none. Since it is no longer a peer, it lets go of its names,
    /// and of its unique name last. The reply comes before the signals of those names, because some
    /// clients, such as `busctl monitor`, get confused otherwise.
    ///
    /// Like dbus-broker, the bus treats an empty list as one empty match rule. That rule matches
    /// every message, and counts as one of the user's rules. The bus deserializes the match rules
    /// only if the peer may become a monitor.
    fn become_monitor(&self, call: &Message, header: &Header<'_>) -> Result<Answer> {
        let Some(owner) = header.sender().map(|sender| sender.to_owned()) else {
            return Err(Error::Failed("The call has no sender".to_string()));
        };
        let body = call.body();
        ensure_args::<(Vec<&str>, u32)>(&body)?;
        self.ensure_privileged(&owner)?;
        let (mut match_rules, _flags): (Vec<&str>, u32) = args(&body)?;
        let user = self.routing().peer(&owner)?.user().clone();
        if match_rules.is_empty() {
            match_rules.push("");
        }
        let match_rules = MatchRules::new(&match_rules, &user)?;
        if !self.make_monitor(&owner, match_rules) {
            return Err(Error::NameHasNoOwner(format!("No such peer: {owner}")));
        }
        debug!("{} became a monitor", owner);
        let reply = super::reply(header, &())?;
        // The names pass on to the peers that queue for them, as when their owner goes.
        let mut changes = self.routing_mut().names_mut().release_all(owner.clone());
        changes.push(NameOwnerChanged::vanished(owner.into()));

        Ok(Answer {
            before: Vec::new(),
            reply,
            after: name_change_signals(&changes).map_err(failed)?,
        })
    }
}
