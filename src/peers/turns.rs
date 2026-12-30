use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use zruntime::yield_now;

/// The turns that clients take to have their messages forwarded.
///
/// The bus forwards the messages of one client at a time. If a client sends messages as fast as the
/// bus forwards them, the bus goes on with that client until its turn is over. Then the other
/// clients and the other tasks of the bus have their turns.
///
/// The clients that keep the bus busy like that share [`TURN_TIME`]. The more of them there are,
/// the shorter the turn of each is. So a client that sends a message now and then waits for about
/// that time.
///
/// The bus looks at the time of a turn only between two batches of messages. So a turn takes at
/// least a batch, and the last batch of a turn can end after the time. A batch ends early if its
/// messages take long. So the wait only gets longer if a single message takes long, or if a lot of
/// clients keep the bus busy.
///
/// The runtime can end a turn earlier. It has a task yield after a number of I/O operations.
#[derive(Debug, Default)]
pub(super) struct Turns {
    /// How many clients wait for their next turn, of those that keep the bus busy.
    num_waiting: Cell<u32>,
}

impl Turns {
    /// Start the turn of a client.
    pub(super) fn start(&self) -> Turn<'_> {
        Turn {
            turns: self,
            start: Instant::now(),
        }
    }

    /// Have each turn end after a batch of messages, as if very many clients kept the bus busy.
    #[cfg(test)]
    pub(super) fn shorten(&self) {
        self.num_waiting.set(u32::MAX / 2);
    }

    /// How long the turn of a client lasts while `num_waiting` others wait for theirs.
    fn time(&self) -> Duration {
        TURN_TIME / (self.num_waiting.get() + 1)
    }
}

/// The turn of a client: see [`Turns`].
#[derive(Debug)]
pub(super) struct Turn<'t> {
    turns: &'t Turns,
    start: Instant,
}

impl Turn<'_> {
    /// Whether the time of this turn is over.
    pub(super) fn is_over(&self) -> bool {
        self.start.elapsed() >= self.turns.time()
    }

    /// Let the others have their turns, and then start the next turn of the client.
    pub(super) async fn wait_for_next(&mut self) {
        let num_waiting = &self.turns.num_waiting;
        num_waiting.set(num_waiting.get() + 1);
        yield_now().await;
        num_waiting.set(num_waiting.get() - 1);
        self.start = Instant::now();
    }
}

/// After how long the turn of a client is over, if no other client keeps the bus busy.
///
/// Shorter turns would cost the clients time. The recipients of the messages, and the clients that
/// wait for their answers, would wake up for fewer messages at a time. Longer turns would hardly
/// save any time, and the others would wait longer.
const TURN_TIME: Duration = Duration::from_millis(2);

#[cfg(test)]
mod tests {
    use std::{pin::pin, task::Poll};

    use futures_util::poll;
    use ntest::timeout;

    use super::*;
    use crate::{
        bus::Bus,
        fdo::{BUS_NAME, PATH, PEER},
        testing::{unix_address, with},
    };

    /// The clients that keep the bus busy share the time of a turn, and each of them has a new turn
    /// after those of the others.
    #[test]
    fn busy_clients_share_the_time_of_a_turn() {
        crate::testing::block_on(async {
            let turns = Turns::default();
            assert_eq!(turns.time(), TURN_TIME);

            // Turns that are over.
            let start = Instant::now().checked_sub(TURN_TIME).unwrap();
            let [mut first, mut second] = [(); 2].map(|()| Turn {
                turns: &turns,
                start,
            });
            {
                let mut first = pin!(first.wait_for_next());
                assert!(poll!(&mut first).is_pending());
                assert_eq!(turns.time(), TURN_TIME / 2);
                let mut second = pin!(second.wait_for_next());
                assert!(poll!(&mut second).is_pending());
                assert_eq!(turns.time(), TURN_TIME / 3);

                first.await;
                second.await;
            }
            assert_eq!(turns.time(), TURN_TIME);
            assert!(first.start > start && second.start > start);
        });
    }

    /// A client that has sent nothing more waits for no turn, even if its last one is over.
    #[test]
    #[timeout(30000)]
    fn client_that_has_sent_nothing_more_waits_for_no_turn() {
        crate::testing::block_on(async {
            let bus = Bus::for_address(Some(&unix_address())).await.unwrap();
            with(bus, |bus| async move {
                let client = bus.connect().await?;
                let turns = &bus.peers().inner.turns;
                turns.shorten();
                let num_waiting = turns.num_waiting.get();

                let mut call =
                    pin!(client.call_method(Some(BUS_NAME), PATH, Some(PEER), "Ping", &()));
                loop {
                    let reply = poll!(&mut call);
                    assert_eq!(turns.num_waiting.get(), num_waiting);
                    if let Poll::Ready(reply) = reply {
                        reply?;

                        return Ok(());
                    }
                    yield_now().await;
                }
            })
            .await;
        });
    }
}
