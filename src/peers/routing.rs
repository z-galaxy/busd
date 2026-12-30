use std::{
    collections::{BTreeMap, HashMap},
    rc::{Rc, Weak},
};

use zbus::names::{OwnedUniqueName, UniqueName};

use super::{pending_calls::PendingCalls, Reload};
#[cfg(target_os = "linux")]
use crate::peer::Client;
use crate::{
    connection::Connection,
    name_registry::NameRegistry,
    peer::{Monitor, Peer},
    policy::Policy,
};

/// What the bus routes messages by: its peers, its monitors, the owners of its names and the calls
/// that wait for replies.
#[derive(Debug, Default)]
pub struct Routing {
    /// The peers, by their unique names.
    pub(super) peers: PeersByName,
    /// The owners of the well-known names, and those that queue for them.
    pub(super) name_registry: NameRegistry,
    /// The monitors, by their unique names.
    pub(super) monitors: BTreeMap<OwnedUniqueName, Monitor>,
    /// The connections of the clients that are gone, until the bus is done writing to them: see
    /// [`Connection::is_done_writing`].
    pub(super) lingering: Vec<Weak<Connection>>,
    /// The calls that wait for replies, each of a peer to a peer.
    pub(super) pending_calls: PendingCalls,
    /// Whether the bus is handing over to its next instance, so that it pauses the clients that
    /// connect, and takes none of their messages.
    #[cfg(target_os = "linux")]
    pub(super) handing_over: bool,
    /// Whether the bus takes no more clients, as it is done pausing those that it hands over: see
    /// [`Peers::add`](super::Peers::add).
    #[cfg(target_os = "linux")]
    pub(super) sealed: bool,
    /// How many match rules the peers have, kept up to date by the methods that change them, so
    /// that counting them takes no pass over the peers.
    pub(super) match_rule_counts: MatchRuleCounts,
    /// The policy of the bus, which each peer gets its part of as it is added.
    pub(super) policy: Rc<Policy>,
    /// The closure for the next reload of `policy`. This is `None` until
    /// [`Peers::set_reload`](super::Peers::set_reload) installs one, and while a reload uses it,
    /// unless `set_reload` has already installed another one.
    pub(super) reload: Option<Reload>,
}

impl Routing {
    /// The peer `name`, or the error with which the bus answers a call about a peer that it
    /// doesn't have: `NameHasNoOwner`, "No such peer: {name}".
    pub fn peer(&self, name: &str) -> zbus::fdo::Result<&Peer> {
        self.peers.get(name).ok_or_else(|| no_such_peer(name))
    }

    /// The peer `name`, as a mutable reference, or the error that [`Routing::peer`] returns.
    pub fn peer_mut(&mut self, name: &str) -> zbus::fdo::Result<&mut Peer> {
        self.peers.get_mut(name).ok_or_else(|| no_such_peer(name))
    }

    /// Whether the bus has the peer `name`.
    pub fn has_peer(&self, name: &str) -> bool {
        self.peers.contains_key(name)
    }

    /// The unique names of the peers.
    pub fn peer_names(&self) -> impl Iterator<Item = &OwnedUniqueName> {
        self.peers.keys()
    }

    /// The owners of the well-known names, and those that queue for them.
    pub fn names(&self) -> &NameRegistry {
        &self.name_registry
    }

    /// The owners of the well-known names, and those that queue for them, as a mutable reference.
    pub fn names_mut(&mut self) -> &mut NameRegistry {
        &mut self.name_registry
    }

    /// Add the rule that `rule` spells out to the match rules of the peer `name`.
    pub fn add_match_rule(&mut self, name: &UniqueName<'_>, rule: &str) -> zbus::fdo::Result<()> {
        let peer = self.peer_mut(name.as_str())?;
        if peer.add_match_rule(rule)? {
            let rules = peer.client().match_rules().len();
            self.match_rule_counts.add(1, rules);
        }

        Ok(())
    }

    /// Remove the rule that `rule` spells out, once, from the match rules of the peer `name`.
    pub fn remove_match_rule(
        &mut self,
        name: &UniqueName<'_>,
        rule: &str,
    ) -> zbus::fdo::Result<()> {
        let peer = self.peer_mut(name.as_str())?;
        if peer.remove_match_rule(rule)? {
            self.match_rule_counts.total = self.match_rule_counts.total.saturating_sub(1);
        }

        Ok(())
    }

    /// The clients of the bus: its peers and its monitors.
    #[cfg(target_os = "linux")]
    pub(super) fn clients_mut(&mut self) -> impl Iterator<Item = &mut Client> {
        let peers = self.peers.values_mut().map(Peer::client_mut);

        peers.chain(self.monitors.values_mut().map(Monitor::client_mut))
    }

    /// Add `peer` under `name`, along with the match rules that it has already, and give it what
    /// the policy has for it.
    pub(super) fn insert_peer(&mut self, name: OwnedUniqueName, mut peer: Peer) {
        peer.set_policy(self.policy.for_peer(peer.uid(), peer.groups()));
        let rules = peer.client().match_rules().len();
        self.match_rule_counts.add(rules, rules);
        self.peers.insert(name, peer);
    }

    /// Remove the client `name`, a peer or a monitor, as it goes. Whether it was a peer.
    ///
    /// The bus still writes to the client what it queued before.
    ///
    /// The names of a peer and the records of its calls stay, and are the caller's to remove.
    pub(super) fn remove_client(&mut self, name: &OwnedUniqueName) -> bool {
        let peer = self.remove_peer(name);
        if let Some(peer) = &peer {
            self.linger(peer.client().connection());
        } else if let Some(monitor) = self.monitors.remove(name) {
            self.linger(monitor.client().connection());
        }

        peer.is_some()
    }

    /// Remove the peer `name`, along with its match rules.
    ///
    /// Its names and the records of its calls stay, and are the caller's to remove.
    pub(super) fn remove_peer(&mut self, name: &str) -> Option<Peer> {
        let peer = self.peers.remove(name)?;
        let rules = peer.client().match_rules().len();
        self.match_rule_counts.total = self.match_rule_counts.total.saturating_sub(rules);

        Some(peer)
    }

    /// Note `connection`, that of a client that is gone, unless the bus is done writing to it.
    fn linger(&mut self, connection: &Rc<Connection>) {
        // Even a weak reference to a closed connection keeps its memory.
        self.lingering
            .retain(|connection| connection.strong_count() > 0);
        if !connection.is_done_writing() {
            self.lingering.push(Rc::downgrade(connection));
        }
    }
}

/// The peers of the bus, by their unique names.
///
/// They are hashed, with foldhash, so that finding the peer that a message goes to takes one hash
/// of the name and one comparison with the name of the peer, rather than kept in a tree, which
/// would compare the name with the keys of each node on the way, every comparison through the
/// `:busd.` that the unique names of all clients start with.
pub(super) type PeersByName = HashMap<OwnedUniqueName, Peer, foldhash::fast::RandomState>;

/// How many match rules the peers have between them, and the most they had.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct MatchRuleCounts {
    /// The match rules that the peers have between them.
    pub(super) total: usize,
    /// The most that `total` has been.
    pub(super) peak_total: usize,
    /// The most match rules that one peer had at a time.
    pub(super) peak_per_peer: usize,
}

impl MatchRuleCounts {
    /// Note that a peer gained `gained` match rules, and has `rules` now.
    fn add(&mut self, gained: usize, rules: usize) {
        self.total += gained;
        self.peak_total = self.peak_total.max(self.total);
        self.peak_per_peer = self.peak_per_peer.max(rules);
    }
}

/// The error with which the bus answers a call about the peer `name`, if the bus doesn't have that
/// peer.
fn no_such_peer(name: &str) -> zbus::fdo::Error {
    zbus::fdo::Error::NameHasNoOwner(format!("No such peer: {name}"))
}
