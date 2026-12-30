//! The match rules of the clients. They tell which messages each client wants to have.

use std::collections::{hash_map::Entry, HashMap};

use zbus::{
    fdo::{Error, Result},
    message::Header,
    names::BusName,
    MatchRule, Message, OwnedMatchRule,
};

use crate::{
    name_registry::NameRegistry,
    user::{Charge, Resources, User},
};

/// The match rules of a client.
///
/// A client that adds a rule several times has it until it removes the rule as many times. Each
/// rule is charged to the user of the client once, for as long as the client has it.
#[derive(Debug, Default)]
pub struct MatchRules(HashMap<OwnedMatchRule, Added>);

impl MatchRules {
    /// The rules that `rules` spell out, of a client of `user`.
    ///
    /// # Errors
    ///
    /// Same as [`MatchRules::add`].
    pub fn new(rules: &[&str], user: &User) -> Result<Self> {
        let mut match_rules = Self::default();
        for rule in rules {
            match_rules.add(rule, user)?;
        }

        Ok(match_rules)
    }

    /// The rules of a client of `user` that another instance of the bus handed over as `rules`.
    /// They are charged to `user` whatever its quota.
    ///
    /// `rules` are those of [`MatchRules::into_hand_over`].
    #[cfg(target_os = "linux")]
    pub(crate) fn taken_over(rules: Vec<(OwnedMatchRule, u64)>, user: &User) -> Self {
        let rules = rules.into_iter().map(|(rule, times)| {
            let added = Added {
                times,
                _charge: user.charge_taken_over(user.uid(), Self::RESOURCES),
            };

            (rule, added)
        });

        Self(rules.collect())
    }

    /// Whether any of the rules matches `msg`, whose header is `header`. `names` tells the owners
    /// of the well-known names.
    pub fn matches(&self, msg: &Message, header: &Header<'_>, names: &NameRegistry) -> bool {
        self.0
            .keys()
            .any(|rule| matches!(rule.matches(msg), Ok(true)) && match_owners(rule, header, names))
    }

    /// Add the rule that `rule` spells out, and charge it to `user`, the user of the client.
    ///
    /// `true` means that the client has one more distinct rule now. A rule that it has already only
    /// counts one more time, and is not charged again.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule. Fails as well if the client does not have the rule
    /// yet, and the bus can keep no more rules, or no more bytes, for `user`.
    pub fn add(&mut self, rule: &str, user: &User) -> Result<bool> {
        match self.0.entry(parse(rule)?) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().times += 1;

                Ok(false)
            }
            Entry::Vacant(entry) => {
                entry.insert(Added {
                    times: 1,
                    _charge: user.charge(user, Self::RESOURCES)?,
                });

                Ok(true)
            }
        }
    }

    /// Remove the rule that `rule` spells out, once.
    ///
    /// `true` means that the client does not have the rule any more.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule, or one that is not among the rules.
    pub fn remove(&mut self, rule: &str) -> Result<bool> {
        let Entry::Occupied(mut entry) = self.0.entry(parse(rule)?) else {
            return Err(Error::MatchRuleNotFound("No such match rule".to_string()));
        };
        let added = entry.get_mut();
        added.times -= 1;
        let is_gone = added.times == 0;
        if is_gone {
            entry.remove();
            // The user of the client only pays for the rules that are left. So the room of the
            // others goes with them.
            self.0.shrink_to(2 * self.0.len());
        }

        Ok(is_gone)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The number of rules.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The rules, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &OwnedMatchRule> {
        self.0.keys()
    }

    /// The rules, each with its [`Added::times`], for [`MatchRules::taken_over`].
    #[cfg(target_os = "linux")]
    pub(crate) fn into_hand_over(self) -> Vec<(OwnedMatchRule, u64)> {
        self.0
            .into_iter()
            .map(|(rule, added)| (rule, added.times))
            .collect()
    }

    /// What the bus keeps for each rule: the rule itself, and about as much memory as this.
    const RESOURCES: Resources = Resources {
        num_bytes: 1024,
        num_match_rules: 1,
        ..Resources::NONE
    };
}

/// What the bus has of a rule that a client added.
#[derive(Debug)]
struct Added {
    /// The number of times that the client added the rule, minus the number of times that it
    /// removed it.
    times: u64,
    /// The charge for the rule. It counts for as long as the client has the rule.
    _charge: Charge,
}

/// Whether a message passes the checks of `rule` that depend on who owns a well-known name. The
/// header of the message is `header`, and `names` tells the owners.
///
/// [`MatchRule::matches`] knows no owners, so it takes each well-known name as one that matches.
/// That leaves two checks:
///
/// * If the rule asks for a sender by a well-known name, the message has to come from the owner of
///   that name.
/// * If the rule asks for a destination and the message goes to a well-known name, that destination
///   has to own the name.
fn match_owners(rule: &MatchRule<'_>, header: &Header<'_>, names: &NameRegistry) -> bool {
    let is_from_sender = match rule.sender() {
        // No message comes from a name that has no owner.
        Some(BusName::WellKnown(name)) => names
            .lookup(name)
            .is_some_and(|owner| header.sender() == Some(owner)),
        _ => true,
    };
    let is_for_destination = match (rule.destination(), header.destination()) {
        (Some(destination), Some(BusName::WellKnown(name))) => {
            names.lookup(name).is_some_and(|owner| owner == destination)
        }
        _ => true,
    };

    is_from_sender && is_for_destination
}

/// The rule that `rule` spells out.
fn parse(rule: &str) -> Result<OwnedMatchRule> {
    if rule.len() > MAX_LEN {
        return Err(Error::MatchRuleInvalid(format!(
            "A match rule can't be longer than {MAX_LEN} bytes"
        )));
    }

    rule.parse()
        .map_err(|e: zbus::Error| Error::MatchRuleInvalid(e.to_string()))
}

/// How many bytes long a rule can be. The reference implementation of D-Bus and dbus-broker have
/// the same limit.
const MAX_LEN: usize = 1024;

#[cfg(test)]
mod tests;
