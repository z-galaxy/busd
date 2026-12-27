use std::{
    cell::{RefCell, RefMut},
    collections::{hash_map::Entry, HashMap},
    rc::{Rc, Weak},
};

/// The users of the bus, by uid.
///
/// The peers of a uid share one user, and the bus accounts the objects that it keeps for them by
/// user, as dbus-broker does, so that a uid can't have the bus keep more of them by opening more
/// connections.
#[derive(Debug)]
pub struct Users(Rc<RefCell<Registry>>);

impl Users {
    /// No users yet, each of which the bus may keep `max_objects` objects for.
    pub fn new(max_objects: usize) -> Self {
        Self(Rc::new(RefCell::new(Registry {
            users: HashMap::default(),
            max_objects,
        })))
    }

    /// The user of `uid`.
    pub fn user(&self, uid: u32) -> Rc<User> {
        let mut registry = self.0.borrow_mut();
        if let Some(user) = registry.users.get(&uid).and_then(Weak::upgrade) {
            return user;
        }
        let user = Rc::new(User {
            uid,
            objects: RefCell::new(Objects {
                max: registry.max_objects,
                used: 0,
                shares: HashMap::default(),
            }),
            users: Rc::downgrade(&self.0),
        });
        registry.users.insert(uid, Rc::downgrade(&user));

        user
    }

    /// Let the bus keep `max` objects for each user, from now on.
    pub fn set_max_objects(&self, max: usize) {
        // The users are updated once the registry is no longer borrowed, as the last reference to
        // one of them may be among these, and a user borrows the registry as it goes.
        let users: Vec<_> = {
            let mut registry = self.0.borrow_mut();
            registry.max_objects = max;

            registry.users.values().filter_map(Weak::upgrade).collect()
        };
        for user in users {
            user.objects().max = max;
        }
    }
}

/// A user of the bus, and the account of the objects that the bus keeps for it.
#[derive(Debug)]
pub struct User {
    uid: u32,
    objects: RefCell<Objects>,
    /// The registry of the user, which it leaves as it goes.
    users: Weak<RefCell<Registry>>,
}

impl User {
    /// The uid of the user.
    pub fn uid(&self) -> u32 {
        self.uid
    }

    fn objects(&self) -> RefMut<'_, Objects> {
        self.objects.borrow_mut()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        let Some(registry) = self.users.upgrade() else {
            return;
        };
        let mut registry = registry.borrow_mut();
        // Another user of the same uid may have taken the place of this one already.
        if let Entry::Occupied(user) = registry.users.entry(self.uid) {
            if user.get().strong_count() == 0 {
                user.remove();
            }
        }
    }
}

/// An object that the bus keeps for a user, on behalf of the same user or of another, which counts
/// against the objects of the first user for as long as it is kept.
#[derive(Debug)]
pub struct Charge {
    user: Rc<User>,
    actor: u32,
}

impl Charge {
    /// Charge an object to `user`, on behalf of `actor`, unless `actor` has as many of the objects
    /// of `user` as it may already.
    ///
    /// A user may have the bus keep as many objects of its own as it has left. Another user may
    /// only have it keep a share of those, as with dbus-broker: once the object is charged, `user`
    /// has to have `share * n` objects or more left, where `share` is how many of its objects
    /// `actor` has, and `n` the number of users that have any, both counting the new object in. So
    /// `actor` has at most 1/(n + 1) of the objects of `user` that no other user has: those left
    /// and its own.
    pub fn new(user: &Rc<User>, actor: &User) -> Option<Self> {
        let (charge, allowed) = Self::count(user, actor);

        // Dropping the charge takes its object off the account again.
        allowed.then_some(charge)
    }

    /// Charge an object to `user`, on behalf of `actor`, that another instance of the bus handed
    /// over, whatever the objects of `user` that `actor` has already.
    ///
    /// That instance kept all of the objects that it hands over at once, but it charged them in
    /// another order, and with others that went meanwhile, which the share that [`Charge::new`]
    /// allows `actor` depends on.
    #[cfg(target_os = "linux")]
    pub(crate) fn taken_over(user: &Rc<User>, actor: &User) -> Self {
        let (charge, _allowed) = Self::count(user, actor);

        charge
    }

    /// Charge an object to `user`, on behalf of `actor`, and tell whether `actor` may have it.
    fn count(user: &Rc<User>, actor: &User) -> (Self, bool) {
        let allowed = user.objects().add(user.uid, actor.uid);
        let charge = Self {
            user: user.clone(),
            actor: actor.uid,
        };

        (charge, allowed)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut objects = self.user.objects();
        objects.used -= 1;
        let Entry::Occupied(mut share) = objects.shares.entry(self.actor) else {
            unreachable!("a charge without a share");
        };
        *share.get_mut() -= 1;
        if *share.get() == 0 {
            share.remove();
        }
    }
}

/// How many objects the bus keeps for each user at most, by default: as many as dbus-broker keeps
/// for each (`--max-objects`), of its peers, the names that they own, the calls to them that wait
/// for replies, and others.
///
/// The bus counts the peers of each user, and the calls to them that wait for replies.
pub const MAX_OBJECTS: usize = 16 * 1024 * 1024;

#[derive(Debug)]
struct Registry {
    /// The users, which are kept for as long as anything holds them, by uid.
    users: HashMap<u32, Weak<User>, foldhash::fast::RandomState>,
    /// How many objects the bus keeps for each user at most.
    max_objects: usize,
}

/// The account of the objects that the bus keeps for a user.
#[derive(Debug)]
struct Objects {
    /// How many objects the bus keeps for the user at most.
    max: usize,
    /// How many objects the bus keeps for the user.
    used: usize,
    /// How many of them the bus keeps on behalf of each user, the user itself included, by uid.
    ///
    /// Only the users that have any are in here, so that its length counts them.
    shares: HashMap<u32, usize, foldhash::fast::RandomState>,
}

impl Objects {
    /// Count an object that the bus keeps for the user, `user`, on behalf of `actor`, and tell
    /// whether `actor` may have it, as [`Charge::new`] has it.
    fn add(&mut self, user: u32, actor: u32) -> bool {
        self.used += 1;
        let share = self.shares.entry(actor).or_default();
        *share += 1;
        let share = *share;
        let Some(left) = self.max.checked_sub(self.used) else {
            return false;
        };

        actor == user || share.saturating_mul(self.shares.len()) <= left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_objects() {
        let users = Users::new(3);
        let user = users.user(1);

        let mut charges: Vec<_> = (0..3).map(|_| Charge::new(&user, &user).unwrap()).collect();
        assert!(Charge::new(&user, &user).is_none());
        charges.pop();
        assert!(Charge::new(&user, &user).is_some());
    }

    #[test]
    fn shares_of_other_users() {
        let users = Users::new(12);
        let user = users.user(1);
        let first = users.user(2);
        let second = users.user(3);
        // An object of its own, as each peer of a user is.
        let own = Charge::new(&user, &user).unwrap();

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
        assert!(Charge::new(&user, &first).is_none());

        // The objects of the first that go are left for the others, and it no longer counts.
        drop(firsts);
        assert_eq!(user.objects().shares.len(), 2);
        assert_eq!(charge_all(&user, &user).len(), 3);
        drop((own, seconds, owns));
        assert_eq!(user.objects().used, 0);
        assert!(user.objects().shares.is_empty());
    }

    #[test]
    fn first_share() {
        let users = Users::new(3);
        let user = users.user(1);
        let other = users.user(2);
        let _own = Charge::new(&user, &user).unwrap();

        // The first object of the other user needs `1 * 2` objects left, as the other one counts in
        // with the user itself, but only one would be.
        assert!(Charge::new(&user, &other).is_none());
        assert!(!user.objects().shares.contains_key(&2));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn taken_over_whatever_the_share() {
        let users = Users::new(3);
        let user = users.user(1);
        let other = users.user(2);
        let _own = Charge::new(&user, &user).unwrap();
        assert!(Charge::new(&user, &other).is_none());

        // An object that another instance of the bus handed over counts, as any other, beyond the
        // share of `other`.
        {
            let _taken_over = Charge::taken_over(&user, &other);
            assert_eq!(user.objects().used, 2);
            assert_eq!(user.objects().shares.get(&2), Some(&1));
        }
        assert_eq!(user.objects().used, 1);
        assert!(!user.objects().shares.contains_key(&2));
    }

    #[test]
    fn registry() {
        let users = Users::new(1);
        let user = users.user(1);
        assert!(Rc::ptr_eq(&user, &users.user(1)));
        assert!(!Rc::ptr_eq(&user, &users.user(2)));

        // The maximum applies to the users that there are already, and to those after them.
        users.set_max_objects(2);
        assert_eq!(charge_all(&user, &user).len(), 2);
        let later = users.user(2);
        assert_eq!(charge_all(&later, &later).len(), 2);
        drop(later);

        // A user that goes leaves the registry.
        drop(user);
        assert!(users.0.borrow().users.is_empty());
    }

    /// Charge objects to `user` on behalf of `actor` until it may have no more.
    fn charge_all(user: &Rc<User>, actor: &User) -> Vec<Charge> {
        std::iter::from_fn(|| Charge::new(user, actor)).collect()
    }
}
