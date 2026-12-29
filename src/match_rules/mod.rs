//! The match rules of the clients. They tell which messages each client wants to have.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use zbus::{
    fdo::{Error, Result},
    MatchRule, OwnedMatchRule, Type,
};

use crate::name_registry::NameRegistry;

mod facts;
pub use facts::Facts;

/// A collection of match rules.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Type)]
pub struct MatchRules(HashSet<OwnedMatchRule>);

impl MatchRules {
    /// The rules that `rules` spell out.
    ///
    /// # Errors
    ///
    /// Same as [`MatchRules::add`].
    pub fn new(rules: &[&str]) -> Result<Self> {
        let mut match_rules = Self::default();
        for rule in rules {
            match_rules.add(rule)?;
        }

        Ok(match_rules)
    }

    /// Whether any of the rules matches the message of `facts`. `names` tells the owners of the
    /// well-known names.
    pub fn matches(&self, facts: &Facts<'_>, names: &NameRegistry) -> bool {
        self.0.iter().any(|rule| facts.satisfy(rule, names))
    }

    /// Add the rule that `rule` spells out.
    ///
    /// Whether the rule was not among the rules already: a rule that is there is not added twice.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule.
    pub fn add(&mut self, rule: &str) -> Result<bool> {
        Ok(self.0.insert(parse(rule)?))
    }

    /// Remove the rule that `rule` spells out.
    ///
    /// # Errors
    ///
    /// Fails if `rule` spells out no valid rule, or one that is not among the rules.
    pub fn remove(&mut self, rule: &str) -> Result<()> {
        if !self.0.remove(&parse(rule)?) {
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
        self.0.iter()
    }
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
