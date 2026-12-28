#[cfg(target_os = "linux")]
use std::mem;
use std::{
    collections::{hash_map::Entry, HashMap},
    num::NonZeroU32,
};

use foldhash::fast::RandomState;

use crate::{
    capacity,
    peer::Peer,
    user::{Charge, QuotaExceeded, Resources},
};

/// The method calls that wait for replies.
///
/// The bus records each call that expects a reply as it passes the call on to its callee, as
/// dbus-broker does, and only passes on a reply, or an error, that takes the record of a call away:
/// one from the callee, to the caller, whose reply serial is the serial of the call. So a peer
/// can't pass a reply of its own off as the reply to a call that another peer made of a third one,
/// which a caller that tells replies apart by their serial alone would take it for. The records
/// also let the bus answer the calls that wait on a peer that goes, with an error.
///
/// As in dbus-broker, each record is charged to the user of the callee, on behalf of the user of
/// the caller, for as long as it is kept. So a caller can't have the bus keep records without end,
/// of calls to a peer that never answers. The bus keeps no records of the calls to itself, which it
/// answers itself, as they come in, as dbus-broker keeps none.
///
/// The caller and the callee of each call are both peers. Once a peer went, or became a monitor,
/// the bus removes the records of the peer, a few at a time.
///
/// Each peer has its own records, by its number, of the calls that it made and of those to it. So
/// the bus finds the calls of a peer without a look at the others.
///
/// The records are hashed with foldhash rather than with the SipHash of the standard library, which
/// takes several times as long to hash their keys. A caller picks the serials of its calls, but
/// foldhash is seeded at random, so that it can't pick serials whose hashes collide.
#[derive(Debug, Default)]
pub(super) struct PendingCalls(HashMap<usize, CallsOfPeer, RandomState>);

impl PendingCalls {
    /// Record the call with `serial` that `caller` makes to `callee`, and return the record. The
    /// bus charges it to the user of `callee`, on behalf of the user of `caller`.
    ///
    /// # Errors
    ///
    /// Fails if a call of `caller` to `callee` with the same serial waits already. Otherwise, it
    /// fails if the bus keeps as much for the user of `callee`, on behalf of that of `caller`, as
    /// it may. dbus-broker looks at the two in this order too.
    pub(super) fn add(
        &mut self,
        caller: &Peer,
        callee: &Peer,
        serial: NonZeroU32,
    ) -> Result<PendingCall, Refusal> {
        let call = PendingCall::new(caller, callee, serial);
        let Entry::Vacant(record) = self.calls_of(call.callee).received.entry(call) else {
            return Err(Refusal::SerialPending);
        };
        record.insert(callee.user().charge(caller.user(), Self::RESOURCES)?);
        self.add_made(call);

        Ok(call)
    }

    /// Record the call of `caller` to `callee` with `serial`, which another instance of the bus
    /// handed over. The bus charges it to the user of `callee`, on behalf of the user of `caller`,
    /// whatever the quota of the user of `callee`: that instance kept all of the records that it
    /// handed over at once.
    #[cfg(target_os = "linux")]
    pub(super) fn take_over(&mut self, caller: &Peer, callee: &Peer, serial: NonZeroU32) {
        let charge = callee
            .user()
            .charge_taken_over(caller.uid(), Self::RESOURCES);
        let call = PendingCall::new(caller, callee, serial);
        self.calls_of(call.callee).received.insert(call, charge);
        self.add_made(call);
    }

    /// Take the record of `call` away from its caller and from its callee. This is `true` if either
    /// of them had it.
    pub(super) fn remove(&mut self, call: &PendingCall) -> bool {
        let caller = self.0.get_mut(&call.caller);
        let made = caller.and_then(|calls| take_out(&mut calls.made, call));
        let callee = self.0.get_mut(&call.callee);
        let received = callee.and_then(|calls| take_out(&mut calls.received, call));

        made.is_some() || received.is_some()
    }

    /// Take the records of the peer numbered `id` away, and return its calls: those to it, and
    /// those that it made.
    ///
    /// The peers at the other end of these calls keep their records of them, until
    /// [`PendingCalls::remove`] takes those away.
    pub(super) fn remove_peer(&mut self, id: usize) -> impl Iterator<Item = PendingCall> {
        let CallsOfPeer { received, made } = self.0.remove(&id).unwrap_or_default();

        received.into_keys().chain(made.into_keys())
    }

    /// Take all of the records away.
    #[cfg(target_os = "linux")]
    pub(super) fn take(&mut self) -> impl Iterator<Item = PendingCall> {
        let calls = mem::take(self).0.into_values();

        calls.flat_map(|calls| calls.received.into_keys())
    }

    /// Record `call` with its caller too. A caller that calls itself has the record already, as the
    /// callee.
    fn add_made(&mut self, call: PendingCall) {
        if call.caller != call.callee {
            self.calls_of(call.caller).made.insert(call, ());
        }
    }

    /// The calls of the peer numbered `id`.
    fn calls_of(&mut self, id: usize) -> &mut CallsOfPeer {
        self.0.entry(id).or_default()
    }

    /// What the bus keeps for each call: an object, and about as much memory as this.
    const RESOURCES: Resources = Resources {
        num_bytes: 256,
        num_objects: 1,
        ..Resources::NONE
    };
}

/// The calls of a peer that wait for their replies.
#[derive(Debug, Default)]
struct CallsOfPeer {
    /// The calls to the peer, including its calls to itself, and what the bus keeps for each.
    received: Calls<Charge>,
    /// The calls that the peer made to others.
    made: Calls<()>,
}

/// A table of calls.
type Calls<T> = HashMap<PendingCall, T, RandomState>;

/// Take `call` out of `calls`, if it's there.
fn take_out<T>(calls: &mut Calls<T>, call: &PendingCall) -> Option<T> {
    let record = calls.remove(call);
    if let Some(capacity) = capacity::shrunk(calls.capacity(), calls.len()) {
        calls.shrink_to(capacity);
    }

    record
}

/// A method call that waits for its reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PendingCall {
    /// The number of the caller, [`Client::id`](crate::peer::Client::id).
    pub(super) caller: usize,
    /// The number of the callee, as that of the caller.
    pub(super) callee: usize,
    /// The serial of the call.
    pub(super) serial: NonZeroU32,
}

impl PendingCall {
    /// The call of `caller` to `callee` with `serial`.
    fn new(caller: &Peer, callee: &Peer, serial: NonZeroU32) -> Self {
        Self {
            caller: caller.client().id(),
            callee: callee.client().id(),
            serial,
        }
    }
}

/// Why the bus can't record a call as one that waits for its reply, and refuses the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A call of the same caller with the same serial waits on the callee already.
    SerialPending,
    /// The bus keeps as much for the user of the callee, on behalf of that of the caller, as it
    /// may already.
    QuotaExceeded(QuotaExceeded),
}

impl From<QuotaExceeded> for Refusal {
    fn from(error: QuotaExceeded) -> Self {
        Self::QuotaExceeded(error)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::user::Users;

    /// A peer goes along with the calls that it made and those to it. The bus gets each of them
    /// once. The peers at the other end of these calls have them until the bus takes them away. The
    /// calls between other peers stay.
    #[test]
    fn calls_of_a_peer_that_goes() {
        let others = [call(1, 3, 1), call(3, 1, 7), call(3, 4, 1), call(4, 3, 1)];
        let made = [call(2, 1, 1), call(2, 2, 1), call(2, 3, 1)];
        let received = [call(1, 2, 1), call(2, 2, 1), call(3, 2, 7)];
        let mut calls = pending(others.iter().chain(&made).chain(&received));

        let of_peer: Vec<_> = calls.remove_peer(2).collect();
        // One of the calls is both to the peer and from it.
        assert_eq!(of_peer.len(), made.len() + received.len() - 1);
        let of_peer: HashSet<_> = of_peer.into_iter().collect();
        assert_eq!(of_peer, made.into_iter().chain(received).collect());
        assert_eq!(calls.remove_peer(2).count(), 0);
        for call in &of_peer {
            // The peer had both ends of its calls to itself.
            assert_eq!(calls.remove(call), call.caller != call.callee, "{call:?}");
            assert!(!calls.remove(call), "{call:?}");
        }

        for call in &others {
            assert!(calls.remove(call), "{call:?}");
        }
        for calls in calls.0.into_values() {
            assert!(calls.made.is_empty() && calls.received.is_empty());
        }
    }

    /// The tables give back the room of a burst of calls as the calls end.
    #[test]
    fn room_of_a_burst_of_calls() {
        let burst: Vec<_> = (1..=1000).map(|serial| call(1, 2, serial)).collect();
        let mut calls = pending(&burst);
        let room =
            |calls: &PendingCalls| [calls.0[&1].made.capacity(), calls.0[&2].received.capacity()];
        assert!(room(&calls).iter().all(|room| *room >= burst.len()));

        for call in &burst {
            assert!(calls.remove(call), "{call:?}");
        }

        assert!(room(&calls).iter().all(|room| *room < 100));
    }

    /// The call with `serial` of the peer numbered `caller` to the one numbered `callee`.
    fn call(caller: usize, callee: usize, serial: u32) -> PendingCall {
        PendingCall {
            caller,
            callee,
            serial: NonZeroU32::new(serial).unwrap(),
        }
    }

    /// The records of `calls`, each an object of the same user.
    fn pending<'c>(calls: impl IntoIterator<Item = &'c PendingCall>) -> PendingCalls {
        let user = Users::new(Resources::MAX_PER_USER).user(1);
        let mut pending = PendingCalls::default();
        for call in calls {
            let charge = user.charge(&user, PendingCalls::RESOURCES).unwrap();
            pending.calls_of(call.callee).received.insert(*call, charge);
            pending.add_made(*call);
        }

        pending
    }
}
