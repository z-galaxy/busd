//! The match rules of the clients. They tell which messages each client wants to have.

use std::collections::{hash_map::Entry, HashMap};

use zbus::{
    fdo::{Error, Result},
    MatchRule, OwnedMatchRule,
};

use crate::{
    fdo,
    name_registry::NameRegistry,
    user::{Charge, Resources, User},
};

mod facts;
pub use facts::Facts;

/// The match rules of a client.
///
/// Each is charged to the user of the client for as long as the client has it.
#[derive(Debug, Default)]
pub struct MatchRules(HashMap<OwnedMatchRule, Charge>);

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
    pub(crate) fn taken_over(rules: Vec<OwnedMatchRule>, user: &User) -> Self {
        let rules = rules
            .into_iter()
            .map(|rule| (rule, user.charge_taken_over(user.uid(), Self::RESOURCES)));

        Self(rules.collect())
    }

    /// Whether any of the rules matches the message of `facts`. `names` tells the owners of the
    /// well-known names.
    pub fn matches(&self, facts: &Facts<'_>, names: &NameRegistry) -> bool {
        self.0.keys().any(|rule| facts.satisfy(rule, names))
    }

    /// Add the rule that `rule` spells out, and charge it to `user`, the user of the client.
    ///
    /// `true` means that the client has one more rule now. A rule that it has already is not added
    /// twice, and is not charged again.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule. Fails as well if the client does not have the rule
    /// yet, and the bus can keep no more rules, or no more bytes, for `user`.
    pub fn add(&mut self, rule: &str, user: &User) -> Result<bool> {
        let Entry::Vacant(entry) = self.0.entry(parse(rule)?) else {
            return Ok(false);
        };
        let charge = user
            .charge(user, Self::RESOURCES)
            .ok_or_else(fdo::quota_exceeded)?;
        entry.insert(charge);

        Ok(true)
    }

    /// Remove the rule that `rule` spells out.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule, or one that is not among the rules.
    pub fn remove(&mut self, rule: &str) -> Result<()> {
        if self.0.remove(&parse(rule)?).is_none() {
            return Err(Error::MatchRuleNotFound("No such match rule".to_string()));
        }

        Ok(())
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

    /// The rules, for [`MatchRules::taken_over`].
    #[cfg(target_os = "linux")]
    pub(crate) fn into_hand_over(self) -> Vec<OwnedMatchRule> {
        self.0.into_keys().collect()
    }

    /// What the bus keeps for each rule: the rule itself, and about as much memory as this.
    const RESOURCES: Resources = Resources {
        num_bytes: 1024,
        num_match_rules: 1,
        ..Resources::NONE
    };
}

/// The rule that `rule` spells out.
fn parse(rule: &str) -> Result<OwnedMatchRule> {
    if rule.len() > MAX_LEN {
        return Err(Error::MatchRuleInvalid(format!(
            "A match rule can't be longer than {MAX_LEN} bytes"
        )));
    }

    let rule = MatchRule::try_from(rule).map_err(|e| Error::MatchRuleInvalid(e.to_string()))?;

    // The parsed rule has room for many more arguments than it has, which takes 4 KiB. A copy of it
    // has room for its own arguments alone.
    Ok(rule.to_owned().into())
}

/// How many bytes long a rule can be. The reference implementation of D-Bus and dbus-broker have
/// the same limit.
const MAX_LEN: usize = 1024;

#[cfg(test)]
mod tests;
