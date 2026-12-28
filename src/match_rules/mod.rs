//! The match rules of the clients. They tell which messages each client wants to have.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use zbus::{OwnedMatchRule, Type};

use crate::name_registry::NameRegistry;

mod facts;
pub use facts::Facts;

/// A collection of match rules.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Type)]
pub struct MatchRules(HashSet<OwnedMatchRule>);

impl MatchRules {
    /// Whether any of the rules matches the message of `facts`. `names` tells the owners of the
    /// well-known names.
    pub fn matches(&self, facts: &Facts<'_>, names: &NameRegistry) -> bool {
        self.0.iter().any(|rule| facts.satisfy(rule, names))
    }

    /// Add `rule`.
    ///
    /// Whether the rule was not among the rules already: a rule that is there is not added twice.
    pub fn add(&mut self, rule: OwnedMatchRule) -> bool {
        self.0.insert(rule)
    }

    /// Remove the first rule that matches.
    pub fn remove(&mut self, rule: OwnedMatchRule) -> zbus::fdo::Result<()> {
        if !self.0.remove(&rule) {
            return Err(zbus::fdo::Error::MatchRuleNotFound(
                "No such match rule".to_string(),
            ));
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

#[cfg(test)]
mod tests;
