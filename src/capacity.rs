//! How collections give back the room that they no longer need.

/// The capacity that a collection of `len` items should shrink to from `capacity`, or `None` if it
/// should stay as it is.
///
/// A [`Vec`], a [`VecDeque`] or a [`HashMap`] keeps all of its room as its items go. The bus
/// charges its users for the items alone. So a collection that a client can fill has to shrink
/// after a burst of items.
///
/// A collection with room for more than 4 times its items should shrink to twice its items. It then
/// grows or shrinks again only after many more changes. So a change costs little on average. A
/// collection with room for 64 items or fewer stays as it is.
///
/// [`VecDeque`]: std::collections::VecDeque
/// [`HashMap`]: std::collections::HashMap
pub(crate) fn shrunk(capacity: usize, len: usize) -> Option<usize> {
    let len = len.max(FEW);

    (capacity > 4 * len).then_some(2 * len)
}

/// A collection of fewer items than this has the room that one of this many has.
const FEW: usize = 16;

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// A queue gives most of its room back as its items go. It never has room for more than 4 times
    /// its items, but for the room that it always keeps.
    #[test]
    fn queue_that_gets_shorter() {
        let mut queue: VecDeque<_> = (0..10_000).collect();
        let mut num_shrunk = 0;
        while queue.pop_front().is_some() {
            if let Some(capacity) = shrunk(queue.capacity(), queue.len()) {
                queue.shrink_to(capacity);
                num_shrunk += 1;
            }
            assert!(queue.capacity() <= (4 * queue.len()).max(64), "{queue:?}");
        }

        // Each time halves the room at least.
        assert!(num_shrunk <= 10, "the queue shrunk {num_shrunk} times");
    }

    /// A few items never have a collection shrink, so it doesn't allocate again and again.
    #[test]
    fn little_room_stays() {
        assert_eq!(shrunk(64, 0), None);
        assert_eq!(shrunk(65, 0), Some(32));
        assert_eq!(shrunk(400, 100), None);
        assert_eq!(shrunk(401, 100), Some(200));
    }
}
