use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    mem,
};
use zbus::{
    fdo::{ReleaseNameReply, RequestNameFlags, RequestNameReply, Result},
    names::{
        BusName, OwnedBusName, OwnedUniqueName, OwnedWellKnownName, UniqueName, WellKnownName,
    },
};

use crate::{
    capacity, fdo,
    user::{Charge, Resources, User},
};

#[derive(Debug)]
pub struct NameRegistry {
    /// The names that have an owner.
    ///
    /// A B-tree frees memory as names go, and never moves all of its entries at once. A
    /// [`HashMap`] keeps its memory, and moves all of its entries to grow.
    names: BTreeMap<OwnedWellKnownName, NameEntry>,
    /// The current and peak name counts of each owner, kept up to date as names change owners, so
    /// that neither takes a pass over the names. An entry stays after its owner released its last
    /// name, to preserve the peak: `release_all` removes it, when the peer disconnects or becomes
    /// a monitor.
    owned: HashMap<OwnedUniqueName, Owned>,
    /// The well-known names that each peer owns or queues for, by its unique name: what the policy
    /// knows the peer by. A peer without any has no entry. It is kept up to date as names change
    /// hands, so that telling the names of a peer takes no pass over the names.
    ///
    /// If the bus checks a call or a signal against the policy, it looks up the names of both
    /// parties here. Foldhash takes a fraction of the time of the SipHash of the standard library.
    names_of: HashMap<OwnedUniqueName, BTreeSet<OwnedWellKnownName>, foldhash::fast::RandomState>,
    /// The most names that had an owner at a time.
    peak_names: usize,
    /// The most names that one owner had at a time.
    peak_names_per_owner: usize,
}

/// A registry without names, but for the one that the bus itself has: its unique name and its
/// well-known name are both `org.freedesktop.DBus`, which it has without asking for it, so that
/// name is in `names_of` and not in `names`.
impl Default for NameRegistry {
    fn default() -> Self {
        let bus = UniqueName::from_static_str_unchecked(fdo::BUS_NAME).into();
        let name = WellKnownName::from_static_str_unchecked(fdo::BUS_NAME).into();

        Self {
            names: BTreeMap::new(),
            owned: HashMap::new(),
            names_of: HashMap::from_iter([(bus, BTreeSet::from([name]))]),
            peak_names: 0,
            peak_names_per_owner: 0,
        }
    }
}

#[derive(Debug)]
pub struct NameEntry {
    owner: NameOwner,
    waiting_list: VecDeque<NameOwner>,
}

impl NameEntry {
    pub fn owner(&self) -> &NameOwner {
        &self.owner
    }

    pub fn waiting_list(&self) -> impl Iterator<Item = &NameOwner> {
        self.waiting_list.iter()
    }

    /// Take the client at `index` in the queue for the name out of the queue.
    ///
    /// The queue gives the room back that it no longer needs.
    fn take_waiting(&mut self, index: usize) -> Option<NameOwner> {
        let client = self.waiting_list.remove(index)?;
        let capacity = capacity::shrunk(self.waiting_list.capacity(), self.waiting_list.len());
        if let Some(capacity) = capacity {
            self.waiting_list.shrink_to(capacity);
        }

        Some(client)
    }
}

/// A client that owns a name, or that queues for it.
#[derive(Debug)]
pub struct NameOwner {
    unique_name: OwnedUniqueName,
    allow_replacement: bool,
    do_not_queue: bool,
    /// The charge for this. It counts for as long as the client owns or queues for the name.
    _charge: Charge,
}

impl NameOwner {
    /// What the bus keeps of the client `unique_name` of `user` that asks for a name with `flags`.
    ///
    /// # Errors
    ///
    /// Fails if the bus keeps as much for `user` as it may.
    fn new(unique_name: OwnedUniqueName, flags: RequestNameFlags, user: &User) -> Result<Self> {
        let mut owner = Self {
            unique_name,
            allow_replacement: false,
            do_not_queue: false,
            _charge: user.charge(user, Self::RESOURCES)?,
        };
        owner.set_flags(flags);

        Ok(owner)
    }

    /// What the bus keeps of the client `unique_name` of `user` that owns or queues for a name, as
    /// another instance of the bus handed it over. It is charged to `user` whatever its quota.
    #[cfg(target_os = "linux")]
    pub(crate) fn taken_over(
        unique_name: OwnedUniqueName,
        allow_replacement: bool,
        do_not_queue: bool,
        user: &User,
    ) -> Self {
        Self {
            unique_name,
            allow_replacement,
            do_not_queue,
            _charge: user.charge_taken_over(user.uid(), Self::RESOURCES),
        }
    }

    /// Go by `flags`, those of the latest request of the client for the name.
    fn set_flags(&mut self, flags: RequestNameFlags) {
        self.allow_replacement = flags.contains(RequestNameFlags::ALLOW_REPLACEMENT);
        self.do_not_queue = flags.contains(RequestNameFlags::DO_NOT_QUEUE);
    }

    pub fn unique_name(&self) -> &OwnedUniqueName {
        &self.unique_name
    }

    /// Whether the owner lets another take the name over from it.
    pub fn allow_replacement(&self) -> bool {
        self.allow_replacement
    }

    /// Whether the owner doesn't queue for the name once another takes it over from it.
    pub fn do_not_queue(&self) -> bool {
        self.do_not_queue
    }

    /// What the bus keeps for each name that a client owns or queues for: an object, and about as
    /// much memory as this.
    const RESOURCES: Resources = Resources {
        num_bytes: 1024,
        num_objects: 1,
        ..Resources::NONE
    };
}

/// The names of one owner.
#[derive(Clone, Copy, Debug, Default)]
pub struct Owned {
    /// How many names the owner has.
    pub now: usize,
    /// The most names that the owner had at a time.
    pub peak: usize,
}

impl NameRegistry {
    /// Give `name` to the client `unique_name` of `user`, or have the client queue for it, as
    /// `flags` ask for.
    ///
    /// Returns the reply to the client, and the change of the owner of the name, if it changed.
    ///
    /// # Errors
    ///
    /// Fails if the bus keeps as much for `user` as it may. Nothing changes then.
    pub fn request_name(
        &mut self,
        name: WellKnownName<'_>,
        unique_name: UniqueName<'_>,
        flags: RequestNameFlags,
        user: &User,
    ) -> Result<(RequestNameReply, Option<NameOwnerChanged>)> {
        let unique_name = OwnedUniqueName::from(unique_name);
        let Some(entry) = self.names.get_mut(name.as_str()) else {
            let name = OwnedWellKnownName::from(name);
            let entry = NameEntry {
                owner: NameOwner::new(unique_name.clone(), flags, user)?,
                waiting_list: VecDeque::new(),
            };
            self.names.insert(name.clone(), entry);
            self.note_gained(&unique_name);
            self.add_name_of(&unique_name, &name);
            let change = NameOwnerChanged::well_known(name, None, Some(unique_name));

            return Ok((RequestNameReply::PrimaryOwner, Some(change)));
        };
        if entry.owner.unique_name == unique_name {
            entry.owner.set_flags(flags);

            return Ok((RequestNameReply::AlreadyOwner, None));
        }

        // A peer is in the queue once, however many times it asks: a second entry would outlast the
        // release of the first, and get the name for a peer that let go of it, or that is gone.
        let queued = entry
            .waiting_list
            .iter()
            .position(|waiting| waiting.unique_name == unique_name);
        if flags.contains(RequestNameFlags::REPLACE_EXISTING) && entry.owner.allow_replacement {
            // The peer has the name from now on, so it queues for it no more: left in the queue, it
            // would get the name again later, even once it is gone.
            let new_owner = match queued.and_then(|i| entry.take_waiting(i)) {
                Some(mut queued) => {
                    queued.set_flags(flags);

                    queued
                }
                None => NameOwner::new(unique_name.clone(), flags, user)?,
            };
            let replaced = mem::replace(&mut entry.owner, new_owner);
            let old_owner = replaced.unique_name.clone();
            // The one that it took the name from is first in line to get it back, unless it asked
            // not to queue.
            if replaced.do_not_queue {
                self.remove_name_of(&old_owner, &name);
            } else {
                entry.waiting_list.push_front(replaced);
            }
            self.note_lost(&old_owner);
            self.note_gained(&unique_name);
            self.add_name_of(&unique_name, &name);
            let change =
                NameOwnerChanged::well_known(name.into(), Some(old_owner), Some(unique_name));

            Ok((RequestNameReply::PrimaryOwner, Some(change)))
        } else if !flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
            match queued {
                Some(i) => entry.waiting_list[i].set_flags(flags),
                None => {
                    let waiting = NameOwner::new(unique_name.clone(), flags, user)?;
                    entry.waiting_list.push_back(waiting);
                }
            }
            self.add_name_of(&unique_name, &name);

            Ok((RequestNameReply::InQueue, None))
        } else {
            // The peer doesn't want to wait for the name any more, if it did before.
            if let Some(i) = queued {
                entry.take_waiting(i);
                self.remove_name_of(&unique_name, &name);
            }

            Ok((RequestNameReply::Exists, None))
        }
    }

    pub fn release_name(
        &mut self,
        name: WellKnownName<'_>,
        owner: UniqueName<'_>,
    ) -> (ReleaseNameReply, Option<NameOwnerChanged>) {
        match self.names.get_mut(name.as_str()) {
            Some(entry) => {
                if *entry.owner.unique_name == owner {
                    let owner = entry.owner.unique_name.clone();
                    let new_owner_name = match entry.take_waiting(0) {
                        Some(next) => {
                            entry.owner = next;

                            Some(entry.owner.unique_name.clone())
                        }
                        None => {
                            self.names.remove(name.as_str());

                            None
                        }
                    };
                    // The loss first: the name may pass on to the one that lets go of it, which
                    // queued for it too, and it has the name once, not twice.
                    self.note_lost(&owner);
                    if let Some(new_owner) = &new_owner_name {
                        self.note_gained(new_owner);
                    }
                    // The one that the name passes on to queued for it, so it has the name already.
                    self.remove_name_of(&owner, &name);

                    (
                        ReleaseNameReply::Released,
                        Some(NameOwnerChanged::well_known(
                            name.into(),
                            Some(owner),
                            new_owner_name,
                        )),
                    )
                } else {
                    for (i, waiting) in entry.waiting_list.iter().enumerate() {
                        if *waiting.unique_name == owner {
                            entry.take_waiting(i);
                            self.remove_name_of(&owner, &name);

                            return (ReleaseNameReply::Released, None);
                        }
                    }

                    (ReleaseNameReply::NonExistent, None)
                }
            }
            None => (ReleaseNameReply::NonExistent, None),
        }
    }

    /// Release all of the names that `owner` owns or queues for, and return those that changed
    /// owners.
    ///
    /// This also forgets the most names that `owner` had at a time.
    pub fn release_all(&mut self, owner: UniqueName<'_>) -> Vec<NameOwnerChanged> {
        let changes = self.release_some(&owner, usize::MAX);
        self.owned.remove(owner.as_str());

        changes
    }

    /// Release up to `max_names` names that `owner` owns or queues for, and return those that
    /// changed owners.
    ///
    /// The registry still tells the most names that `owner` had at a time, even once none are left.
    /// [`NameRegistry::release_all`] has it forget that.
    pub fn release_some(
        &mut self,
        owner: &UniqueName<'_>,
        max_names: usize,
    ) -> Vec<NameOwnerChanged> {
        // The names are cloned because releasing them changes the set.
        let names: Vec<_> = self
            .names_of(owner.as_str())
            .iter()
            .take(max_names)
            .cloned()
            .collect();

        names
            .into_iter()
            .filter_map(|name| self.release_name(name.into_inner(), owner.clone()).1)
            .collect()
    }

    /// The well-known names that `peer` owns or queues for: what the policy knows it by.
    pub fn names_of(&self, peer: &str) -> &BTreeSet<OwnedWellKnownName> {
        static NONE: BTreeSet<OwnedWellKnownName> = BTreeSet::new();

        self.names_of.get(peer).unwrap_or(&NONE)
    }

    /// The unique name of the owner of `name`, if it has one.
    pub fn lookup(&self, name: &WellKnownName<'_>) -> Option<&OwnedUniqueName> {
        self.names.get(name.as_str()).map(|e| &e.owner.unique_name)
    }

    pub fn all_names(&self) -> &BTreeMap<OwnedWellKnownName, NameEntry> {
        &self.names
    }

    /// Give `name` to the first of `owners`, with the others queuing for it, in that order.
    ///
    /// That is how another instance of the bus had them when it handed over, but for those that
    /// went since. If none of them are left, nobody has the name.
    pub fn insert(
        &mut self,
        name: OwnedWellKnownName,
        owners: impl IntoIterator<Item = NameOwner>,
    ) {
        let mut owners = owners.into_iter();
        let Some(owner) = owners.next() else {
            return;
        };
        let owner_name = owner.unique_name.clone();
        self.add_name_of(&owner_name, &name);
        // From a `Vec`, `collect` would take over the whole allocation, even if nobody is left.
        let mut waiting_list = VecDeque::new();
        for waiting in owners {
            self.add_name_of(&waiting.unique_name, &name);
            waiting_list.push_back(waiting);
        }
        let entry = NameEntry {
            owner,
            waiting_list,
        };
        self.names.insert(name, entry);
        self.note_gained(&owner_name);
    }

    /// The most names that had an owner at a time.
    pub fn peak_names(&self) -> usize {
        self.peak_names
    }

    /// The most names that one owner had at a time.
    pub fn peak_names_per_owner(&self) -> usize {
        self.peak_names_per_owner
    }

    /// How many names `owner` has, and the most that it had at a time.
    pub fn owned_by(&self, owner: &str) -> Owned {
        self.owned.get(owner).copied().unwrap_or_default()
    }

    pub fn waiting_list(
        &self,
        name: WellKnownName<'_>,
    ) -> Option<impl Iterator<Item = &NameOwner>> {
        self.names.get(name.as_str()).map(|e| e.waiting_list.iter())
    }

    /// Note that `owner` gained a name that it did not have, for the peaks.
    fn note_gained(&mut self, owner: &OwnedUniqueName) {
        let owned = self.owned.entry(owner.clone()).or_default();
        owned.now += 1;
        owned.peak = owned.peak.max(owned.now);
        self.peak_names_per_owner = self.peak_names_per_owner.max(owned.now);
        self.peak_names = self.peak_names.max(self.names.len());
    }

    /// Note that `owner` lost a name that it had.
    fn note_lost(&mut self, owner: &OwnedUniqueName) {
        if let Some(owned) = self.owned.get_mut(owner) {
            owned.now = owned.now.saturating_sub(1);
        }
    }

    /// Note that `peer` owns or queues for `name`.
    ///
    /// The entry of the bus itself is left as [`NameRegistry::default`] made it: the bus has its
    /// name without it being in `names`, and asks for no other.
    fn add_name_of(&mut self, peer: &UniqueName<'_>, name: &WellKnownName<'_>) {
        if peer == fdo::BUS_NAME {
            return;
        }
        let names = self.names_of.entry(peer.to_owned().into()).or_default();
        names.insert(name.to_owned().into());
    }

    /// Note that `peer` neither owns nor queues for `name` any more.
    fn remove_name_of(&mut self, peer: &UniqueName<'_>, name: &WellKnownName<'_>) {
        let Some(names) = self.names_of.get_mut(peer.as_str()) else {
            return;
        };
        names.remove(name.as_str());
        if names.is_empty() {
            self.names_of.remove(peer.as_str());
        }
    }
}

/// A change of a name's owner, which the bus signals.
///
/// The bus sends `NameOwnerChanged` to all, `NameLost` to the old owner, if any, and
/// `NameAcquired` to the new owner, if any.
#[derive(Debug)]
pub struct NameOwnerChanged {
    name: OwnedBusName,
    old_owner: Option<OwnedUniqueName>,
    new_owner: Option<OwnedUniqueName>,
}

impl NameOwnerChanged {
    /// A change of a well-known name's owner. `old_owner` is `None` if the name had no owner
    /// before, and `new_owner` is `None` if it has none after.
    pub fn well_known(
        name: OwnedWellKnownName,
        old_owner: Option<OwnedUniqueName>,
        new_owner: Option<OwnedUniqueName>,
    ) -> Self {
        Self {
            name: BusName::from(name.into_inner()).into(),
            old_owner,
            new_owner,
        }
    }

    /// The change that a client makes when it appears on the bus: its unique name gets its owner,
    /// the client itself.
    pub fn appeared(unique_name: OwnedUniqueName) -> Self {
        Self {
            name: BusName::from(unique_name.clone()).into(),
            old_owner: None,
            new_owner: Some(unique_name),
        }
    }

    /// The change that a client makes when it leaves the bus or becomes a monitor: its unique name
    /// loses its owner.
    pub fn vanished(unique_name: OwnedUniqueName) -> Self {
        Self {
            name: BusName::from(unique_name.clone()).into(),
            old_owner: Some(unique_name),
            new_owner: None,
        }
    }

    /// The name whose owner changed.
    pub fn name(&self) -> &OwnedBusName {
        &self.name
    }

    /// The owner of the name before the change, if it had one.
    pub fn old_owner(&self) -> Option<&OwnedUniqueName> {
        self.old_owner.as_ref()
    }

    /// The owner of the name after the change, if it has one.
    pub fn new_owner(&self) -> Option<&OwnedUniqueName> {
        self.new_owner.as_ref()
    }
}

#[cfg(test)]
mod tests;
