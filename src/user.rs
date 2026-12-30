use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error, fmt, mem,
    ops::{AddAssign, Index, SubAssign},
    rc::{Rc, Weak},
};

use zbus::{fdo, message::Header, Message};

use crate::warn;

/// The users of the bus, by uid.
///
/// Like dbus-broker, the bus accounts what it keeps for its clients by user. So a uid can't have
/// the bus keep more by opening more connections. It accounts:
///
/// - each connection, to the user of its client: see [`Connection::RESOURCES`];
/// - what the client sent of messages that aren't whole yet, to the same user: see [`Reader`];
/// - each message that is left to write to the client, and on Linux, the file descriptors that the
///   client has yet to read, to the same user: see [`Connection::queue`];
/// - each match rule of the client, to the same user: see [`MatchRules`];
/// - each name that the client owns or queues for, to the same user: see [`NameOwner`];
/// - each call that waits for its reply, to the user of the callee, on behalf of that of the
///   caller;
/// - each call to the bus itself that the bus has yet to take up, to the user of the caller.
///
/// [`Connection::RESOURCES`]: crate::connection::Connection::RESOURCES
/// [`Reader`]: crate::connection::Reader
/// [`Connection::queue`]: crate::connection::Connection::queue
/// [`MatchRules`]: crate::match_rules::MatchRules
/// [`NameOwner`]: crate::name_registry::NameOwner
///
/// A handle: cheap to clone, and all clones refer to the same users.
#[derive(Clone, Debug)]
pub struct Users(Rc<Accounts>);

impl Users {
    /// The users of a bus that keeps up to `max` for each of them.
    pub fn new(max: Resources) -> Self {
        Self::with_make_room(max, || ())
    }

    /// The users of a bus that keeps up to `max` for each of them, and that lets go of what it can
    /// in `make_room`.
    ///
    /// The bus only calls `make_room` if it has to refuse to keep more for a user otherwise: see
    /// [`User::charge`]. `make_room` must not charge anything itself.
    pub fn with_make_room<F>(max: Resources, make_room: F) -> Self
    where
        F: Fn() + 'static,
    {
        Self(Rc::new(Accounts {
            by_uid: RefCell::default(),
            max: Cell::new(max),
            make_room: MakeRoom(Box::new(make_room)),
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
    /// The messages that the bus has yet to write count too, even if their recipients read. On
    /// Linux, so do the file descriptors that a client has read since the bus last wrote to it. So
    /// before it refuses, the bus makes room ([`Users::with_make_room`]) and looks again. If it is
    /// at a batch, it then writes to the recipients of the batch, as much as their sockets take at
    /// once. It writes to no other client. It still refuses if that doesn't make enough room, for
    /// example because one of the messages is larger than what a socket takes at once.
    ///
    /// The first refusal is logged, for as long as the bus keeps anything on behalf of `actor`.
    ///
    /// # Errors
    ///
    /// Fails if `actor` would have more of a resource than it may.
    pub fn charge(&self, actor: &User, amounts: Resources) -> Result<Charge, QuotaExceeded> {
        let (user, actor) = (self.uid(), actor.uid());
        let exceeded = self.exceeded_by(actor, amounts).and_then(|_| {
            (self.0.accounts.make_room.0)();

            self.exceeded_by(actor, amounts)
        });
        let Some(resource) = exceeded else {
            return Ok(self.count(actor, amounts));
        };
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

        Err(QuotaExceeded {
            uid: user,
            resource,
        })
    }

    /// Charge `amounts` to the user, on behalf of the user of the uid `actor`, for what another
    /// instance of the bus handed over, whatever `actor` has of the resources of the user already.
    ///
    /// That instance kept all that it hands over at once, but it charged it in another order, and
    /// with other charges that went meanwhile. The share that [`User::charge`] allows `actor`
    /// depends on those.
    #[cfg(target_os = "linux")]
    pub(crate) fn charge_taken_over(&self, actor: u32, amounts: Resources) -> Charge {
        self.count(actor, amounts)
    }

    /// Charge `amounts` to the user, on behalf of the user of the uid `actor`, whatever `actor` has
    /// of the resources of the user already.
    pub(crate) fn count(&self, actor: u32, amounts: Resources) -> Charge {
        self.0.balance.borrow_mut().add(actor, amounts);

        Charge {
            user: self.clone(),
            actor,
            amounts,
        }
    }

    /// How much less the bus would have to keep for the user, to have room for `amounts` on behalf
    /// of the user itself.
    ///
    /// This is nothing of a resource that `amounts` has nothing of.
    pub(crate) fn shortage(&self, amounts: Resources) -> Resources {
        let max = self.max();
        let used = self.0.balance.borrow().used;
        let shortage = |resource| match amounts[resource] {
            0 => 0,
            // The sum of `used` and `amount` can be more than a `usize` holds: see
            // `Balance::exceeds`.
            amount => {
                let left = max[resource].saturating_sub(used[resource]);
                // A reload can lower the maximum to less than the bus already keeps.
                let excess = used[resource].saturating_sub(max[resource]);

                excess.saturating_add(amount.saturating_sub(left))
            }
        };

        Resources {
            num_bytes: shortage(Resource::Bytes),
            num_fds: shortage(Resource::Fds),
            num_match_rules: shortage(Resource::MatchRules),
            num_objects: shortage(Resource::Objects),
        }
    }

    /// How much the bus keeps for the user at most.
    pub(crate) fn max(&self) -> Resources {
        self.0.accounts.max.get()
    }

    /// The resource that the user of the uid `actor` would have more of than it may, if the bus
    /// charged `amounts` to the user on its behalf.
    fn exceeded_by(&self, actor: u32, amounts: Resources) -> Option<Resource> {
        let max = self.max();
        let balance = self.0.balance.borrow();

        Resource::ALL.into_iter().find(|&resource| {
            let amount = amounts[resource];

            amount > 0 && balance.exceeds(resource, self.uid(), actor, amount, max[resource])
        })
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

    /// The uid of the user that this is charged on behalf of.
    #[cfg(target_os = "linux")]
    pub(crate) fn actor(&self) -> u32 {
        self.actor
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

/// The error of a charge that would have the bus keep more for a user than it may.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuotaExceeded {
    /// The uid of the user.
    pub uid: u32,
    /// What the bus would keep too much of.
    pub resource: Resource,
}

impl fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { uid, resource } = self;

        write!(
            f,
            "the bus keeps as many {resource} for the user {uid} as it may"
        )
    }
}

impl error::Error for QuotaExceeded {}

/// The error of the bus for a call that would have it keep too much. dbus-broker gives it the same
/// name and text, whether the sender exceeds its own quota or its share of another user's quota.
impl From<QuotaExceeded> for fdo::Error {
    fn from(_: QuotaExceeded) -> Self {
        Self::LimitsExceeded("Sending user's quota exceeded".to_string())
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

    /// What it takes to keep `msg`, whose header is `header`.
    pub(crate) fn of(msg: &Message, header: &Header<'_>) -> Self {
        let data = msg.data();
        let num_chars = header.signature().string_len();
        let num_bytes = data.len() + num_chars * BYTES_PER_SIGNATURE_CHAR;

        Self::message(num_bytes, data.fds().len())
    }

    /// What it takes to keep a message of `num_bytes`, or the rest of one, with `num_fds`, if its
    /// body has no signature.
    pub(crate) const fn message(num_bytes: usize, num_fds: usize) -> Self {
        Self {
            num_bytes: MESSAGE_OVERHEAD + num_bytes,
            num_fds,
            ..Self::NONE
        }
    }

    /// Whether this is as much of each resource as `other`, or more.
    pub(crate) fn covers(self, other: Self) -> bool {
        Resource::ALL
            .into_iter()
            .all(|resource| self[resource] >= other[resource])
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
    /// If a sum is more than a `usize` holds, it is `usize::MAX`.
    fn add_assign(&mut self, other: Self) {
        self.num_bytes = self.num_bytes.saturating_add(other.num_bytes);
        self.num_fds = self.num_fds.saturating_add(other.num_fds);
        self.num_match_rules = self.num_match_rules.saturating_add(other.num_match_rules);
        self.num_objects = self.num_objects.saturating_add(other.num_objects);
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
    /// The match rules of the clients.
    MatchRules,
    /// The connections, the names that clients own or queue for, and the calls that wait for
    /// replies.
    Objects,
}

impl Resource {
    /// Every resource.
    pub(crate) const ALL: [Self; 4] = [Self::Bytes, Self::Fds, Self::MatchRules, Self::Objects];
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

/// How many bytes the bus needs to keep a message, besides those of the message itself.
const MESSAGE_OVERHEAD: usize = 512;

/// How many bytes more the bus counts for each character of the signature of the body.
///
/// zbus keeps the parsed signature for as long as the message. Each type in it takes 32 bytes, and
/// a container can need an allocation for what it holds. Once a match rule asks for an argument,
/// zbus also keeps where the first 64 arguments lie. That takes 12 bytes for each of these. This is
/// an allowance for the signatures that take the most. The others take less: the parentheses of a
/// structure count as characters too, for example.
const BYTES_PER_SIGNATURE_CHAR: usize = 48;

/// The accounts of the users.
#[derive(Debug)]
struct Accounts {
    /// The account of each user, for as long as anything refers to the user.
    by_uid: RefCell<HashMap<u32, Weak<Account>, foldhash::fast::RandomState>>,
    /// How much the bus keeps for each user at most.
    max: Cell<Resources>,
    make_room: MakeRoom,
}

/// Lets go of what the bus need not keep any longer: see [`Users::with_make_room`].
struct MakeRoom(Box<dyn Fn()>);

impl fmt::Debug for MakeRoom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MakeRoom")
    }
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
    /// Add `amounts` that the bus keeps on behalf of `actor`.
    fn add(&mut self, actor: u32, amounts: Resources) {
        if amounts == Resources::NONE {
            return;
        }
        self.used += amounts;
        self.shares.entry(actor).or_default().amounts += amounts;
    }

    /// Whether `actor` would have more of `resource` than [`User::charge`] allows, if the bus kept
    /// `more` of it on behalf of `actor`.
    ///
    /// The bus keeps up to `max` of it for the user, whose uid is `user`.
    fn exceeds(&self, resource: Resource, user: u32, actor: u32, more: usize, max: usize) -> bool {
        // The bus counts a message for each of its recipients. So on 32-bit systems, the sum of
        // `used` and `more` can be more than a `usize` holds.
        let left = max
            .checked_sub(self.used[resource])
            .and_then(|left| left.checked_sub(more));
        let Some(left) = left else {
            return true;
        };
        if actor == user {
            return false;
        }
        let share = self.shares.get(&actor);
        let num_actors = self.shares.len() + usize::from(share.is_none());
        let amount = share.map_or(0, |share| share.amounts[resource]) + more;

        amount.saturating_mul(num_actors) > left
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
    /// it keeps anything on its behalf. As long as it keeps nothing, each refusal counts as the
    /// first.
    fn is_first_refusal(&mut self, actor: u32) -> bool {
        self.shares
            .get_mut(&actor)
            .is_none_or(|share| !mem::replace(&mut share.refused, true))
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
    use zbus::{Signature, Structure};

    use super::*;

    #[test]
    fn own_objects() {
        let user = users(3).user(1);

        let mut charges = charge_all(&user, &user);
        assert_eq!(charges.len(), 3);
        charges.pop();
        assert!(charge(&user, &user).is_ok());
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
        assert!(charge(&user, &first).is_err());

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
        assert!(charge(&user, &other).is_err());
        assert_eq!(shares(&user), [(1, 1)]);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn taken_over_whatever_the_share() {
        let users = users(3);
        let [user, other] = [1, 2].map(|uid| users.user(uid));
        let _own = charge(&user, &user).unwrap();
        assert!(charge(&user, &other).is_err());

        // An object that another instance of the bus handed over counts, as any other, beyond the
        // share of `other`.
        {
            let taken_over = user.charge_taken_over(other.uid(), objects(1));
            assert_eq!(taken_over.actor(), 2);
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
        let user = Users::new(amounts(100, 1)).user(1);
        let used = || user.0.balance.borrow().used;
        let _first = user.charge(&user, amounts(40, 1)).unwrap();

        // There are bytes left, but no file descriptors.
        let error = user.charge(&user, amounts(40, 1)).unwrap_err();
        assert_eq!(error.resource, Resource::Fds);
        assert_eq!(used(), amounts(40, 1));
        // File descriptors don't matter to a charge that has none.
        {
            let _second = user.charge(&user, amounts(60, 0)).unwrap();
            assert_eq!(used(), amounts(100, 1));
        }
        assert_eq!(used(), amounts(40, 1));
    }

    /// The bus refuses a charge, too, if the user would then have more than a `usize` holds. It
    /// still tells how much less it would have to keep.
    #[test]
    fn more_than_a_usize_holds() {
        let user = users(usize::MAX).user(1);
        let _most = user.charge(&user, objects(usize::MAX)).unwrap();

        assert!(charge(&user, &user).is_err());
        assert_eq!(shares(&user), [(1, usize::MAX)]);
        assert_eq!(user.shortage(objects(1)), objects(1));

        let mut sum = objects(usize::MAX);
        sum += objects(1);
        assert_eq!(sum, objects(usize::MAX));
    }

    /// The shortage is how much less the bus has to keep before a charge fits. No resource matters
    /// that the charge has nothing of.
    #[test]
    fn shortage_of_room() {
        for last in [amounts(1, 0), amounts(0, 1)] {
            let users = Users::new(amounts(100, 5));
            let user = users.user(1);
            let mut kept = user.charge(&user, amounts(90, 4)).unwrap();
            assert_eq!(user.shortage(amounts(10, 1)), Resources::NONE);

            users.set_max(amounts(100, 2));
            assert_eq!(user.shortage(amounts(10, 0)), Resources::NONE);
            let more = amounts(40, 1);
            let mut shortage = user.shortage(more);
            assert_eq!(shortage, amounts(30, 3));
            shortage -= last;
            kept.release(shortage);
            assert!(user.charge(&user, more).is_err());
            kept.release(last);
            assert!(user.charge(&user, more).is_ok());
        }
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
        assert!(user.charge(&first, Resources::bytes(51)).is_err());
        assert!(user.charge(&first, Resources::bytes(50)).is_ok());
        // With another user that has only an object, it gets a third.
        let _object = charge(&user, &second).unwrap();
        assert!(user.charge(&first, Resources::bytes(34)).is_err());
        assert!(user.charge(&first, Resources::bytes(33)).is_ok());
    }

    /// Only the first refusal counts as such, until the bus keeps nothing on behalf of the user any
    /// more. As long as it keeps nothing, each refusal does.
    #[test]
    fn first_refusal() {
        let user = users(1).user(1);

        for _ in 0..2 {
            let _own = charge(&user, &user).unwrap();
            assert!(!user.0.balance.borrow().shares[&1].refused);
            assert!(charge(&user, &user).is_err());
            assert!(!user.0.balance.borrow_mut().is_first_refusal(1));
            assert!(user.0.balance.borrow_mut().is_first_refusal(2));
            assert!(user.0.balance.borrow_mut().is_first_refusal(2));
        }
    }

    /// The bus lets go of what it can before it refuses a charge, and only then. It only refuses if
    /// that doesn't make enough room.
    #[test]
    fn room_before_a_refusal() {
        // What the bus can let go of.
        let unneeded = Rc::new(RefCell::new(Vec::new()));
        let users = Users::with_make_room(objects(2), {
            let unneeded = unneeded.clone();
            move || unneeded.borrow_mut().clear()
        });
        let user = users.user(1);

        unneeded.borrow_mut().extend(charge(&user, &user));
        let _first = charge(&user, &user).unwrap();
        assert_eq!(shares(&user), [(1, 2)]);

        let _second = charge(&user, &user).unwrap();
        assert!(unneeded.borrow().is_empty());
        assert_eq!(shares(&user), [(1, 2)]);
        assert!(!user.0.balance.borrow().shares[&1].refused);

        assert!(charge(&user, &user).is_err());
        assert!(user.0.balance.borrow().shares[&1].refused);
    }

    /// A message has the signature of its body in a parsed form as well, which takes much more
    /// memory than the signature itself.
    #[test]
    fn message_with_a_long_signature() {
        let body = (0..255)
            .fold(Structure::builder(), |body, _| body.add_field(0u8))
            .build()
            .unwrap();
        let msg = Message::signal("/", "org.busd.Test", "Sent")
            .build(&body)
            .unwrap();
        let parsed = 255 * size_of::<Signature>();

        assert!(Resources::of(&msg, &msg.header()).num_bytes > msg.data().len() + parsed);
    }

    /// The accounts of users that may each have `max` objects.
    fn users(max: usize) -> Users {
        Users::new(objects(max))
    }

    /// This many bytes and file descriptors.
    fn amounts(num_bytes: usize, num_fds: usize) -> Resources {
        Resources {
            num_bytes,
            num_fds,
            ..Resources::NONE
        }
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
        std::iter::from_fn(|| charge(user, actor).ok()).collect()
    }

    /// Charge an object to `user` on behalf of `actor`, if it may have one more.
    fn charge(user: &User, actor: &User) -> Result<Charge, QuotaExceeded> {
        user.charge(actor, objects(1))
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
