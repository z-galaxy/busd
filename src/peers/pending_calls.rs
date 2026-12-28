#[cfg(target_os = "linux")]
use std::mem;
use std::{
    collections::{hash_map::Entry, HashMap},
    num::NonZeroU32,
};

use zbus::Message;

use crate::{
    peer::Peer,
    user::{Charge, Resources, Users},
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
/// Each record is an object that the bus keeps for the user of the callee, on behalf of the user of
/// the caller, as with dbus-broker, for as long as it is kept, so that a caller can't have the bus
/// keep records without end, of calls to a peer that never answers. The bus keeps no records of
/// the calls to itself, which it answers itself, as they come in, as dbus-broker keeps none.
///
/// The caller and the callee of each call are both peers: the bus removes the records of a peer
/// along with the peer, whether the peer goes or becomes a monitor.
///
/// The records are hashed with foldhash rather than with the SipHash of the standard library, which
/// takes several times as long to hash their keys. A caller picks the serials of its calls, but
/// foldhash is seeded at random, so that it can't pick serials whose hashes collide.
#[derive(Debug, Default)]
pub(super) struct PendingCalls(HashMap<PendingCall, Charge, foldhash::fast::RandomState>);

impl PendingCalls {
    /// Record `call`, which `caller` makes to `callee`. The bus charges it to the user of `callee`
    /// among `users`, on behalf of the user of `caller`.
    ///
    /// The bus refuses the call, for the first of these reasons that holds, in the order that
    /// dbus-broker looks at them: a call of `caller` to `callee` with the same serial waits
    /// already, the user of `caller` has as many of the objects of the user of `callee` as it may,
    /// or `callee` can't take the file descriptors of the call.
    pub(super) fn add(
        &mut self,
        users: &Users,
        caller: &Peer,
        callee: &Peer,
        call: &Message,
    ) -> Result<(), Refusal> {
        let serial = call.primary_header().serial_num();
        let Entry::Vacant(record) = self.0.entry(PendingCall::new(caller, callee, serial)) else {
            return Err(Refusal::SerialPending);
        };
        let charge = Charge::new(users, callee.uid(), caller.uid(), Resources::OBJECT)
            .ok_or(Refusal::QuotaExceeded)?;
        if !callee.client().connection().takes(call) {
            return Err(Refusal::UnexpectedFds);
        }
        record.insert(charge);

        Ok(())
    }

    /// Record the call of `caller` to `callee` with `serial`, which another instance of the bus
    /// handed over. The bus charges it to the user of `callee` among `users`, on behalf of the user
    /// of `caller`, whatever the quota of the user of `callee`: that instance kept all of the
    /// records that it handed over at once.
    #[cfg(target_os = "linux")]
    pub(super) fn take_over(
        &mut self,
        users: &Users,
        caller: &Peer,
        callee: &Peer,
        serial: NonZeroU32,
    ) {
        let charge = Charge::taken_over(users, callee.uid(), caller.uid(), Resources::OBJECT);
        self.0
            .insert(PendingCall::new(caller, callee, serial), charge);
    }

    /// Take the record of `call` away, if there is one, in which case it's `true`.
    pub(super) fn remove(&mut self, call: &PendingCall) -> bool {
        self.0.remove(call).is_some()
    }

    /// Take the records of the peer numbered `id` away, those of the calls that it made and those
    /// of the calls to it, and return the calls that other peers made to it.
    pub(super) fn remove_peer(&mut self, id: usize) -> Vec<PendingCall> {
        let waiting = self
            .0
            .extract_if(|call, _| call.caller == id || call.callee == id)
            .map(|(call, _)| call)
            .filter(|call| call.caller != id)
            .collect();
        // The table stays for as long as the bus runs, so it gives back the room that a burst of
        // calls took.
        self.0.shrink_to(2 * self.0.len());

        waiting
    }

    /// Take all of the records away.
    #[cfg(target_os = "linux")]
    pub(super) fn take(&mut self) -> impl Iterator<Item = PendingCall> {
        mem::take(&mut self.0).into_keys()
    }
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
    /// The user of the caller has as many of the objects of the user of the callee as it may
    /// already.
    QuotaExceeded,
    /// The call has file descriptors, and the callee didn't negotiate passing them.
    UnexpectedFds,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peer goes along with the calls that it made and those that wait on it, and only the
    /// latter are given back, but for those that it made itself. The calls between other peers
    /// stay.
    #[test]
    fn calls_of_a_peer_that_goes() {
        let call = |caller, callee| PendingCall {
            caller,
            callee,
            serial: NonZeroU32::MIN,
        };
        let mut calls = pending(&[call(1, 2), call(2, 1), call(3, 1), call(1, 1), call(2, 3)]);

        let mut waiting = calls.remove_peer(1);

        waiting.sort_by_key(|call| call.caller);
        assert_eq!(waiting, [call(2, 1), call(3, 1)]);
        assert!(calls.0.into_keys().eq([call(2, 3)]));
    }

    /// The table gives back the room of a burst of calls once the peer that made them goes.
    #[test]
    fn room_of_a_burst_of_calls() {
        let burst: Vec<_> = (1..=1000)
            .map(|serial| PendingCall {
                caller: 1,
                callee: 2,
                serial: NonZeroU32::new(serial).unwrap(),
            })
            .collect();
        let mut calls = pending(&burst);
        assert!(calls.0.capacity() >= burst.len());

        assert!(calls.remove_peer(1).is_empty());

        assert_eq!(calls.0.capacity(), 0);
    }

    /// The records of `calls`, each an object of the same user.
    fn pending(calls: &[PendingCall]) -> PendingCalls {
        let users = Users::new(Resources::MAX_PER_USER);

        PendingCalls(
            calls
                .iter()
                .map(|call| (*call, Charge::new(&users, 1, 1, Resources::OBJECT).unwrap()))
                .collect(),
        )
    }
}
