use std::{
    future::{poll_fn, Future},
    pin::pin,
    task::Poll,
    time::{Duration, Instant},
};

use futures_util::future::{select, Either};
use zbus::{
    names::{OwnedUniqueName, UniqueName},
    Message,
};
use zruntime::{yield_now, EventListener};

use super::{pending_calls::PendingCall, Peers};
use crate::{
    connection::Reader,
    debug, fdo,
    name_registry::NameOwnerChanged,
    peer::{unique_name, Invalid, Monitor, Peer, Stream, BUS_ID},
    trace, warn,
};

impl Peers {
    /// Serve the peer represented by `served`, whose messages come from `peer_stream`, until the
    /// peer goes. Then serve the monitor that it becomes, if it becomes one.
    pub(super) async fn serve_peer(
        self,
        mut peer_stream: Stream,
        mut cancellation_listener: EventListener,
        served: Served,
    ) {
        let mut turn = self.inner.turns.start();
        // Whether the peer became a monitor, or the bus pauses to hand over, rather than the peer
        // went.
        let canceled = loop {
            // The peer may send messages as fast as the bus forwards them. The bus takes none of
            // them before the peer has its turn, so that it holds none while the peer waits. If the
            // peer has sent nothing more, it doesn't wait for a turn.
            if turn.is_over() && peer_stream.has_input() {
                turn.wait_for_next().await;
            }
            let mut waited = false;
            let msg = {
                let mut next = pin!(peer_stream.next());
                let next = poll_fn(|cx| {
                    let next = next.as_mut().poll(cx);
                    waited |= next.is_pending();

                    next
                });
                match select(cancellation_listener, next).await {
                    Either::Left(_) => break true,
                    Either::Right((None, _)) => break false,
                    Either::Right((Some(msg), listener)) => {
                        cancellation_listener = listener;

                        msg
                    }
                }
            };
            if waited {
                turn = self.inner.turns.start();
            }
            let mut batch = Batch::new(msg, &mut peer_stream);
            let to_bus = self.forward(&served, &mut batch);
            let Batch {
                violation, ended, ..
            } = batch;
            if let Some((call, charge)) = to_bus {
                self.inner.itself.calls.answer(call, charge).await;
                // The other clients had their turns meanwhile.
                turn = self.inner.turns.start();
            }
            if let Some(violation) = violation {
                warn!("Disconnecting `{}`, as {violation}", served.unique_name);
                self.disconnect(&served.unique_name);

                break false;
            }
            if ended {
                break false;
            }
        };
        // If the peer went, this lets go of its reader. The clean-up after the peer can take a
        // while.
        let reader = canceled.then(|| peer_stream.into_inner());
        if let Some(reader) = reader {
            self.serve_on(reader, served.unique_name).await;

            return;
        }
        trace!("Peer `{}` disconnected", served.unique_name);

        self.release_most_names(&served.unique_name).await;
        // Stream is done means the peer disconnected, unless the peer sent a message that gets it
        // disconnected. Remove it from the list of peers, or from that of the monitors if it became
        // one meanwhile. That closes its connection, once the peer took what is left to write to
        // it.
        let names_changes = {
            let mut routing = self.routing_mut();
            if routing.remove_client(&served.unique_name) {
                let names = &mut routing.name_registry;
                let mut names_changes = names.release_all(served.unique_name.inner().clone());
                names_changes.push(NameOwnerChanged::vanished(served.unique_name));

                Some(names_changes)
            } else {
                // The bus cleaned up after the peer as it turned it into a monitor, and sent the
                // signals then.
                None
            }
        };
        // A pause waits for the client no more.
        #[cfg(target_os = "linux")]
        self.inner.paused_changed.notify(usize::MAX);

        let Some(names_changes) = names_changes else {
            return;
        };
        // A hand-over waits for the rest of the clean-up.
        let _chore = self.inner.chores.start();
        self.signal_name_changes(&names_changes);
        self.end_calls_of(served.id).await;
    }

    /// Release the names of the peer `unique_name` that goes, a few at a time, but for the last
    /// few.
    ///
    /// The other clients have their turns meanwhile, however many names the peer has. The peer
    /// still has the names that are left, as if it released the others itself. So each name has an
    /// owner that the bus knows, and the signals tell of each change as it happens.
    async fn release_most_names(&self, unique_name: &OwnedUniqueName) {
        loop {
            let changes = {
                let names = &mut self.routing_mut().name_registry;
                if names.names_of(unique_name).len() <= MAX_BATCH {
                    return;
                }

                names.release_some(unique_name, MAX_BATCH)
            };
            self.signal_name_changes(&changes);
            yield_now().await;
        }
    }

    /// Go on with the peer `unique_name`, whose messages `reader` reads, now that the task that
    /// served it was canceled: serve the monitor that it became, unless the bus pauses to hand
    /// over, which takes the reader back.
    async fn serve_on(self, reader: Reader, unique_name: OwnedUniqueName) {
        let Some((reader, listener)) = self.monitor_to_serve(reader, &unique_name) else {
            return;
        };

        self.serve_monitor(reader, listener, unique_name).await;
    }

    /// What the task that served the peer `unique_name`, whose messages `reader` reads, serves the
    /// monitor that the peer became with: `reader`, and the listener of the cancellation of the
    /// task, taken in the same borrow of the routing as the look at whether the bus pauses, so that
    /// the task hears of any pause that it missed. Nothing if the peer is gone, or if the bus
    /// pauses to hand over, which takes `reader` back, as it does if the peer is still one.
    fn monitor_to_serve(
        &self,
        reader: Reader,
        unique_name: &OwnedUniqueName,
    ) -> Option<(Reader, EventListener)> {
        let mut guard = self.routing_mut();
        let routing = &mut *guard;
        #[cfg(target_os = "linux")]
        if let Some(peer) = routing.peers.get_mut(unique_name) {
            *peer.client_mut().paused() = Some(reader);
            self.inner.paused_changed.notify(usize::MAX);

            return None;
        }
        let monitor = routing.monitors.get_mut(unique_name)?;
        #[cfg(target_os = "linux")]
        if routing.handing_over {
            *monitor.client_mut().paused() = Some(reader);
            self.inner.paused_changed.notify(usize::MAX);

            return None;
        }

        Some((reader, monitor.client().listen_cancellation()))
    }

    /// Serve the monitor `unique_name`, whose messages `reader` reads, until it goes, or until the
    /// bus pauses to hand over, which `cancellation_listener` tells.
    ///
    /// A monitor is to send nothing, so it gets disconnected as soon as it sends anything.
    pub(super) async fn serve_monitor(
        self,
        mut reader: Reader,
        cancellation_listener: EventListener,
        unique_name: OwnedUniqueName,
    ) {
        let msg = match select(cancellation_listener, pin!(reader.next())).await {
            Either::Left(_) => None,
            Either::Right((msg, _)) => Some(msg),
        };
        let Some(msg) = msg else {
            // The bus pauses to hand over, which takes the reader back, unless it let go of the
            // monitor.
            #[cfg(target_os = "linux")]
            if let Some(monitor) = self.routing_mut().monitors.get_mut(&unique_name) {
                *monitor.client_mut().paused() = Some(reader);
                self.inner.paused_changed.notify(usize::MAX);
            }

            return;
        };
        if let Some(msg) = msg {
            match msg {
                Ok(_) => warn!("Monitor {unique_name} sent a message, which is against the rules."),
                Err(e) => warn!("Failed to read from the monitor {unique_name}: {e}"),
            }
            self.disconnect(&unique_name);
        }
        // Removing the monitor, and letting go of its reader, close its connection, once the
        // monitor took what is left to write to it.
        self.routing_mut().remove_client(&unique_name);
        // A pause waits for the monitor no more.
        #[cfg(target_os = "linux")]
        self.inner.paused_changed.notify(usize::MAX);
        debug!("Monitor {} disconnected", unique_name);
    }

    /// End the calls of the client numbered `id`, which is no peer any more: those that waited for
    /// its replies, and those that it made.
    ///
    /// The bus ends a few of them at a time. The other clients have their turns meanwhile.
    pub(super) async fn end_calls_of(self, id: usize) {
        let mut calls = self.routing_mut().pending_calls.remove_peer(id);
        loop {
            let mut batch: Vec<_> = calls.by_ref().take(MAX_BATCH).collect();
            if batch.is_empty() {
                return;
            }
            {
                let mut routing = self.routing_mut();
                // This takes the record of every call away. A call without a record ended
                // meanwhile, such as because its caller went too. Nobody is left to take the
                // errors for the calls that the client made.
                batch.retain(|call| routing.pending_calls.remove(call) && call.caller != id);
            }
            self.fail_calls(&batch);
            yield_now().await;
        }
    }

    /// Signal `changes`, changes of the owners of names, in order.
    pub(super) fn signal_name_changes(&self, changes: &[NameOwnerChanged]) {
        // The signals take a lot more memory than the changes. So the bus has those of a few
        // changes at a time.
        for changes in changes.chunks(MAX_BATCH) {
            match fdo::name_change_signals(changes) {
                Ok(signals) => self.send_from_bus(&signals),
                Err(e) => warn!("Failed to signal that names changed owners: {e}"),
            }
        }
    }

    /// Answer `calls` with errors. They waited for the replies of peers that are gone.
    ///
    /// Those replies won't come any more. An error spares the callers the wait for them.
    /// dbus-broker does the same.
    pub(super) fn fail_calls(&self, calls: &[PendingCall]) {
        // The errors take a lot more memory than the calls. So the bus has those of a few calls at
        // a time.
        for calls in calls.chunks(MAX_BATCH) {
            let errors = calls.iter().map(PendingCall::no_reply);
            match errors.collect::<zbus::Result<Vec<_>>>() {
                Ok(errors) => self.send_from_bus(&errors),
                Err(e) => warn!("Failed to answer calls that waited on peers that went: {e}"),
            }
        }
    }

    /// Close the connection of the client `unique_name`, a peer or a monitor, right away: what is
    /// left to write to it goes nowhere.
    fn disconnect(&self, unique_name: &OwnedUniqueName) {
        let routing = self.routing();
        let peer = routing.peers.get(unique_name).map(Peer::client);
        let client = peer.or_else(|| routing.monitors.get(unique_name).map(Monitor::client));
        if let Some(client) = client {
            client.connection().close();
        }
    }
}

/// What the task that serves a peer keeps of the peer: see [`Peers::serve_peer`].
#[derive(Debug)]
pub(super) struct Served {
    pub(super) unique_name: OwnedUniqueName,
    /// The number of the peer.
    pub(super) id: usize,
}

impl Served {
    /// What the task that serves `peer` keeps of it.
    pub(super) fn new(peer: &Peer) -> Self {
        Self {
            unique_name: peer.client().unique_name().clone(),
            id: peer.client().id(),
        }
    }

    /// The bus itself, as the sender of its own messages.
    pub(super) fn bus() -> Self {
        Self {
            unique_name: UniqueName::from_static_str_unchecked(fdo::BUS_NAME).into(),
            id: BUS_ID,
        }
    }
}

/// A batch of the messages of a peer: the first, and those that the peer sent after it, as far as
/// they are here already.
///
/// The batch takes each message from the peer only as the bus asks for it. It ends once it has
/// reached [`MAX_BATCH`], [`MAX_BATCH_BYTES`] or [`MAX_BATCH_TIME`].
struct Batch<'s> {
    stream: &'s mut Stream,
    /// The first message, until the batch yields it.
    first: Option<Result<Message, Invalid>>,
    start: Instant,
    num_msgs: usize,
    num_bytes: usize,
    /// What is wrong with the message that ended the batch, if the bus has to disconnect the peer
    /// for it.
    violation: Option<Invalid>,
    /// Whether the peer went, so that nothing comes after the batch.
    ended: bool,
}

impl<'s> Batch<'s> {
    /// The batch that starts with `first`, the last message that `stream` yielded.
    fn new(first: Result<Message, Invalid>, stream: &'s mut Stream) -> Self {
        Self {
            stream,
            first: Some(first),
            start: Instant::now(),
            num_msgs: 0,
            num_bytes: 0,
            violation: None,
            ended: false,
        }
    }

    /// The next message, valid or not, if the batch goes on.
    fn next_message(&mut self) -> Option<Result<Message, Invalid>> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        if self.num_msgs == MAX_BATCH
            || self.num_bytes >= MAX_BATCH_BYTES
            || self.start.elapsed() >= MAX_BATCH_TIME
        {
            return None;
        }
        match self.stream.try_next() {
            Poll::Ready(msg) => {
                self.ended = msg.is_none();

                msg
            }
            Poll::Pending => None,
        }
    }
}

impl Iterator for Batch<'_> {
    type Item = Message;

    fn next(&mut self) -> Option<Message> {
        loop {
            let msg = self.next_message()?;
            self.num_msgs += 1;
            match msg {
                Ok(msg) => {
                    self.num_bytes += msg.data().len();

                    return Some(msg);
                }
                Err(Invalid::Dropped(e)) => debug!("{e}"),
                Err(invalid) => {
                    self.violation = Some(invalid);

                    return None;
                }
            }
        }
    }
}

/// How many messages of a peer the bus forwards in one batch, at most.
pub const MAX_BATCH: usize = 16;

/// How many bytes of a peer's messages a batch takes before it ends.
///
/// A batch ends with the message that brings it to this or more, so its messages before the last
/// come to less than this. The turn of a peer only ends between two batches. So this keeps a peer
/// that sends large messages from holding the others up for long. Messages of up to 1 KiB still go
/// up to [`MAX_BATCH`] in a batch.
pub const MAX_BATCH_BYTES: usize = 16 * 1024;

/// How long a batch of a peer's messages takes before it ends.
///
/// A batch ends with the message that the bus is at by then. Some messages take the bus long, such
/// as a signal that it matches against many rules. Most batches take less than this, so they stay
/// whole.
const MAX_BATCH_TIME: Duration = Duration::from_micros(250);

impl PendingCall {
    /// The `NoReply` error, from the bus, to the call, as dbus-broker sends to each call that waits
    /// on a peer that goes.
    fn no_reply(&self) -> zbus::Result<Message> {
        // The bus doesn't keep the calls themselves. The error needs only the caller and the serial
        // of a call.
        let caller = unique_name(self.caller);

        Message::error_for_serial(caller, self.serial, "org.freedesktop.DBus.Error.NoReply")
            .sender(fdo::BUS_NAME)
            .build(&"Remote peer disconnected")
    }
}
