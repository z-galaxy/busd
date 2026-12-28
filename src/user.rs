use std::{cell::RefCell, collections::HashMap, rc::Rc};

/// The users of the bus, by uid, and the objects that the bus keeps for each of them.
///
/// The bus accounts the objects that it keeps for its peers by user, as dbus-broker does, so that a
/// uid can't have the bus keep more of them by opening more connections.
///
/// A handle: cheap to clone, and all clones refer to the same accounts. Each [`Charge`] holds one,
/// to take its object off the account of its user as it goes.
#[derive(Clone, Debug)]
pub struct Users(Rc<RefCell<Accounts>>);

impl Users {
    /// No users yet, each of which the bus may keep `max_objects` objects for.
    pub fn new(max_objects: usize) -> Self {
        Self(Rc::new(RefCell::new(Accounts {
            by_uid: HashMap::default(),
            max_objects,
        })))
    }

    /// Let the bus keep `max` objects for each user, from now on.
    pub fn set_max_objects(&self, max: usize) {
        self.0.borrow_mut().max_objects = max;
    }
}

/// An object that the bus keeps for a user, on behalf of the same user or of another, which counts
/// against the objects of the first user for as long as it is kept.
#[derive(Debug)]
pub struct Charge {
    users: Users,
    user: u32,
    actor: u32,
}

impl Charge {
    /// Charge an object to the uid `user`, on behalf of the uid `actor`, unless `actor` has as many
    /// of the objects of `user` as it may already.
    ///
    /// A user may have the bus keep as many objects of its own as it has left. Another user may
    /// only have it keep a share of those, as with dbus-broker: once the object is charged, `user`
    /// has to have `share * n` objects or more left, where `share` is how many of its objects
    /// `actor` has, and `n` the number of users that have any, both counting the new object in. So
    /// `actor` has at most 1/(n + 1) of the objects of `user` that no other user has: those left
    /// and its own.
    pub fn new(users: &Users, user: u32, actor: u32) -> Option<Self> {
        let (charge, allowed) = Self::count(users, user, actor);

        // Dropping the charge takes its object off the account again.
        allowed.then_some(charge)
    }

    /// Charge an object to the uid `user`, on behalf of the uid `actor`, that another instance of
    /// the bus handed over, whatever the objects of `user` that `actor` has already.
    ///
    /// That instance kept all of the objects that it hands over at once, but it charged them in
    /// another order, and with others that went meanwhile, which the share that [`Charge::new`]
    /// allows `actor` depends on.
    #[cfg(target_os = "linux")]
    pub(crate) fn taken_over(users: &Users, user: u32, actor: u32) -> Self {
        let (charge, _allowed) = Self::count(users, user, actor);

        charge
    }

    /// The uid of the user that the object is charged to.
    pub fn user(&self) -> u32 {
        self.user
    }

    /// Charge an object to the uid `user`, on behalf of the uid `actor`, and tell whether `actor`
    /// may have it.
    fn count(users: &Users, user: u32, actor: u32) -> (Self, bool) {
        let allowed = users.0.borrow_mut().add(user, actor);
        let charge = Self {
            users: users.clone(),
            user,
            actor,
        };

        (charge, allowed)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.users.0.borrow_mut().remove(self.user, self.actor);
    }
}

/// How many objects the bus keeps for each user at most, by default: as many as dbus-broker keeps
/// for each (`--max-objects`), of its peers, the names that they own, the calls to them that wait
/// for replies, and others.
///
/// The bus counts the peers of each user, and the calls to them that wait for replies.
pub const MAX_OBJECTS: usize = 16 * 1024 * 1024;

/// The accounts of the users.
#[derive(Debug)]
struct Accounts {
    /// The account of each user that the bus keeps any objects for.
    by_uid: HashMap<u32, Account, foldhash::fast::RandomState>,
    /// How many objects the bus keeps for each user at most.
    max_objects: usize,
}

impl Accounts {
    /// Add an object charged to `user` on behalf of `actor`, and tell whether `actor` may have it,
    /// as [`Charge::new`] has it.
    fn add(&mut self, user: u32, actor: u32) -> bool {
        let account = self.by_uid.entry(user).or_default();
        account.used += 1;
        let share = account.shares.entry(actor).or_default();
        *share += 1;
        let share = *share;
        let Some(left) = self.max_objects.checked_sub(account.used) else {
            return false;
        };

        actor == user || share.saturating_mul(account.shares.len()) <= left
    }

    /// Remove an object charged to `user` on behalf of `actor`.
    fn remove(&mut self, user: u32, actor: u32) {
        let Some(account) = self.by_uid.get_mut(&user) else {
            unreachable!("a charge without an account");
        };
        account.used -= 1;
        if account.used == 0 {
            self.by_uid.remove(&user);

            return;
        }
        let Some(share) = account.shares.get_mut(&actor) else {
            unreachable!("a charge without a share");
        };
        *share -= 1;
        if *share == 0 {
            account.shares.remove(&actor);
        }
    }
}

/// The account of the objects that the bus keeps for a user.
#[derive(Debug, Default)]
struct Account {
    /// How many objects the bus keeps for the user.
    used: usize,
    /// How many of them the bus keeps on behalf of each user, the user itself included, by uid.
    ///
    /// Only the users that have any are in here, so that its length counts them.
    shares: HashMap<u32, usize, foldhash::fast::RandomState>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_objects() {
        let users = Users::new(3);

        let mut charges = charge_all(&users, 1, 1);
        assert_eq!(charges.len(), 3);
        charges.pop();
        assert!(Charge::new(&users, 1, 1).is_some());
    }

    #[test]
    fn shares_of_other_users() {
        let users = Users::new(12);
        let (user, first, second) = (1, 2, 3);
        // An object of its own, as each peer of a user is.
        let own = Charge::new(&users, user, user).unwrap();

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
        assert!(Charge::new(&users, user, first).is_none());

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
        let users = Users::new(3);
        let (user, other) = (1, 2);
        let _own = Charge::new(&users, user, user).unwrap();

        // The first object of the other user needs `1 * 2` objects left, as the other one counts in
        // with the user itself, but only one would be.
        assert!(Charge::new(&users, user, other).is_none());
        assert_eq!(shares(&users, user), [(user, 1)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn taken_over_whatever_the_share() {
        let users = Users::new(3);
        let (user, other) = (1, 2);
        let _own = Charge::new(&users, user, user).unwrap();
        assert!(Charge::new(&users, user, other).is_none());

        // An object that another instance of the bus handed over counts, as any other, beyond the
        // share of `other`.
        {
            let _taken_over = Charge::taken_over(&users, user, other);
            assert_eq!(shares(&users, user), [(user, 1), (other, 1)]);
        }
        assert_eq!(shares(&users, user), [(user, 1)]);
    }

    /// The maximum applies to each user on its own: to those that have objects already, and to
    /// those after them.
    #[test]
    fn maximum_of_each_user() {
        let users = Users::new(1);
        let _first = charge_all(&users, 1, 1);

        users.set_max_objects(2);
        assert_eq!(charge_all(&users, 1, 1).len(), 1);
        assert_eq!(charge_all(&users, 2, 2).len(), 2);
    }

    /// Charge objects to `user` on behalf of `actor` until it may have no more.
    fn charge_all(users: &Users, user: u32, actor: u32) -> Vec<Charge> {
        std::iter::from_fn(|| Charge::new(users, user, actor)).collect()
    }

    /// How many objects the bus keeps for `user` on behalf of each user, by uid, which come to all
    /// of those that it keeps for `user`.
    fn shares(users: &Users, user: u32) -> Vec<(u32, usize)> {
        let accounts = users.0.borrow();
        let account = &accounts.by_uid[&user];
        let mut shares: Vec<_> = account
            .shares
            .iter()
            .map(|(actor, share)| (*actor, *share))
            .collect();
        shares.sort_unstable();
        assert_eq!(
            account.used,
            shares.iter().map(|(_, share)| share).sum::<usize>()
        );

        shares
    }
}
