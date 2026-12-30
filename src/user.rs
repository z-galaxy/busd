use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fmt, mem,
    ops::{AddAssign, Index, SubAssign},
    rc::{Rc, Weak},
};

use crate::warn;

/// The users of the bus, by uid.
///
/// Like dbus-broker, the bus accounts what it keeps for its clients by user. So a uid can't have
/// the bus keep more by opening more connections. It accounts:
///
/// - each connection, to the user of its client: see [`Connection::RESOURCES`];
/// - what the client sent of messages that aren't whole yet, to the same user: see [`Reader`];
/// - each call that waits for its reply, as an object of the user of the callee.
///
/// [`Connection::RESOURCES`]: crate::connection::Connection::RESOURCES
/// [`Reader`]: crate::connection::Reader
///
/// A handle: cheap to clone, and all clones refer to the same users.
#[derive(Clone, Debug)]
pub struct Users(Rc<Accounts>);

impl Users {
    /// The users of a bus that keeps up to `max` for each of them.
    pub fn new(max: Resources) -> Self {
        Self(Rc::new(Accounts {
            by_uid: RefCell::default(),
            max: Cell::new(max),
        }))
    }

    /// Let the bus keep up to `max` for each user, from now on.
    pub fn set_max(&self, max: Resources) {
        self.0.max.set(max);
    }

    /// The user of `uid`.
    pub fn user(&self, uid: u32) -> User {
        let mut by_uid = self.0.by_uid.borrow_mut();
        if let Some(account) = by_uid.get(&uid).and_then(Weak::upgrade) {
            return User(account);
        }
        let account = Rc::new(Account {
            uid,
            accounts: self.0.clone(),
            balance: RefCell::default(),
        });
        by_uid.insert(uid, Rc::downgrade(&account));

        User(account)
    }
}

/// A user of the bus. The bus charges what it keeps for the user to its account.
///
/// A handle: cheap to clone, and all clones refer to the same account.
#[derive(Clone, Debug)]
pub struct User(Rc<Account>);

impl User {
    /// The uid of the user.
    pub fn uid(&self) -> u32 {
        self.0.uid
    }

    /// Charge `amounts` to the user, on behalf of the user `actor`, unless `actor` already has as
    /// much of a resource of the user as it may.
    ///
    /// This charges all of `amounts`, or nothing. The same rule applies to each resource that
    /// `amounts` has any of.
    ///
    /// The user may have the bus keep as much on its own behalf as it has left. As in dbus-broker,
    /// another user may only have it keep a share of that: once the amount is charged, the user has
    /// to have `share * n` or more left. Here `share` is what the bus keeps for the user on behalf
    /// of `actor`, and `n` is the number of users that the bus keeps anything for the user on
    /// behalf of. Both count the new amount in. So `actor` has at most 1/(n + 1) of what no other
    /// user has: of what is left, and what `actor` has itself.
    ///
    /// The first refusal is logged, for as long as the bus keeps anything on behalf of `actor`.
    pub fn charge(&self, actor: &User, amounts: Resources) -> Option<Charge> {
        let (charge, exceeded) = self.count(actor, amounts);
        let Some(resource) = exceeded else {
            return Some(charge);
        };
        let (user, actor) = (self.uid(), actor.uid());
        if self.0.balance.borrow_mut().is_first_refusal(actor) {
            if actor == user {
                warn!("The bus keeps as many {resource} for the user {user} as it may");
            } else {
                warn!(
                    "The bus keeps as many {resource} for the user {user} on behalf of the user \
                     {actor} as it may"
                );
            }
        }

        // Dropping the charge takes its amounts off the account again.
        None
    }

    /// Charge `amounts` to the user, on behalf of the user `actor`, for what another instance of
    /// the bus handed over, whatever `actor` has of the resources of the user already.
    ///
    /// That instance kept all that it hands over at once, but it charged it in another order, and
    /// with other charges that went meanwhile. The share that [`User::charge`] allows `actor`
    /// depends on those.
    #[cfg(target_os = "linux")]
    pub(crate) fn charge_taken_over(&self, actor: &User, amounts: Resources) -> Charge {
        let (charge, _exceeded) = self.count(actor, amounts);

        charge
    }

    /// Charge `amounts` to the user, on behalf of the user `actor`, and tell which resource `actor`
    /// then has more of than it may, if there is one.
    fn count(&self, actor: &User, amounts: Resources) -> (Charge, Option<Resource>) {
        let Account {
            uid,
            accounts,
            balance,
        } = &*self.0;
        let actor = actor.uid();
        let max = accounts.max.get();
        let exceeded = balance.borrow_mut().add(*uid, actor, amounts, max);
        let charge = Charge {
            user: self.clone(),
            actor,
            amounts,
        };

        (charge, exceeded)
    }
}

/// What the bus keeps for a user, on behalf of the same user or of another one.
///
/// It counts against the maximum of the first user until the charge is dropped.
#[derive(Debug)]
pub struct Charge {
    user: User,
    actor: u32,
    amounts: Resources,
}

impl Charge {
    /// The user that this is charged to.
    pub fn user(&self) -> &User {
        &self.user
    }

    /// What is charged.
    pub(crate) fn amounts(&self) -> Resources {
        self.amounts
    }

    /// Take `amounts` off the charge, for what the bus no longer keeps of it.
    pub(crate) fn release(&mut self, amounts: Resources) {
        self.amounts -= amounts;
        self.user.0.balance.borrow_mut().remove(self.actor, amounts);
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut balance = self.user.0.balance.borrow_mut();
        balance.remove(self.actor, self.amounts);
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

    /// This many file descriptors, and nothing else.
    pub const fn fds(num_fds: usize) -> Self {
        Self {
            num_fds,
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
    /// The connections, and the calls that wait for replies.
    Objects,
}

impl Resource {
    /// Every resource.
    const ALL: [Self; 4] = [Self::Bytes, Self::Fds, Self::MatchRules, Self::Objects];
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Bytes => "bytes",
            Self::Fds => "file descriptors",
            Self::MatchRules => "match rules",
            Self::Objects => "objects",
        })
    }
}

/// The accounts of the users.
#[derive(Debug)]
struct Accounts {
    /// The account of each user, for as long as anything refers to the user.
    by_uid: RefCell<HashMap<u32, Weak<Account>, foldhash::fast::RandomState>>,
    /// How much the bus keeps for each user at most.
    max: Cell<Resources>,
}

/// The account of a user.
#[derive(Debug)]
struct Account {
    uid: u32,
    /// The accounts that this one is among.
    accounts: Rc<Accounts>,
    balance: RefCell<Balance>,
}

impl Drop for Account {
    fn drop(&mut self) {
        self.accounts.by_uid.borrow_mut().remove(&self.uid);
    }
}

/// What the bus keeps for a user.
#[derive(Debug, Default)]
struct Balance {
    /// How much the bus keeps for the user.
    used: Resources,
    /// How much of that the bus keeps on behalf of each user, the user itself included, by uid.
    ///
    /// Only the users that the bus keeps anything on behalf of are in here, so that its length
    /// counts them.
    shares: HashMap<u32, Share, foldhash::fast::RandomState>,
}

impl Balance {
    /// Add `amounts` that the bus keeps for `user` on behalf of `actor`.
    ///
    /// Returns the resource that `actor` then has more of than [`User::charge`] allows, if there is
    /// one.
    ///
    /// The bus keeps up to `max` for the user.
    fn add(
        &mut self,
        user: u32,
        actor: u32,
        amounts: Resources,
        max: Resources,
    ) -> Option<Resource> {
        if amounts == Resources::NONE {
            return None;
        }
        self.used += amounts;
        let share = self.shares.entry(actor).or_default();
        share.amounts += amounts;
        let share = share.amounts;
        let num_actors = self.shares.len();

        Resource::ALL.into_iter().find(|&resource| {
            if amounts[resource] == 0 {
                return false;
            }
            let Some(left) = max[resource].checked_sub(self.used[resource]) else {
                return true;
            };

            actor != user && share[resource].saturating_mul(num_actors) > left
        })
    }

    /// Remove `amounts` that the bus kept on behalf of `actor`.
    fn remove(&mut self, actor: u32, amounts: Resources) {
        if amounts == Resources::NONE {
            return;
        }
        self.used -= amounts;
        let Some(share) = self.shares.get_mut(&actor) else {
            unreachable!("a charge without a share");
        };
        share.amounts -= amounts;
        if share.amounts == Resources::NONE {
            self.shares.remove(&actor);
        }
    }

    /// Whether this is the first time that the bus refuses to keep more on behalf of `actor`, since
    /// it keeps anything on its behalf.
    fn is_first_refusal(&mut self, actor: u32) -> bool {
        self.shares
            .get_mut(&actor)
            .is_some_and(|share| !mem::replace(&mut share.refused, true))
    }
}

/// What the bus keeps for one user on behalf of another.
#[derive(Debug, Default)]
struct Share {
    amounts: Resources,
    /// Whether the bus refused to keep more.
    refused: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_objects() {
        let user = users(3).user(1);

        let mut charges = charge_all(&user, &user);
        assert_eq!(charges.len(), 3);
        charges.pop();
        assert!(charge(&user, &user).is_some());
    }

    #[test]
    fn shares_of_other_users() {
        let users = users(12);
        let [user, first, second] = [1, 2, 3].map(|uid| users.user(uid));
        // An object of its own, as each peer of a user is.
        let own = charge(&user, &user).unwrap();

        // With 2 users that have any, the user itself and the first one, the first takes one more
        // as long as `share * 2` objects are left then: 10, 9 and 8 are, for its first three, which
        // need 2, 4 and 6, but only 7 would be for a fourth, which needs 8.
        let firsts = charge_all(&user, &first);
        assert_eq!(firsts.len(), 3);
        // With 3 users that have any, the second takes one more as long as `share * 3` objects are
        // left then: 7 and 6 are, for its first two, which need 3 and 6, but only 5 would be for a
        // third, which needs 9.
        let seconds = charge_all(&user, &second);
        assert_eq!(seconds.len(), 2);
        // The user itself takes all of those that are left.
        let owns = charge_all(&user, &user);
        assert_eq!(owns.len(), 6);
        assert!(charge(&user, &first).is_none());

        // The objects of the first that go are left for the others, and it no longer counts.
        drop(firsts);
        assert_eq!(shares(&user), [(1, 7), (3, 2)]);
        assert_eq!(charge_all(&user, &user).len(), 3);
        drop((own, seconds, owns));
        assert_eq!(shares(&user), []);
    }

    #[test]
    fn first_share() {
        let users = users(3);
        let [user, other] = [1, 2].map(|uid| users.user(uid));
        let _own = charge(&user, &user).unwrap();

        // The first object of the other user needs `1 * 2` objects left, as the other one counts in
        // with the user itself, but only one would be.
        assert!(charge(&user, &other).is_none());
        assert_eq!(shares(&user), [(1, 1)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn taken_over_whatever_the_share() {
        let users = users(3);
        let [user, other] = [1, 2].map(|uid| users.user(uid));
        let _own = charge(&user, &user).unwrap();
        assert!(charge(&user, &other).is_none());

        // An object that another instance of the bus handed over counts, as any other, beyond the
        // share of `other`.
        {
            let _taken_over = user.charge_taken_over(&other, Resources::OBJECT);
            assert_eq!(shares(&user), [(1, 1), (2, 1)]);
        }
        assert_eq!(shares(&user), [(1, 1)]);
    }

    /// The maximum applies to each user on its own: to those that have objects already, and to
    /// those after them.
    #[test]
    fn maximum_of_each_user() {
        let users = users(1);
        let [first, second] = [1, 2].map(|uid| users.user(uid));
        let _first = charge_all(&first, &first);

        users.set_max(objects(2));
        assert_eq!(charge_all(&first, &first).len(), 1);
        assert_eq!(charge_all(&second, &second).len(), 2);
    }

    /// The handles of a user refer to the same account. The account goes with the last of them and
    /// of the charges to the user.
    #[test]
    fn account_of_a_user() {
        let users = users(1);
        {
            let _charge = charge(&users.user(1), &users.user(1)).unwrap();
            assert!(charge_all(&users.user(1), &users.user(1)).is_empty());
            assert_eq!(users.0.by_uid.borrow().len(), 1);
        }
        assert!(users.0.by_uid.borrow().is_empty());
        assert_eq!(charge_all(&users.user(1), &users.user(1)).len(), 1);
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
        let user = Users::new(amounts(100, 1)).user(1);
        let used = || user.0.balance.borrow().used;
        let _first = user.charge(&user, amounts(40, 1)).unwrap();

        // There are bytes left, but no file descriptors.
        assert!(user.charge(&user, amounts(40, 1)).is_none());
        assert_eq!(used(), amounts(40, 1));
        // File descriptors don't matter to a charge that has none.
        {
            let _second = user.charge(&user, amounts(60, 0)).unwrap();
            assert_eq!(used(), amounts(100, 1));
        }
        assert_eq!(used(), amounts(40, 1));
    }

    /// What is released of a charge doesn't count any more. A charge that is released as a whole
    /// counts for nothing, and neither does its actor.
    #[test]
    fn released_charges() {
        let users = users(3);
        let [user, other] = [1, 2].map(|uid| users.user(uid));
        let _others = {
            let mut own = user.charge(&user, objects(3)).unwrap();

            own.release(objects(2));
            assert_eq!(own.amounts(), objects(1));
            assert_eq!(shares(&user), [(1, 1)]);
            assert_eq!(charge_all(&user, &user).len(), 2);

            own.release(objects(1));
            assert_eq!(shares(&user), []);

            charge(&user, &other).unwrap()
        };
        assert_eq!(shares(&user), [(2, 1)]);
    }

    /// The share of a user gets smaller with each user that has anything, whatever the resource.
    #[test]
    fn users_of_any_resource_count() {
        let users = Users::new(Resources {
            num_objects: 100,
            ..Resources::bytes(100)
        });
        let [user, first, second] = [1, 2, 3].map(|uid| users.user(uid));

        // The first user alone gets half of the bytes.
        assert!(user.charge(&first, Resources::bytes(51)).is_none());
        assert!(user.charge(&first, Resources::bytes(50)).is_some());
        // With another user that has only an object, it gets a third.
        let _object = charge(&user, &second).unwrap();
        assert!(user.charge(&first, Resources::bytes(34)).is_none());
        assert!(user.charge(&first, Resources::bytes(33)).is_some());
    }

    /// Only the first refusal counts as such, until the bus keeps nothing on behalf of the user any
    /// more.
    #[test]
    fn first_refusal() {
        let user = users(1).user(1);

        for _ in 0..2 {
            let _own = charge(&user, &user).unwrap();
            assert!(!user.0.balance.borrow().shares[&1].refused);
            assert!(charge(&user, &user).is_none());
            assert!(!user.0.balance.borrow_mut().is_first_refusal(1));
        }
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
    fn charge_all(user: &User, actor: &User) -> Vec<Charge> {
        std::iter::from_fn(|| charge(user, actor)).collect()
    }

    /// Charge an object to `user` on behalf of `actor`, if it may have one more.
    fn charge(user: &User, actor: &User) -> Option<Charge> {
        user.charge(actor, Resources::OBJECT)
    }

    /// How many objects the bus keeps for `user` on behalf of each user, by uid, which come to all
    /// of those that it keeps for `user`.
    fn shares(user: &User) -> Vec<(u32, usize)> {
        let balance = user.0.balance.borrow();
        let mut shares: Vec<_> = balance
            .shares
            .iter()
            .map(|(actor, share)| (*actor, share.amounts.num_objects))
            .collect();
        shares.sort_unstable();
        assert_eq!(
            balance.used.num_objects,
            shares.iter().map(|(_, share)| share).sum::<usize>()
        );

        shares
    }
}
