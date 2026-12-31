use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{fs::MetadataExt, net},
    },
    rc::Rc,
    slice,
    time::Duration,
};

use futures_util::FutureExt;
use ntest::timeout;

use super::*;
use crate::{
    connection::{
        read::{fds_dropped_error, Unread},
        tests::{
            assert_read_end_closed, at_the_fd_limit, concat, fd_pair, fill, halves, halves_of,
            is_io_error, long_signal_with_fds, name, next, pair, poll_once, queue, read_exact,
            read_fill, read_to_end, reader_of, recv_exact, send, send_raw, signal, signal_with_fds,
            uid, user, write_all,
        },
        write::Chunk,
        Connection,
    },
    runtime,
    testing::{in_own_process, within, WAIT},
    user::{Resources, User, Users},
};

/// A hand-over goes through its record and its file descriptors whole: the socket, whether the
/// client passes FDs, what the bus read and didn't take, what is left to write, and how many FDs
/// the client may have yet to read. The unread bytes run from the start of a message. What is left
/// to write is the rest of a message, and whole messages with their FDs. With each part of what the
/// bus has yet to deliver goes the uid of the user that the bus keeps it on behalf of.
#[test]
fn records_go_through_whole() {
    let pairs: Vec<_> = (0..4).map(|_| fd_pair()).collect();
    let theirs = |i: usize| &pairs[i].1;
    let long = signal(10_000, 1);
    let mut partly = concat(&[signal(10, 2), signal_with_fds(&[theirs(0)])]);
    partly.extend_from_slice(&signal(100, 3).data().bytes()[..30]);
    let cases = [
        // Nothing but the socket.
        (false, Vec::new(), 0, false, false, None, Vec::new()),
        // Unread bytes: whole messages and the start of one, with the FD that one of the messages
        // carries, and an FD for a message to come.
        (true, partly.clone(), 2, false, false, None, Vec::new()),
        // The start of a message longer than a reader reads at a time, which the bus charged.
        (
            true,
            long.data().bytes()[..6000].to_vec(),
            0,
            false,
            true,
            None,
            Vec::new(),
        ),
        // The kernel dropped FDs that came in, from a client that doesn't pass any.
        (false, Vec::new(), 0, true, false, None, Vec::new()),
        // What is left to write: the rest of a message, and whole ones, with FDs.
        (
            true,
            Vec::new(),
            0,
            false,
            false,
            Some((long.data().bytes()[3..].to_vec(), 1000)),
            vec![
                (Chunk::Message(signal_with_fds(&[theirs(1)])), 0),
                (Chunk::Message(signal(10, 4)), 1001),
                (
                    Chunk::Monitored(signal_with_fds(&[theirs(2), theirs(3)])),
                    u32::MAX,
                ),
            ],
        ),
        // A message alone, whose length is a multiple of 8, so that no zeros follow it.
        (
            true,
            Vec::new(),
            0,
            false,
            false,
            None,
            vec![(Chunk::Message(signal(4, 5)), 1000)],
        ),
        // All of those.
        (
            true,
            partly,
            1,
            true,
            true,
            Some((long.data().bytes()[5000..].to_vec(), 0)),
            vec![
                (Chunk::Monitored(signal(20, 6)), 1000),
                (
                    Chunk::Message(signal_with_fds(&[theirs(1), theirs(3)])),
                    1001,
                ),
            ],
        ),
    ];
    for (fd_passing, bytes, num_fds, fds_dropped, message_charged, rest, kept) in cases {
        let (socket, _peer) = net::UnixStream::pair().unwrap();
        // A client that doesn't pass FDs gets none either.
        let fds_in_flight = fd_passing.then_some((5, 1002));
        let handover = Handover {
            socket: socket.into(),
            fd_passing,
            unread: Unread {
                bytes,
                fds: (0..num_fds).map(|i| owned(theirs(i))).collect(),
                fds_dropped,
                message_charged,
            },
            undelivered: Undelivered {
                rest,
                kept,
                fds_in_flight,
            },
        };

        let (record, fds) = saved(&handover);
        assert_eq!(record.len() % 8, 0);
        assert_eq!(&record[..8], b"busd-cnx");
        let restored = Handover::restore(&record, fds).unwrap();

        assert_same(&restored, &handover);
    }
}

/// A hand-over isn't saved into memory of another length than its record, and the memory is left
/// as it was.
#[test]
fn records_are_saved_into_their_length_alone() {
    let (socket, _peer) = net::UnixStream::pair().unwrap();
    let handover = Handover {
        socket: socket.into(),
        fd_passing: true,
        unread: Unread {
            bytes: vec![1; 10],
            ..Unread::default()
        },
        undelivered: Undelivered {
            rest: None,
            kept: vec![(Chunk::Message(signal(10, 1)), 1000)],
            fds_in_flight: None,
        },
    };
    let len = handover.saved_len().unwrap();

    for len in [len - 1, len + 1] {
        let mut dest = vec![0xa5; len];
        let error = io::Error::from(handover.save(&mut dest).unwrap_err());
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(dest.iter().all(|byte| *byte == 0xa5));
    }
}

/// Restoring a record that no hand-over saved, or a record that comes with other file descriptors
/// than it counts, fails rather than panicking, and the file descriptors close. The cases include a
/// record of a later version, which this version can't read, and spoiled records of every other
/// kind, such as a record of an earlier version, which this version doesn't take over.
#[test]
fn malformed_records_are_refused() {
    let pairs: Vec<_> = (0..3).map(|_| fd_pair()).collect();
    let (socket, _peer) = net::UnixStream::pair().unwrap();
    let kept = [signal_with_fds(&[&pairs[0].1]), signal(100, 1)];
    let handover = Handover {
        socket: socket.into(),
        fd_passing: true,
        unread: Unread {
            // Not a multiple of 8 long, so that zeros follow it.
            bytes: concat(&[signal(5, 2)])[..21].to_vec(),
            fds: vec![owned(&pairs[1].1), owned(&pairs[2].1)],
            fds_dropped: true,
            message_charged: true,
        },
        undelivered: Undelivered {
            rest: Some((vec![7; 13], 1000)),
            kept: kept
                .iter()
                .map(|msg| (Chunk::Message(msg.clone()), 1001))
                .collect(),
            fds_in_flight: None,
        },
    };
    let (record, fds) = saved(&handover);
    assert!(Handover::restore(&record, duplicates(&fds)).is_ok());
    let unread_end = HEADER + 2 * ENTRY + 24;
    let first_kept = unread_end + 13;
    let u16_at = |record: &mut Vec<u8>, at: usize, value: u16| {
        record[at..at + 2].copy_from_slice(&value.to_le_bytes())
    };
    let u32_at = |record: &mut Vec<u8>, at: usize, value: u32| {
        record[at..at + 4].copy_from_slice(&value.to_le_bytes())
    };
    let u64_at = |record: &mut Vec<u8>, at: usize, value: u64| {
        record[at..at + 8].copy_from_slice(&value.to_le_bytes())
    };
    let kept_len = |i: usize| kept[i].data().len() as u32;

    // What is spoiled, how many file descriptors come with the record, and the kind of error.
    type Spoil<'a> = (
        &'a str,
        Box<dyn Fn(&mut Vec<u8>) + 'a>,
        usize,
        io::ErrorKind,
    );
    let invalid = io::ErrorKind::InvalidData;
    let spoils: Vec<Spoil<'_>> = vec![
        ("magic", Box::new(|r| r[0] = b'x'), 4, invalid),
        (
            "cut in the header",
            Box::new(|r| r.truncate(20)),
            4,
            invalid,
        ),
        ("version 0", Box::new(|r| u16_at(r, 8, 0)), 4, invalid),
        ("version 5", Box::new(|r| u16_at(r, 8, 5)), 4, invalid),
        (
            "version 7",
            Box::new(|r| u16_at(r, 8, 7)),
            4,
            io::ErrorKind::Unsupported,
        ),
        ("unknown flag", Box::new(|r| u16_at(r, 10, 15)), 4, invalid),
        (
            "invalid monitor flag (2)",
            Box::new(|r| u32_at(r, HEADER + 12, 2)),
            4,
            invalid,
        ),
        (
            "one message more",
            Box::new(|r| u32_at(r, 12, 3)),
            4,
            invalid,
        ),
        (
            "too many messages",
            Box::new(|r| u32_at(r, 12, u32::MAX)),
            4,
            invalid,
        ),
        ("read: longer", Box::new(|r| u64_at(r, 16, 29)), 4, invalid),
        (
            "read: longer than memory",
            Box::new(|r| u64_at(r, 16, u64::MAX)),
            4,
            invalid,
        ),
        ("rest: longer", Box::new(|r| u64_at(r, 24, 21)), 4, invalid),
        (
            "rest: longer than memory",
            Box::new(|r| u64_at(r, 24, u64::MAX)),
            4,
            invalid,
        ),
        (
            "descriptors: one more",
            Box::new(|r| u32_at(r, 32, 3)),
            4,
            invalid,
        ),
        ("descriptors: one fewer", Box::new(|_| ()), 3, invalid),
        ("descriptors: one too many", Box::new(|_| ()), 5, invalid),
        (
            "message: the length of the other",
            Box::new(|r| {
                u32_at(r, HEADER, kept_len(1));
                u32_at(r, HEADER + ENTRY, kept_len(0));
            }),
            4,
            invalid,
        ),
        (
            "message: a descriptor that it doesn't carry",
            Box::new(|r| {
                u32_at(r, 32, 1);
                u32_at(r, HEADER + ENTRY + 4, 1);
            }),
            4,
            invalid,
        ),
        (
            "message: its descriptor with the other",
            Box::new(|r| {
                u32_at(r, HEADER + 4, 0);
                u32_at(r, HEADER + ENTRY + 4, 1);
            }),
            4,
            invalid,
        ),
        (
            "message: not one",
            Box::new(|r| r[first_kept] = b'x'),
            4,
            invalid,
        ),
        (
            "message: empty",
            Box::new(|r| {
                u32_at(r, HEADER, 0);
                u64_at(r, 24, 13 + u64::from(kept_len(0)));
            }),
            4,
            invalid,
        ),
        (
            "message: shorter than a primary header",
            Box::new(|r| {
                u32_at(r, HEADER, 11);
                u32_at(r, HEADER + ENTRY, kept_len(0) - 11 + kept_len(1));
            }),
            4,
            invalid,
        ),
        (
            "padding after what was read",
            Box::new(|r| r[unread_end - 1] = 1),
            4,
            invalid,
        ),
        (
            "padding at the end",
            Box::new(|r| *r.last_mut().unwrap() = 1),
            4,
            invalid,
        ),
        (
            "cut at the end",
            Box::new(|r| r.truncate(r.len() - 8)),
            4,
            invalid,
        ),
        (
            "zeros at the end",
            Box::new(|r| r.extend([0; 8])),
            4,
            invalid,
        ),
        ("empty", Box::new(Vec::clear), 4, invalid),
    ];
    // The padding that the cases spoil is there.
    assert_eq!(record[unread_end - 3..unread_end], [0; 3]);
    assert_eq!(*record.last().unwrap(), 0);
    for (what, spoil, fd_count, kind) in spoils {
        let mut spoiled = record.clone();
        spoil(&mut spoiled);
        // The far ends of sockets. The test keeps no duplicate of them, so each near end reads EOF
        // once its far end closes.
        let (ours, theirs): (Vec<_>, Vec<_>) = (0..fd_count)
            .map(|_| net::UnixStream::pair().unwrap())
            .unzip();
        let fds = theirs.into_iter().map(OwnedFd::from).collect();

        let error = Handover::restore(&spoiled, fds).unwrap_err();
        assert_eq!(error.kind(), kind, "{what}: {error}");
        for ours in ours {
            // The read waits for EOF, because a child process that another test spawns holds
            // duplicates of this process's FDs until it execs.
            ours.set_read_timeout(Some(WAIT)).unwrap();
            let read = (&ours).read(&mut [0]);
            assert!(
                matches!(read, Ok(0)),
                "{what}: a descriptor stayed open: {read:?}"
            );
        }
    }
}

/// The connection of a client that the bus is disconnecting goes nowhere, and neither does what is
/// left to write to the client.
#[test]
#[timeout(30000)]
fn connections_of_clients_that_the_bus_disconnects_are_not_handed_over() {
    crate::testing::block_on(async {
        let (bus, _client) = pair();
        fill(&bus);
        let (reader, connection) = halves(bus);

        send(&connection, &[signal(10, 1)]);
        connection.close();
        assert!(alone(connection).hand_over(reader).is_none());
    });
}

/// The hand-over of a paused connection takes what is left to write to a client that doesn't read.
#[test]
#[timeout(30000)]
fn hand_overs_take_what_is_left_to_write() {
    crate::testing::block_on(async {
        let (bus, _client) = pair();
        fill(&bus);
        let (reader, connection) = halves(bus);
        let msg = signal(10, 1);
        send(&connection, slice::from_ref(&msg));

        connection.pause();
        let handover = alone(connection).hand_over(reader).unwrap();
        assert_eq!(handover.undelivered.rest, None);
        assert_eq!(handover.undelivered.kept.len(), 1);
        assert_eq!(handover.undelivered.kept[0].0.bytes(), msg.data().bytes());
    });
}

/// What is left to write counts on behalf of the same user in the next instance, be it a whole
/// message or the rest of one. So the user who sent it can't have the bus keep more for the client
/// after a restart than before.
#[test]
#[timeout(30000)]
fn unwritten_messages_count_for_their_sender_in_the_next_instance() {
    crate::testing::block_on(async {
        // A full socket takes nothing of a message, and an empty one a part of a long message.
        for (full, msg) in [(true, signal(10_000, 1)), (false, signal(1_000_000, 2))] {
            let (bus, _client) = pair();
            if full {
                fill(&bus);
            }
            let (reader, connection) = halves(bus);
            connection.pause();
            let [_, sender] = client_and_sender(Resources::MAX_PER_USER);
            queue(&connection, &msg, &sender).unwrap();
            connection.flush();

            let handover = carried(alone(connection).hand_over(reader).unwrap(), true);
            assert_eq!(handover.undelivered.rest.is_none(), full);
            // Half of what the bus may keep for the client's user is a lot more than another user
            // gets, so the sender gets no more.
            let [user, sender] = client_and_sender(Resources {
                num_bytes: Connection::RESOURCES.num_bytes + 2 * handover.unwritten_len(),
                ..Resources::MAX_PER_USER
            });
            let _taken_over = Connection::taken_over(handover, name(), &user).unwrap();
            assert!(user.charge(&sender, Resources::bytes(1)).is_err());
            assert!(user.charge(&user, Resources::bytes(1)).is_ok());
        }
    });
}

/// A connection goes nowhere if the bus fails to duplicate its socket, because the process has as
/// many file descriptors open as it may. The bus then disconnects the client: what was left to
/// write is dropped, and the socket closes with the connection. The client reads what its socket
/// took before, and then EOF.
#[test]
#[timeout(30000)]
fn clients_that_fail_to_be_handed_over_are_disconnected() {
    if !in_own_process(
        module_path!(),
        "clients_that_fail_to_be_handed_over_are_disconnected",
    ) {
        return;
    }
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let (reader, connection) = halves(bus);
        send(&connection, &[signal(10, 1)]);
        connection.pause();
        let connection = alone(connection);

        assert!(at_the_fd_limit(|| connection.hand_over(reader)).is_none());
        read_fill(&client, filled).await;
        assert_eq!(within(read_to_end(&client)).await, b"");
    });
}

/// A hand-over carries over that the kernel dropped file descriptors that came in: in the next
/// instance too, those that come close, and the message that lacks those that were dropped is an
/// error.
#[test]
#[timeout(30000)]
fn hand_overs_carry_over_that_the_kernel_dropped_fds() {
    if !in_own_process(
        module_path!(),
        "hand_overs_carry_over_that_the_kernel_dropped_fds",
    ) {
        return;
    }
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let (mut reader, connection) = halves(bus);
        let (_ours, theirs) = fd_pair();
        let lacking = signal_with_fds(&[&theirs]);
        let (start, rest) = lacking.data().bytes().split_at(40);
        send_raw(&client, start, &[theirs.as_fd()]);
        assert!(at_the_fd_limit(|| reader.next().now_or_never()).is_none());

        let handover = alone(connection).hand_over(reader).unwrap();
        assert!(handover.unread.fds_dropped);
        assert_eq!(handover.unread.bytes, start);
        assert!(handover.unread.fds.is_empty());
        // The next FD to come, which the message would take, is the only read end of a pipe.
        let write_end = {
            let (read_end, write_end) = io::pipe().unwrap();
            send_raw(&client, rest, &[read_end.as_fd()]);

            write_end
        };
        let handover = carried(handover, true);
        let (mut reader, _connection) = Connection::taken_over(handover, name(), &user()).unwrap();

        let error = reader.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), fds_dropped_error().to_string());
        assert_read_end_closed(&write_end);
    });
}

/// A long message that the client is in the middle of sending counts for its user in the next
/// instance too, by its whole length. The client can go on with it, even if the next instance may
/// keep less for the user.
#[test]
#[timeout(30000)]
fn partly_read_messages_count_in_the_next_instance() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let (mut reader, connection) = halves(bus);
        let msg = signal(10_000, 1);
        let (start, rest) = msg.data().bytes().split_at(5_000);
        send_raw(&client, start, &[]);
        assert!(poll_once(&mut reader).await.is_pending());

        let handover = carried(alone(connection).hand_over(reader).unwrap(), true);
        let max = Resources {
            num_bytes: Connection::RESOURCES.num_bytes + msg.data().len() - 1,
            ..Resources::MAX_PER_USER
        };
        let user = Users::new(max).user(uid());
        let (mut reader, _connection) = Connection::taken_over(handover, name(), &user).unwrap();
        assert!(user.charge(&user, Resources::bytes(1)).is_err());

        send_raw(&client, rest, &[]);
        assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
        assert!(user.charge(&user, Resources::bytes(1)).is_ok());
    });
}

/// A long message whose start came along with the message before it counts for its user once the
/// bus gets to it. If that is only after a hand-over, it is an error if the next instance may not
/// keep as much for the user.
#[test]
#[timeout(30000)]
fn long_messages_that_the_bus_did_not_get_to_count_in_the_next_instance() {
    crate::testing::block_on(async {
        for lacking in [0, 1] {
            let (bus, client) = pair();
            let (mut reader, connection) = halves(bus);
            let (short, long) = (signal(600, 1), signal(10_000, 2));
            // The second read brings the rest of the short messages, and more of the long one than
            // the next instance reads at a time at first.
            let msgs = [short.clone(), short.clone()];
            let (start, rest) = long.data().bytes().split_at(5_000);
            send_raw(&client, &[&concat(&msgs), start].concat(), &[]);
            for msg in &msgs {
                assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
            }

            let handover = carried(alone(connection).hand_over(reader).unwrap(), true);
            assert_eq!(handover.unread.bytes, start);
            let max = Resources {
                num_bytes: Connection::RESOURCES.num_bytes + long.data().len() - lacking,
                ..Resources::MAX_PER_USER
            };
            let user = Users::new(max).user(uid());
            let (mut reader, _connection) =
                Connection::taken_over(handover, name(), &user).unwrap();

            send_raw(&client, rest, &[]);
            let next = reader.next().await.unwrap();
            if lacking == 0 {
                assert_eq!(next.unwrap().data().bytes(), long.data().bytes());
            } else {
                let error = next.unwrap_err();
                assert!(is_io_error(&error, io::ErrorKind::QuotaExceeded), "{error}");
            }
        }
    });
}

/// A connection under traffic both ways goes to the next instance, and from there to the next one.
///
/// The client is in the middle of sending a message, and the bus in the middle of writing one. The
/// instances run in the same process, and the hand-overs go through their records, as to another
/// process, or as they are. The bus gets every message of the client once, in order, with its file
/// descriptors, and the client gets every message of the bus.
#[test]
#[timeout(30000)]
fn connections_go_on_where_they_stopped() {
    for through_the_record in [true, false] {
        crate::testing::block_on(go_on_where_it_stopped(through_the_record));
    }
}

/// The test of [`connections_go_on_where_they_stopped`], whose hand-over goes through its record if
/// `through_the_record`, and as it is otherwise.
async fn go_on_where_it_stopped(through_the_record: bool) {
    let (bus, client) = pair();
    // The bus sends to a client that doesn't read until its socket is full, and then reads what
    // filled it.
    let filled = fill(&bus);
    let (mut reader, connection) = halves(bus);
    let pairs: Vec<_> = (0..4).map(|_| fd_pair()).collect();
    let theirs = |i: usize| &pairs[i].1;
    // The client sends, in one write, the messages that the bus takes before it hands over, the
    // messages that it reads and doesn't take, and the start of a message. Two of the messages
    // carry FDs.
    let sent = [
        signal(100, 0),
        signal_with_fds(&[theirs(0)]),
        signal(1000, 2),
        signal(200, 3),
        signal_with_fds(&[theirs(1)]),
        signal(300, 5),
        signal(10, 6),
        signal(2000, 7),
    ];
    let mut first = concat(&sent[..7]);
    let started = sent[7].data().bytes();
    first.extend_from_slice(&started[..500]);
    send_raw(&client, &first, &[theirs(0).as_fd(), theirs(1).as_fd()]);
    let mut took = Vec::new();
    for _ in 0..3 {
        took.push(next(&mut reader).await);
    }
    // Once the client has read the FD, the socket takes as much as fits, the start of a message
    // longer than the socket can hold. The rest of that message, and what comes after it, are left
    // to write.
    let to_client = [
        signal_with_fds(&[theirs(2)]),
        signal(4 * filled, 1),
        signal(10, 2),
    ];
    send(&connection, &to_client);
    read_fill(&client, filled).await;
    let (bytes, fds) = recv_exact(&client, to_client[0].data().len()).await;
    assert_eq!(bytes, to_client[0].data().bytes());
    assert_eq!(fds.len(), 1);
    assert_eq!(identity(fds[0].as_fd()), identity(theirs(2).as_fd()));
    let unwritten = |msgs: &[Message]| msgs.iter().map(|msg| msg.data().len()).sum::<usize>();
    let left = unwritten(&to_client[1..]);
    within(async {
        while connection.unwritten_len() >= left {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    connection.pause();

    let handover = alone(connection).hand_over(reader).unwrap();
    assert_eq!(handover.unread_len(), first.len() - unwritten(&sent[..3]));
    assert_eq!(handover.unread.fds.len(), 1);
    assert_eq!(handover.undelivered.kept.len(), 1);
    let unread = handover.unread.bytes.clone();
    let long = to_client[1].data().bytes();
    let went = long.len() - handover.undelivered.rest.as_ref().unwrap().0.len();
    // While the bus hands over, the client sends the rest of the message that it started, and
    // three more messages. Those bytes wait in the socket.
    let after = [
        signal(20, 8),
        signal_with_fds(&[theirs(3)]),
        signal(5000, 10),
    ];
    let mut second = started[500..].to_vec();
    second.extend(concat(&after));
    write_all(&client, &second, &[theirs(3).as_fd()]).await;
    // The hand-over took the connection and the reader, and the socket closed with them. The
    // duplicate in the hand-over keeps the client connected.
    let handover = carried(handover, through_the_record);
    let (reader, connection) = Connection::taken_over(handover, name(), &user()).unwrap();
    let connection = Rc::new(connection);

    // The next instance hands the connection over in turn, before it has read anything. It does
    // so once it has written some of the rest of the long message while paused. The socket took
    // those bytes once the client read some of what came before.
    connection.pause();
    let read = went / 2;
    assert_eq!(read_exact(&client, read).await, long[..read]);
    let unwritten = connection.unwritten_len();
    connection.flush();
    assert!(
        connection.unwritten_len() < unwritten,
        "the socket took nothing"
    );
    let handover = alone(connection).hand_over(reader).unwrap();
    assert_eq!(handover.unread.bytes, unread);
    assert_eq!(handover.unread.fds.len(), 1);
    let (rest, _) = handover.undelivered.rest.as_ref().unwrap();
    assert!(rest.len() < long.len() - went);
    assert_eq!(rest, &long[long.len() - rest.len()..]);
    assert_eq!(handover.undelivered.kept.len(), 1);
    let handover = carried(handover, through_the_record);
    let (mut reader, connection) = Connection::taken_over(handover, name(), &user()).unwrap();

    for msg in sent[3..].iter().chain(&after) {
        took.push(next(&mut reader).await);
        assert_eq!(took.last().unwrap().data().bytes(), msg.data().bytes());
    }
    assert!(poll_once(&mut reader).await.is_pending());
    let fds: Vec<_> = took
        .iter()
        .flat_map(|msg| msg.data().fds())
        .map(|fd| identity(fd.as_fd()))
        .collect();
    let expected: Vec<_> = [0, 1, 3].map(|i| identity(theirs(i).as_fd())).into();
    assert_eq!(fds, expected);

    let connection = Rc::new(connection);
    connection.flush();
    let more = [signal(30, 3), signal(40, 4)];
    send(&connection, &more);
    let mut rest = long[read..].to_vec();
    rest.extend(concat(&[&to_client[2..], &more[..]].concat()));
    assert_eq!(read_exact(&client, rest.len()).await, rest);
    assert_eq!(connection.unwritten_len(), 0);
    assert!(!connection.is_disconnecting());
}

/// The next instance charges the file descriptors that the client has yet to read to the client's
/// user, on behalf of the same user as the previous instance did. It writes nothing until the
/// client has read them. All of this also goes for the file descriptors of a partly written
/// message. The bytes of a message count in both instances until all of them are written.
#[test]
#[timeout(30000)]
fn fds_in_flight_are_handed_over() {
    crate::testing::block_on(async {
        let (_ours, theirs) = fd_pair();
        let fds = [&theirs, &theirs];
        let last = signal(10, 1);
        let num_bytes = |msg: &Message| Chunk::Message(msg.clone()).resources().num_bytes;
        for (first, partly) in [
            (signal_with_fds(&fds), false),
            (long_signal_with_fds(&fds), true),
        ] {
            // Eight file descriptors are left besides those of the connection. The sender can have
            // two of them at most. It can also have as many bytes as the first message takes up,
            // but not twice as many.
            let first_bytes = Resources::bytes(num_bytes(&first));
            let max = Resources {
                num_bytes: Connection::RESOURCES.num_bytes
                    + 3 * first_bytes.num_bytes
                    + num_bytes(&last),
                num_fds: Connection::RESOURCES.num_fds + 8,
                ..Resources::MAX_PER_USER
            };
            let (bus, client) = pair();
            let [user, sender] = client_and_sender(max);
            let (reader, connection) = halves_of(bus, &user);
            connection.pause();
            queue(&connection, &first, &sender).unwrap();
            queue(&connection, &last, &user).unwrap();
            connection.flush();
            assert_eq!(user.charge(&sender, first_bytes).is_err(), partly);

            let handover = carried(alone(connection).hand_over(reader).unwrap(), true);
            let undelivered = &handover.undelivered;
            assert_eq!(undelivered.fds_in_flight, Some((2, sender.uid())));
            assert_eq!(undelivered.kept.len(), 1);
            let unwritten = handover.unwritten_len();
            let [user, sender] = client_and_sender(max);
            let (_reader, connection) = Connection::taken_over(handover, name(), &user).unwrap();
            let connection = Rc::new(connection);
            connection.flush();
            assert_eq!(connection.unwritten_len(), unwritten);
            assert!(user.charge(&user, Resources::fds(7)).is_err());
            assert!(user.charge(&sender, Resources::fds(1)).is_err());
            assert_eq!(user.charge(&sender, first_bytes).is_err(), partly);

            let mut client = reader_of(Rc::new(client));
            for msg in [&first, &last] {
                assert_eq!(next(&mut client).await.data().bytes(), msg.data().bytes());
            }
            assert!(user.charge(&user, Resources::fds(8)).is_ok());
        }
    });
}

/// `connection` by value, as a hand-over takes it, now that nothing else holds it.
fn alone(connection: Rc<Connection>) -> Connection {
    Rc::into_inner(connection).expect("something else holds the connection")
}

/// `handover`, as the next instance takes it over.
///
/// If `through_the_record`, it goes through its record and duplicates of its file descriptors, as
/// in another process. Otherwise it goes as it is.
fn carried(handover: Handover, through_the_record: bool) -> Handover {
    if !through_the_record {
        return handover;
    }
    let (record, fds) = saved(&handover);

    Handover::restore(&record, fds).unwrap()
}

/// The user of the client, and another user who sends to it, of a bus that keeps up to `max` for
/// each user.
fn client_and_sender(max: Resources) -> [User; 2] {
    let users = Users::new(max);

    [uid(), uid() + 1].map(|uid| users.user(uid))
}

/// Check that `restored` holds what `handover` does: the same bytes, and the same files for its
/// file descriptors.
fn assert_same(restored: &Handover, handover: &Handover) {
    let identities = |fds: &[OwnedFd]| {
        fds.iter()
            .map(|fd| identity(fd.as_fd()))
            .collect::<Vec<_>>()
    };
    assert_eq!(identity(restored.socket()), identity(handover.socket()));
    assert_eq!(restored.fd_passing, handover.fd_passing);
    let (unread, expected) = (&restored.unread, &handover.unread);
    assert_eq!(unread.bytes, expected.bytes);
    assert_eq!(identities(&unread.fds), identities(&expected.fds));
    assert_eq!(unread.fds_dropped, expected.fds_dropped);
    assert_eq!(unread.message_charged, expected.message_charged);
    let (undelivered, expected) = (&restored.undelivered, &handover.undelivered);
    assert_eq!(undelivered.rest, expected.rest);
    assert_eq!(undelivered.kept.len(), expected.kept.len());
    for ((restored, restored_actor), (kept, actor)) in undelivered.kept.iter().zip(&expected.kept) {
        assert_eq!(mem::discriminant(restored), mem::discriminant(kept));
        assert_eq!(restored.bytes(), kept.bytes());
        assert_eq!(restored_actor, actor);
        let fds = |chunk: &Chunk| chunk.fds().map(identity).collect::<Vec<_>>();
        assert_eq!(fds(restored), fds(kept));
    }
    assert_eq!(
        restored.undelivered.fds_in_flight,
        handover.undelivered.fds_in_flight
    );
    assert_eq!(restored.unread_len(), handover.unread_len());
    assert_eq!(restored.unwritten_len(), handover.unwritten_len());
}

/// The record of `item`, and duplicates of its file descriptors, as zoter gives them to the next
/// instance in another process.
fn saved(item: &impl Save) -> (Vec<u8>, Vec<OwnedFd>) {
    let mut record = vec![0; item.saved_len().unwrap()];
    item.save(&mut record).unwrap();
    let fds = item
        .fds()
        .into_iter()
        .map(|fd| fd.try_clone_to_owned().unwrap())
        .collect();

    (record, fds)
}

/// Duplicates of `fds`.
fn duplicates(fds: &[OwnedFd]) -> Vec<OwnedFd> {
    fds.iter().map(|fd| fd.try_clone().unwrap()).collect()
}

/// Which open file `fd` is: its device and inode, which its duplicates share.
fn identity(fd: BorrowedFd<'_>) -> (u64, u64) {
    let metadata = File::from(owned(&fd)).metadata().unwrap();

    (metadata.dev(), metadata.ino())
}

/// A duplicate of `fd`, owned.
fn owned(fd: &impl AsFd) -> OwnedFd {
    fd.as_fd().try_clone_to_owned().unwrap()
}

/// Wait for `duration`.
async fn sleep(duration: Duration) {
    runtime::local().unwrap().sleep(duration).await;
}
