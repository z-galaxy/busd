use std::{
    cell::RefCell,
    collections::HashMap,
    ops::{AddAssign, Index, SubAssign},
    rc::Rc,
};

/// The users of the bus, by uid, and what the bus keeps for each of them.
///
/// Like dbus-broker, the bus accounts what it keeps for its peers by user. So a uid can't have the
/// bus keep more by opening more connections.
///
/// A handle: cheap to clone, and all clones refer to the same accounts. Each [`Charge`] holds one,
/// to take its amounts off the account of its user when it is dropped.
#[derive(Clone, Debug)]
pub struct Users(Rc<RefCell<Accounts>>);

impl Users {
    /// No users yet. The bus may keep up to `max` for each of them.
    pub fn new(max: Resources) -> Self {
        Self(Rc::new(RefCell::new(Accounts {
            by_uid: HashMap::default(),
            max,
        })))
    }

    /// Let the bus keep up to `max` for each user, from now on.
    pub fn set_max(&self, max: Resources) {
        self.0.borrow_mut().max = max;
    }
}

/// What the bus keeps for a user, on behalf of the same user or of another one.
///
/// It counts against the maximum of the first user until the charge is dropped.
#[derive(Debug)]
pub struct Charge {
    users: Users,
    user: u32,
    actor: u32,
    amounts: Resources,
}

impl Charge {
    /// Charge `amounts` to the uid `user`, on behalf of the uid `actor`, unless `actor` already has
    /// as much of a resource of `user` as it may.
    ///
    /// This charges all of `amounts`, or nothing. The same rule applies to each resource that
    /// `amounts` has any of.
    ///
    /// A user may have the bus keep as much on its own behalf as it has left. As in dbus-broker,
    /// another user may only have it keep a share of that: once the amount is charged, `user` has
    /// to have `share * n` or more left. Here `share` is what the bus keeps for `user` on behalf of
    /// `actor`, and `n` is the number of users that the bus keeps anything for `user` on behalf of.
    /// Both count the new amount in. So `actor` has at most 1/(n + 1) of what no other user has of
    /// `user`: of what is left, and what `actor` has itself.
    pub fn new(users: &Users, user: u32, actor: u32, amounts: Resources) -> Option<Self> {
        let (charge, allowed) = Self::count(users, user, actor, amounts);

        // Dropping the charge takes its amounts off the account again.
        allowed.then_some(charge)
    }

    /// Charge `amounts` to the uid `user`, on behalf of the uid `actor`, for what another instance
    /// of the bus handed over, whatever `actor` has of the resources of `user` already.
    ///
    /// That instance kept all that it hands over at once, but it charged it in another order, and
    /// with other charges that went meanwhile. The share that [`Charge::new`] allows `actor`
    /// depends on those.
    #[cfg(target_os = "linux")]
    pub(crate) fn taken_over(users: &Users, user: u32, actor: u32, amounts: Resources) -> Self {
        let (charge, _allowed) = Self::count(users, user, actor, amounts);

        charge
    }

    /// The uid of the user that this is charged to.
    pub fn user(&self) -> u32 {
        self.user
    }

    /// Charge `amounts` to the uid `user`, on behalf of the uid `actor`, and tell whether `actor`
    /// may have them.
    fn count(users: &Users, user: u32, actor: u32, amounts: Resources) -> (Self, bool) {
        let allowed = users.0.borrow_mut().add(user, actor, amounts);
        let charge = Self {
            users: users.clone(),
            user,
            actor,
            amounts,
        };

        (charge, allowed)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.users
            .0
            .borrow_mut()
            .remove(self.user, self.actor, self.amounts);
    }
}

/// An amount of each [`Resource`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Resources {
    pub num_bytes: usize,
    pub num_fds: usize,
    pub num_match_rules: usize,
    pub num_objects: usize,
}

impl Resources {
    /// Nothing of any resource.
    pub const NONE: Self = Self {
        num_bytes: 0,
        num_fds: 0,
        num_match_rules: 0,
        num_objects: 0,
    };
    /// One object, and nothing else.
    pub const OBJECT: Self = Self {
        num_objects: 1,
        ..Self::NONE
    };
    /// How much the bus keeps for each user at most, by default. The amounts are those of
    /// dbus-broker.
    pub const MAX_PER_USER: Self = Self {
        num_bytes: 512 * 1024 * 1024,
        num_fds: 4096,
        num_match_rules: 16 * 1024,
        num_objects: 16 * 1024 * 1024,
    };

    /// This many bytes, and nothing else.
    pub const fn bytes(num_bytes: usize) -> Self {
        Self {
            num_bytes,
            ..Self::NONE
        }
    }
}

impl Index<Resource> for Resources {
    type Output = usize;

    fn index(&self, resource: Resource) -> &usize {
        let Self {
            num_bytes,
            num_fds,
            num_match_rules,
            num_objects,
        } = self;

        // The amounts are in the order of `Resource`. A `match` compiles to a jump table on x86-64.
        // That takes longer, and each charge looks several amounts up.
        [num_bytes, num_fds, num_match_rules, num_objects][resource as usize]
    }
}

impl AddAssign for Resources {
    fn add_assign(&mut self, other: Self) {
        self.num_bytes += other.num_bytes;
        self.num_fds += other.num_fds;
        self.num_match_rules += other.num_match_rules;
        self.num_objects += other.num_objects;
    }
}

impl SubAssign for Resources {
    fn sub_assign(&mut self, other: Self) {
        self.num_bytes -= other.num_bytes;
        self.num_fds -= other.num_fds;
        self.num_match_rules -= other.num_match_rules;
        self.num_objects -= other.num_objects;
    }
}

/// What the bus keeps for its users.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    /// The bytes of memory that it takes.
    Bytes,
    /// File descriptors.
    Fds,
    /// The match rules of the peers.
    MatchRules,
    /// The peers, and the calls to them that wait for replies.
    Objects,
}

impl Resource {
    /// Every resource.
    const ALL: [Self; 4] = [Self::Bytes, Self::Fds, Self::MatchRules, Self::Objects];
}

/// The accounts of the users.
#[derive(Debug)]
struct Accounts {
    /// The account of each user that the bus keeps anything for.
    by_uid: HashMap<u32, Account, foldhash::fast::RandomState>,
    /// How much the bus keeps for each user at most.
    max: Resources,
}

impl Accounts {
    /// Add `amounts` charged to `user` on behalf of `actor`, and tell whether `actor` may have
    /// them, as [`Charge::new`] has it.
    fn add(&mut self, user: u32, actor: u32, amounts: Resources) -> bool {
        let account = self.by_uid.entry(user).or_default();
        account.used += amounts;
        let share = account.shares.entry(actor).or_default();
        *share += amounts;
        let share = *share;
        let num_actors = account.shares.len();

        Resource::ALL.into_iter().all(|resource| {
            if amounts[resource] == 0 {
                return true;
            }
            let Some(left) = self.max[resource].checked_sub(account.used[resource]) else {
                return false;
            };

            actor == user || share[resource].saturating_mul(num_actors) <= left
        })
    }

    /// Remove `amounts` charged to `user` on behalf of `actor`.
    fn remove(&mut self, user: u32, actor: u32, amounts: Resources) {
        let Some(account) = self.by_uid.get_mut(&user) else {
            unreachable!("a charge without an account");
        };
        account.used -= amounts;
        if account.used == Resources::NONE {
            self.by_uid.remove(&user);

            return;
        }
        let Some(share) = account.shares.get_mut(&actor) else {
            unreachable!("a charge without a share");
        };
        *share -= amounts;
        if *share == Resources::NONE {
            account.shares.remove(&actor);
        }
    }
}

/// The account of what the bus keeps for a user.
#[derive(Debug, Default)]
struct Account {
    /// How much the bus keeps for the user.
    used: Resources,
    /// How much of that the bus keeps on behalf of each user, the user itself included, by uid.
    ///
    /// Only the users that the bus keeps anything on behalf of are in here, so that its length
    /// counts them.
    shares: HashMap<u32, Resources, foldhash::fast::RandomState>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_objects() {
        let users = users(3);

        let mut charges = charge_all(&users, 1, 1);
        assert_eq!(charges.len(), 3);
        charges.pop();
        assert!(charge(&users, 1, 1).is_some());
    }

    #[test]
    fn shares_of_other_users() {
        let users = users(12);
        let (user, first, second) = (1, 2, 3);
        // An object of its own, as each peer of a user is.
        let own = charge(&users, user, user).unwrap();

        // With 2 users that have any, the user itself and the first one, the first takes one more
        // as long as `share * 2` objects are left then: 10, 9 and 8 are, for its first three, which
        // need 2, 4 and 6, but only 7 would be for a fourth, which needs 8.
        let firsts = charge_all(&users, user, first);
        assert_eq!(firsts.len(), 3);
        // With 3 users that have any, the second takes one more as long as `share * 3` objects are
        // left then: 7 and 6 are, for its first two, which need 3 and 6, but only 5 would be for a
        // third, which needs 9.
        let seconds = charge_all(&users, user, second);
        assert_eq!(seconds.len(), 2);
        // The user itself takes all of those that are left.
        let owns = charge_all(&users, user, user);
        assert_eq!(owns.len(), 6);
        assert!(charge(&users, user, first).is_none());

        // The objects of the first that go are left for the others, and it no longer counts.
        drop(firsts);
        assert_eq!(shares(&users, user), [(user, 7), (second, 2)]);
        assert_eq!(charge_all(&users, user, user).len(), 3);
        // A user that the bus keeps no objects for has no account.
        drop((own, seconds, owns));
        assert!(users.0.borrow().by_uid.is_empty());
    }

    #[test]
    fn first_share() {
        let users = users(3);
        let (user, other) = (1, 2);
        let _own = charge(&users, user, user).unwrap();

        // The first object of the other user needs `1 * 2` objects left, as the other one counts in
        // with the user itself, but only one would be.
        assert!(charge(&users, user, other).is_none());
        assert_eq!(shares(&users, user), [(user, 1)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn taken_over_whatever_the_share() {
        let users = users(3);
        let (user, other) = (1, 2);
        let _own = charge(&users, user, user).unwrap();
        assert!(charge(&users, user, other).is_none());

        // An object that another instance of the bus handed over counts, as any other, beyond the
        // share of `other`.
        {
            let _taken_over = Charge::taken_over(&users, user, other, Resources::OBJECT);
            assert_eq!(shares(&users, user), [(user, 1), (other, 1)]);
        }
        assert_eq!(shares(&users, user), [(user, 1)]);
    }

    /// The maximum applies to each user on its own: to those that have objects already, and to
    /// those after them.
    #[test]
    fn maximum_of_each_user() {
        let users = users(1);
        let _first = charge_all(&users, 1, 1);

        users.set_max(objects(2));
        assert_eq!(charge_all(&users, 1, 1).len(), 1);
        assert_eq!(charge_all(&users, 2, 2).len(), 2);
    }

    /// Each resource has an amount of its own.
    #[test]
    fn amounts_by_resource() {
        let amounts = Resources {
            num_bytes: 1,
            num_fds: 2,
            num_match_rules: 3,
            num_objects: 4,
        };

        assert_eq!(amounts[Resource::Bytes], 1);
        assert_eq!(amounts[Resource::Fds], 2);
        assert_eq!(amounts[Resource::MatchRules], 3);
        assert_eq!(amounts[Resource::Objects], 4);
    }

    /// A charge takes all of its amounts, or none of them.
    #[test]
    fn all_amounts_or_none() {
        let amounts = |num_bytes, num_fds| Resources {
            num_bytes,
            num_fds,
            ..Resources::NONE
        };
        let users = Users::new(amounts(100, 1));
        let _first = Charge::new(&users, 1, 1, amounts(40, 1)).unwrap();

        // There are bytes left, but no file descriptors.
        assert!(Charge::new(&users, 1, 1, amounts(40, 1)).is_none());
        assert_eq!(used(&users, 1), amounts(40, 1));
        // File descriptors don't matter to a charge that has none.
        {
            let _second = Charge::new(&users, 1, 1, amounts(60, 0)).unwrap();
            assert_eq!(used(&users, 1), amounts(100, 1));
        }
        assert_eq!(used(&users, 1), amounts(40, 1));
    }

    /// The share of a user gets smaller with each user that has anything, whatever the resource.
    #[test]
    fn users_of_any_resource_count() {
        let users = Users::new(Resources {
            num_objects: 100,
            ..Resources::bytes(100)
        });
        let (user, first, second) = (1, 2, 3);

        // The first user alone gets half of the bytes.
        assert!(Charge::new(&users, user, first, Resources::bytes(51)).is_none());
        assert!(Charge::new(&users, user, first, Resources::bytes(50)).is_some());
        // With another user that has only an object, it gets a third.
        let _object = charge(&users, user, second).unwrap();
        assert!(Charge::new(&users, user, first, Resources::bytes(34)).is_none());
        assert!(Charge::new(&users, user, first, Resources::bytes(33)).is_some());
    }

    /// The accounts of users that may each have `max` objects.
    fn users(max: usize) -> Users {
        Users::new(objects(max))
    }

    /// This many objects.
    fn objects(num_objects: usize) -> Resources {
        Resources {
            num_objects,
            ..Resources::NONE
        }
    }

    /// Charge objects to `user` on behalf of `actor` until it may have no more.
    fn charge_all(users: &Users, user: u32, actor: u32) -> Vec<Charge> {
        std::iter::from_fn(|| charge(users, user, actor)).collect()
    }

    /// Charge an object to `user` on behalf of `actor`, if it may have one more.
    fn charge(users: &Users, user: u32, actor: u32) -> Option<Charge> {
        Charge::new(users, user, actor, Resources::OBJECT)
    }

    /// How much the bus keeps for `user`.
    fn used(users: &Users, user: u32) -> Resources {
        users.0.borrow().by_uid[&user].used
    }

    /// How many objects the bus keeps for `user` on behalf of each user, by uid, which come to all
    /// of those that it keeps for `user`.
    fn shares(users: &Users, user: u32) -> Vec<(u32, usize)> {
        let accounts = users.0.borrow();
        let account = &accounts.by_uid[&user];
        let mut shares: Vec<_> = account
            .shares
            .iter()
            .map(|(actor, share)| (*actor, share.num_objects))
            .collect();
        shares.sort_unstable();
        assert_eq!(
            account.used.num_objects,
            shares.iter().map(|(_, share)| share).sum::<usize>()
        );

        shares
    }
}
