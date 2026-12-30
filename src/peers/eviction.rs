//! Which clients the bus disconnects if it has no room for a message.

use crate::user::{Resource, Resources};

/// The clients to disconnect because the bus has no room for a message to `recipient`.
///
/// `others` are the other clients of the same user. Each client comes with what the messages for it
/// take up, as far as the bus frees that by disconnecting the client. For `recipient`, this
/// includes the new message. `shortage` is how much the bus has to free before the message fits.
/// `max` is how much the bus keeps for the user at most.
///
/// The clients of a user share what the bus may keep for the user. One of them that doesn't read
/// can use all of it up. So clients whose messages take up more than those for the recipient go in
/// its place, if that makes enough room. dbus-broker always disconnects the recipient instead.
///
/// The bus can run out of bytes, of file descriptors, or of both. What counts is the part of the
/// maximum that the messages for a client take up, of whichever ran out. If both did, the larger
/// part counts.
///
/// - Another client only goes if its part is larger than that of `recipient`.
/// - If one such client makes enough room, it goes alone, even if another one has a larger part. If
///   several would each make enough room, the one of them with the largest part goes.
/// - If no single one makes enough room, several go, and none that isn't needed.
/// - If all of them together don't make enough room, `recipient` goes alone. The bus needs no room
///   for the message then.
///
/// So this always picks at least one client.
pub(super) fn choose<T, I>(
    shortage: Resources,
    max: Resources,
    recipient: (T, Resources),
    others: I,
) -> Vec<(T, Resources)>
where
    I: IntoIterator<Item = (T, Resources)>,
{
    let part = |amounts: Resources| {
        Resource::ALL
            .into_iter()
            .filter(|&resource| shortage[resource] > 0)
            .map(|resource| amounts[resource] as f64 / max[resource] as f64)
            .fold(0.0, f64::max)
    };
    let part_of_recipient = part(recipient.1);
    let mut chosen: Vec<_> = others
        .into_iter()
        .filter(|(_, amounts)| part(*amounts) > part_of_recipient)
        .collect();
    let mut room = Resources::NONE;
    for (_, amounts) in &chosen {
        room += *amounts;
    }
    if chosen.is_empty() || !room.covers(shortage) {
        return vec![recipient];
    }

    // A client stays if the others make enough room without it. The ones with the smallest parts
    // come first, and the ones that make enough room alone come last.
    chosen.sort_by(|(_, a), (_, b)| part(*a).total_cmp(&part(*b)));
    chosen.sort_by_key(|(_, amounts)| amounts.covers(shortage));
    chosen.retain(|(_, amounts)| {
        let mut rest = room;
        rest -= *amounts;
        let stays = rest.covers(shortage);
        if stays {
            room = rest;
        }

        !stays
    });

    chosen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If the bus runs out of one resource, the client goes whose messages take up the most of it.
    #[test]
    fn one_resource() {
        let shortage = amounts(5, 0);
        let others = [amounts(20, 9), amounts(40, 0), amounts(30, 0)];

        assert_eq!(chosen(shortage, amounts(10, 0), &others), "B");
        assert_eq!(chosen(shortage, amounts(40, 0), &others), "R");
        assert_eq!(chosen(shortage, amounts(50, 0), &others), "R");
    }

    /// If the bus runs out of two resources, a client that makes enough room of both goes alone.
    /// The others stay, even if they take up a larger part of one.
    #[test]
    fn one_client_for_two_resources() {
        let recipient = amounts(6, 1);
        for others in [
            [amounts(1, 5), amounts(25, 2), amounts(20, 2)],
            // The other two make enough room together, and each has a larger part than the second.
            [amounts(5, 2), amounts(11, 1), amounts(4, 3)],
        ] {
            assert_eq!(chosen(amounts(6, 1), recipient, &others), "B");
        }
    }

    /// Several clients go if it takes that many. Of those, the ones whose messages take up the
    /// least stay.
    #[test]
    fn several_clients() {
        let recipient = amounts(6, 1);
        let one_resource_each = [amounts(1, 4), amounts(25, 0), amounts(1, 3), amounts(20, 0)];
        let hung = [amounts(9, 0), amounts(30, 0), amounts(8, 0), amounts(20, 0)];

        assert_eq!(chosen(amounts(6, 1), recipient, &one_resource_each), "AB");
        assert_eq!(chosen(amounts(50, 0), recipient, &hung), "BD");
        assert_eq!(chosen(amounts(51, 0), recipient, &hung), "ABD");
    }

    /// The recipient goes alone if the others don't make enough room, or if there is no shortage.
    #[test]
    fn not_enough_room() {
        // The bus frees no file descriptors by disconnecting the other client.
        assert_eq!(chosen(amounts(1, 1), amounts(1, 1), &[amounts(90, 0)]), "R");
        // A reload lowered the maximum.
        assert_eq!(chosen(amounts(0, 3), amounts(1, 1), &[amounts(1, 2)]), "R");
        assert_eq!(
            chosen(Resources::NONE, amounts(1, 1), &[amounts(1, 2)]),
            "R"
        );
    }

    /// A client whose messages take up a large part of one resource goes before one that only has a
    /// little more of another resource.
    #[test]
    fn largest_part_of_a_maximum() {
        for (most, other) in [
            (amounts(60, 1), amounts(1, 2)),
            (amounts(1, 6), amounts(20, 1)),
        ] {
            assert_eq!(chosen(amounts(1, 1), most, &[other]), "R");
            assert_eq!(chosen(amounts(1, 1), other, &[most]), "A");
        }
    }

    /// The names of the clients that go. The recipient is `R`, and the others are `A`, `B` and so
    /// on. The bus keeps up to 100 bytes and 10 file descriptors.
    fn chosen(shortage: Resources, recipient: Resources, others: &[Resources]) -> String {
        let others = ('A'..).zip(others.iter().copied());
        let mut names: Vec<_> = choose(shortage, amounts(100, 10), ('R', recipient), others)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort_unstable();

        names.into_iter().collect()
    }

    /// This many bytes and file descriptors.
    fn amounts(num_bytes: usize, num_fds: usize) -> Resources {
        Resources {
            num_bytes,
            num_fds,
            ..Resources::NONE
        }
    }
}
