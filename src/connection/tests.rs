use std::{
    fmt::Display,
    future::poll_fn,
    io::{Read, Write},
    mem,
    net::Shutdown,
    os::{
        fd::{AsRawFd, BorrowedFd, OwnedFd},
        unix::net,
    },
    pin::pin,
    rc::Weak,
    slice,
    task::Poll,
    thread,
};

use futures_util::{future::join, poll, StreamExt};
use ntest::timeout;
use serde_bytes::Bytes;
use zbus::{message::Flags, wire::Fd, Guid, MessageStream};
use zocket::Socket;
#[cfg(target_os = "linux")]
use {
    futures_util::FutureExt,
    std::{
        fs,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        },
    },
};

use super::*;
#[cfg(target_os = "linux")]
use crate::testing::{drop_privileges, in_own_process, FdsRefused};
use crate::{
    testing::{unread, within},
    user::{Resource, Users},
};

// The reads.

/// The messages that come with one read are taken one after the other, and the reader waits for
/// more once it took the last.
#[test]
#[timeout(30000)]
fn messages_whole_in_one_read() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let msgs = [signal(0, 0), signal(100, 1), signal(300, 2)];
        let bytes = concat(&msgs);
        assert!(bytes.len() < read::SHORT_READ);
        send_raw(&client, &bytes, &[]);

        for msg in &msgs {
            assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
        }
        assert!(poll_once(&mut reader).await.is_pending());
    });
}

/// A message that comes in pieces, the first of which doesn't hold all of its primary header, is
/// taken once its last piece came.
#[test]
#[timeout(30000)]
fn message_across_reads() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let msg = signal(100, 1);
        let bytes = msg.data().bytes();

        for piece in [&bytes[..5], &bytes[5..40]] {
            send_raw(&client, piece, &[]);
            assert!(poll_once(&mut reader).await.is_pending());
        }
        send_raw(&client, &bytes[40..], &[]);
        assert_eq!(next(&mut reader).await.data().bytes(), bytes);
    });
}

/// Messages longer than the reader reads at a time are read whole, whatever comes before and
/// after them.
#[test]
#[timeout(30000)]
fn messages_longer_than_the_buffer() {
    let lens: [&[usize]; 2] = [
        &[10, 10_000, 10, 100_000, 5_000],
        // On Linux, the second read brings two of the long messages whole, and more than 4 KiB of
        // the last one.
        &[600, 600, 5_000, 600, 5_000, 5_000],
    ];
    crate::testing::block_on(async {
        for lens in lens {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            let msgs: Vec<_> = (1..).zip(lens).map(|(n, &len)| signal(len, n)).collect();
            let bytes = concat(&msgs);

            let reading = async {
                let mut read = Vec::new();
                for _ in &msgs {
                    read.push(next(&mut reader).await);
                }

                read
            };
            let ((), read) = join(write_all(&client, &bytes, &[]), reading).await;
            for (read, msg) in read.iter().zip(&msgs) {
                assert_eq!(read.data().bytes(), msg.data().bytes());
            }
        }
    });
}

/// A read fills the buffer up to 4 KiB after a message longer than that, and up to 16 KiB after a
/// shorter one.
///
/// This needs Linux, as a socket holds less than that on macOS.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn reads_after_long_and_short_messages() {
    let (long, short) = (signal(5_000, 1), signal(1_000, 2));
    let len = short.data().len();
    // The read after the long message brings this many short messages whole. The next short message
    // takes another read.
    let num_whole = read::BUFFER_SIZE / len;
    for (num_short, size) in [
        (1, read::BUFFER_SIZE),
        (num_whole + 1, read::LARGE_BUFFER_SIZE),
    ] {
        crate::testing::block_on(async {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            send_raw(&client, long.data(), &[]);
            send_raw(&client, &concat(&vec![short.clone(); 30]), &[]);

            for _ in 0..1 + num_short {
                next(&mut reader).await;
            }
            // The last of these messages took a read, which filled the buffer from its start on.
            assert_eq!(reader.into_unread().bytes.len(), size - len);
        });
    }
}

/// The reader of a peer adds a sender field to each message without one, however long the message
/// or its header is, and in however many pieces it comes.
#[test]
#[timeout(30000)]
fn sender_is_added() {
    let with_path = |path_len: usize, body_len: usize| {
        Message::signal(
            format!("/{}", "p".repeat(path_len)),
            "org.busd.Test",
            "Bytes",
        )
        .build(&(Bytes::new(&vec![3; body_len]),))
        .unwrap()
    };
    let with_sender = Message::signal("/org/busd/Test", "org.busd.Test", "Bytes")
        .sender(name())
        .build(&(Bytes::new(&[4; 10_000]),))
        .unwrap();
    // The header of the third takes the reader more than one read, and that of the fourth doesn't
    // fit in its buffer.
    let msgs = [
        signal(10, 1),
        signal(10_000, 2),
        with_path(2 * read::SHORT_READ, 10_000),
        with_path(8 * read::SHORT_READ, 10_000),
        with_sender,
        signal(10, 5),
    ];
    let expected: Vec<_> = msgs
        .iter()
        .map(|msg| {
            let bytes = msg.data().bytes();

            sender::add_sender(bytes, &name()).unwrap_or_else(|| bytes.to_vec())
        })
        .collect();

    crate::testing::block_on(async {
        let bytes = concat(&msgs);
        for piece_len in [bytes.len(), 3000, 100] {
            let (bus, client) = pair();
            let mut reader = reader_of(bus).with_sender(name());
            let writing = async {
                for piece in bytes.chunks(piece_len) {
                    write_all(&client, piece, &[]).await;
                    // The reader reads this piece before the next one comes.
                    yield_now().await;
                }
            };
            let reading = async {
                let mut read = Vec::new();
                for _ in &msgs {
                    read.push(next(&mut reader).await);
                }

                read
            };

            let ((), read) = join(writing, reading).await;
            for (read, expected) in read.iter().zip(&expected) {
                assert_eq!(read.header().sender(), Some(&name().as_ref()));
                assert_eq!(read.data().bytes(), expected);
            }
        }
    });
}

/// A turn of the reader takes no more than one short read and what the socket then holds, even from
/// a client that writes as fast as the bus reads.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn client_that_writes_as_fast_as_the_bus_reads() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus.clone());
        send_raw(&client, &start_of_a_long_message(), &[]);
        // Two threads fill the socket a byte at a time, and go on as the reader makes room.
        let writes = Arc::new(AtomicBool::new(true));
        let (full, both_full) = mpsc::channel();
        let threads = [(); 2].map(|()| {
            let socket = net::UnixStream::from(client.as_fd().try_clone_to_owned().unwrap());
            let (writes, full) = (writes.clone(), full.clone());
            thread::spawn(move || {
                let mut full = Some(full);
                while writes.load(Ordering::Relaxed) {
                    if (&socket).write(&[0]).is_err() {
                        if let Some(full) = full.take() {
                            full.send(()).unwrap();
                        }
                    }
                }
            })
        });
        for _ in 0..threads.len() {
            both_full.recv().unwrap();
        }

        let held = unread(&*bus).unwrap();
        assert!(poll_once(&mut reader).await.is_pending());
        writes.store(false, Ordering::Relaxed);
        for thread in threads {
            thread.join().unwrap();
        }
        let taken = reader.into_unread().bytes.len();
        assert!(
            taken <= read::SHORT_READ + held,
            "{taken} bytes in one turn"
        );
    });
}

/// The bytes that a client sends as urgent data come with the others. So the socket doesn't go on
/// counting them.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn urgent_data_comes_with_the_rest() {
    crate::testing::block_on(async {
        let (bus, client) = std_pair();
        let auth = format!("\0AUTH EXTERNAL {}\r\nBEGIN\r\n", id(uid()));
        send_raw(&client, auth.as_bytes(), &[]);
        let (mut reader, connection) = Connection::accept(bus, &guid(), uid(), name(), charge())
            .await
            .unwrap();

        let msg = signal(10, 1);
        let (last, rest) = msg.data().bytes().split_last().unwrap();
        send_raw(&client, rest, &[]);
        if !send_urgent(&client, *last) {
            return;
        }
        assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
        assert_eq!(unread(&*connection.socket).unwrap(), 0);
    });
}

/// A message longer than the reader reads at a time takes up physical memory only as its bytes
/// come. Its allocation has room for all the bytes that its header tells, though.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn long_message_takes_memory_as_it_comes() {
    if !in_own_process(module_path!(), "long_message_takes_memory_as_it_comes") {
        return;
    }
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let before = resident_memory();
        send_raw(&client, &start_of_a_long_message(), &[]);
        assert!(poll_once(&mut reader).await.is_pending());

        let taken = resident_memory() - before;
        assert!(taken < LONG_MESSAGE / 10, "{taken} bytes of memory");
    });
}

/// [`Reader::try_next`] yields the messages that came along with the last one, and what the socket
/// held besides, but nothing that came later. It also yields an error and the end.
///
/// [`Reader::has_input`] tells of all of them until they are yielded, also of what came later.
#[test]
#[timeout(30000)]
fn messages_that_came_along() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        assert!(!reader.has_input());
        assert!(reader.try_next().is_pending());

        // More than the buffer of the reader holds.
        let msgs: Vec<_> = (0..25).map(|n| signal(100, n)).collect();
        send_raw(&client, &concat(&msgs), &[]);
        let (first, rest) = msgs.split_first().unwrap();
        assert!(reader.has_input());
        assert_eq!(next(&mut reader).await.data().bytes(), first.data().bytes());
        for msg in rest {
            assert!(reader.has_input());
            let Poll::Ready(Some(Ok(read))) = reader.try_next() else {
                panic!("a message that came along is left out");
            };
            assert_eq!(read.data().bytes(), msg.data().bytes());
        }
        assert!(!reader.has_input());
        assert!(reader.try_next().is_pending());

        // The reader hasn't looked at the socket since these came.
        let mut bytes = signal(1, 1).data().to_vec();
        bytes.extend([b'x'; 16]);
        send_raw(&client, &bytes, &[]);
        assert!(reader.try_next().is_pending());
        assert!(reader.has_input());
        next(&mut reader).await;
        assert!(matches!(reader.try_next(), Poll::Ready(Some(Err(_)))));
        assert!(matches!(reader.try_next(), Poll::Ready(None)));
    });
}

/// [`Reader::try_next`] stops once the socket is empty, even if the socket counts more bytes than
/// the reads brought. It then leaves what comes later to [`Reader::next`], be it a message or EOF.
///
/// macOS counts file descriptors as bytes, too. Linux counts urgent data, which the reads from this
/// socket leave out.
#[test]
#[timeout(30000)]
fn bytes_that_no_read_brings() {
    crate::testing::block_on(async {
        for at_eof in [false, true] {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            // The first read doesn't take all of the first message. So the reader asks the socket
            // how many bytes it still holds.
            let long = signal(read::SHORT_READ, 0);
            send_raw(&client, long.data(), &[]);
            let (_ours, theirs) = fd_pair();
            let with_fd = signal_with_fds(&[&theirs]);
            send_raw(&client, with_fd.data(), &[theirs.as_fd()]);
            // The rest holds without the byte, too.
            #[cfg(target_os = "linux")]
            let _ = send_urgent(&client, 0);
            if at_eof {
                client.shutdown(Shutdown::Write).unwrap();
            }

            assert_eq!(next(&mut reader).await.data().bytes(), long.data().bytes());
            let Poll::Ready(Some(Ok(read))) = reader.try_next() else {
                panic!("the message that came along is left out");
            };
            assert_eq!(read.data().bytes(), with_fd.data().bytes());
            assert!(reader.try_next().is_pending());
            if at_eof {
                assert!(reader.next().await.is_none());
                continue;
            }
            send_raw(&client, long.data(), &[]);
            assert!(reader.try_next().is_pending());
            #[cfg(target_os = "linux")]
            assert!(reader.into_unread().bytes.is_empty());
        }
    });
}

/// A message comes without the flags that the bus doesn't know, and otherwise as it was sent, be it
/// longer than the reader reads at a time or not.
#[test]
#[timeout(30000)]
fn unknown_flags_are_cleared() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let known = Flags::all().bits();

        for msg in [signal(10, 1), signal(5_000, 2)] {
            for (sent, cleared) in [(known | 0x40, known), (!known, 0)] {
                let mut bytes = msg.data().to_vec();
                bytes[2] = sent;
                send_raw(&client, &bytes, &[]);
                bytes[2] = cleared;
                assert_eq!(next(&mut reader).await.data().bytes(), bytes);
            }
        }
    });
}

/// A message takes the file descriptor that comes with it.
#[test]
#[timeout(30000)]
fn fd_with_its_message() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let (ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);

        send_raw(&client, msg.data().bytes(), &[theirs.as_fd()]);
        let read = next(&mut reader).await;
        assert_eq!(read.data().bytes(), msg.data().bytes());
        let fds = read.data().fds();
        assert_eq!(fds.len(), 1);
        assert_end_of(fds[0].as_fd(), &ours);
    });
}

/// The file descriptors that a client sends come in close-on-exec, so that no program that the bus
/// executes inherits them.
#[test]
#[timeout(30000)]
fn fds_come_in_close_on_exec() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let (_ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);

        send_raw(&client, msg.data().bytes(), &[theirs.as_fd()]);
        let read = next(&mut reader).await;
        let fds = read.data().fds();
        assert_eq!(fds.len(), 1);
        // SAFETY: The call has no preconditions, and `fds` stays open for as long as it lasts.
        let flags = unsafe { libc::fcntl(fds[0].as_fd().as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "{}", io::Error::last_os_error());
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "{flags:#x}");
    });
}

/// A message takes as many of the file descriptors that came as its header counts, from the first,
/// in the order that they came in, whichever reads brought them. An FD that came with a message
/// that counts none waits for the next message.
#[test]
#[timeout(30000)]
fn fds_sent_ahead() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let [(ours_1, theirs_1), (ours_2, theirs_2)] = [fd_pair(), fd_pair()];
        let first = signal(10, 1);
        let second = signal_with_fds(&[&theirs_1, &theirs_2]);

        send_raw(&client, first.data().bytes(), &[theirs_1.as_fd()]);
        let read = next(&mut reader).await;
        assert_eq!(read.data().bytes(), first.data().bytes());
        assert!(read.data().fds().is_empty());

        send_raw(&client, second.data().bytes(), &[theirs_2.as_fd()]);
        let read = next(&mut reader).await;
        assert_eq!(read.data().bytes(), second.data().bytes());
        let fds = read.data().fds();
        assert_eq!(fds.len(), 2);
        assert_end_of(fds[0].as_fd(), &ours_1);
        assert_end_of(fds[1].as_fd(), &ours_2);
    });
}

/// Up to 3 sets of file descriptors wait for the message that counts them, and a read that brings a
/// fourth ends the input with an error.
///
/// Each set holds the FDs that came with one read. The test writes each piece of the message only
/// once the reader has read the piece before and found the message not whole. So each read brings
/// the FDs of one write, however a platform hands out the FDs of several writes that wait.
#[test]
#[timeout(30000)]
fn fourth_fd_set_is_refused() {
    crate::testing::block_on(async {
        for sets in [3, 4] {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            let pairs: Vec<_> = (0..sets).map(|_| fd_pair()).collect();
            let theirs: Vec<_> = pairs.iter().map(|(_, theirs)| theirs).collect();
            let msg = signal_with_fds(&theirs);
            let bytes = msg.data().bytes();
            let pieces: Vec<_> = bytes.chunks(bytes.len().div_ceil(sets)).collect();
            assert_eq!(pieces.len(), sets);

            for (piece, fd) in pieces[..sets - 1].iter().zip(&theirs) {
                send_raw(&client, piece, &[fd.as_fd()]);
                assert!(poll_once(&mut reader).await.is_pending());
            }
            send_raw(&client, pieces[sets - 1], &[theirs[sets - 1].as_fd()]);
            match sets {
                3 => {
                    let read = next(&mut reader).await;
                    assert_eq!(read.data().bytes(), bytes);
                    for (fd, (ours, _)) in read.data().fds().iter().zip(&pairs) {
                        assert_end_of(fd.as_fd(), ours);
                    }
                }
                _ => {
                    let error = reader.next().await.unwrap().unwrap_err();
                    assert!(is_io_error(&error, io::ErrorKind::InvalidData), "{error}");
                    assert!(reader.next().await.is_none());
                }
            }
        }
    });
}

/// Messages that come one after the other with their file descriptors each take their own FDs,
/// even when there are more such messages than sets of FDs may wait.
///
/// The sets that the messages took no longer count, whether a message took all of a set or a part
/// of it. So 3 sets may still wait after them.
#[test]
#[timeout(30000)]
fn fds_of_one_message_after_another() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        // Messages with an FD each, in their own writes, and then two in one write. That write
        // brings both FDs in one set, and the first message takes a part of it.
        let mut writes: Vec<Vec<_>> = (0..4).map(|_| vec![fd_pair()]).collect();
        writes.push(vec![fd_pair(), fd_pair()]);
        for pairs in &writes {
            let msgs: Vec<_> = pairs
                .iter()
                .map(|(_, theirs)| signal_with_fds(&[theirs]))
                .collect();
            let fds: Vec<_> = pairs.iter().map(|(_, theirs)| theirs.as_fd()).collect();
            send_raw(&client, &concat(&msgs), &fds);
            for (msg, (ours, _)) in msgs.iter().zip(pairs) {
                let read = next(&mut reader).await;
                assert_eq!(read.data().bytes(), msg.data().bytes());
                assert_eq!(read.data().fds().len(), 1);
                assert_end_of(read.data().fds()[0].as_fd(), ours);
            }
        }

        // 3 sets, each sent ahead of the message that counts them all.
        let pairs = [fd_pair(), fd_pair(), fd_pair()];
        for (byte, (_, theirs)) in (1..).zip(&pairs) {
            let msg = signal(10, byte);
            send_raw(&client, msg.data().bytes(), &[theirs.as_fd()]);
            assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
        }
        let theirs: Vec<_> = pairs.iter().map(|(_, theirs)| theirs).collect();
        send_raw(&client, signal_with_fds(&theirs).data().bytes(), &[]);
        let read = next(&mut reader).await;
        assert_eq!(read.data().fds().len(), pairs.len());
        for (fd, (ours, _)) in read.data().fds().iter().zip(&pairs) {
            assert_end_of(fd.as_fd(), ours);
        }
    });
}

/// EOF at the end of a message ends the stream. EOF in the middle of a message, before its primary
/// header is in or after, ends the stream too, with an error first.
#[test]
#[timeout(30000)]
fn end_of_the_input() {
    crate::testing::block_on(async {
        let msg = signal(100, 1);
        let bytes = msg.data().bytes();
        for sent in [bytes.len(), 5, 50] {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            send_raw(&client, &bytes[..sent], &[]);
            client.shutdown(Shutdown::Write).unwrap();

            if sent == bytes.len() {
                assert_eq!(next(&mut reader).await.data().bytes(), bytes);
            } else {
                let error = reader.next().await.unwrap().unwrap_err();
                assert!(is_io_error(&error, io::ErrorKind::UnexpectedEof), "{error}");
            }
            assert!(reader.next().await.is_none());
            assert!(reader.next().await.is_none());
        }
    });
}

/// A primary header that isn't one ends the input with an error, and so does the primary header of
/// a message longer than D-Bus lets a message be.
#[test]
#[timeout(30000)]
fn invalid_headers_end_the_input() {
    crate::testing::block_on(async {
        let bytes = signal(0, 0).data().bytes()[..16].to_vec();
        let mut unknown_endian = bytes.clone();
        unknown_endian[0] = b'x';
        // The length of the body, which reads the same in either byte order.
        let mut too_long = bytes;
        too_long[4..8].copy_from_slice(&u32::MAX.to_ne_bytes());

        for bytes in [unknown_endian, too_long] {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            send_raw(&client, &bytes, &[]);

            let error = reader.next().await.unwrap().unwrap_err();
            assert!(
                matches!(
                    error,
                    zbus::Error::IncorrectEndian | zbus::Error::ExcessData
                ),
                "{error}"
            );
            assert!(reader.next().await.is_none());
        }
    });
}

/// A message without the file descriptors that its header counts ends the input with an error.
#[test]
#[timeout(30000)]
fn missing_fds_end_the_input() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let (_ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);

        send_raw(&client, msg.data().bytes(), &[]);
        let error = reader.next().await.unwrap().unwrap_err();
        assert!(matches!(error, zbus::Error::MissingParameter(_)), "{error}");
        assert!(reader.next().await.is_none());
    });
}

/// Where the kernel drops the file descriptors that come in, as Linux does those that the process
/// has no room for, the messages before the first one that then lacks FDs are taken, those that
/// came in the same read included, and that one is an error that says why. The input ends after it.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn a_message_whose_fds_the_kernel_dropped_is_an_error() {
    if !in_own_process(
        module_path!(),
        "a_message_whose_fds_the_kernel_dropped_is_an_error",
    ) {
        return;
    }
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let (_ours, theirs) = fd_pair();
        let before = signal(10, 0);
        let lacking = signal_with_fds(&[&theirs]);
        // The first write brings no FD, so the read that takes it goes on to take the second.
        send_raw(&client, before.data().bytes(), &[]);
        send_raw(&client, lacking.data().bytes(), &[theirs.as_fd()]);

        let took = at_the_fd_limit(|| reader.next().now_or_never());
        let took = took.flatten().expect("the messages are there to read");
        assert_eq!(took.unwrap().data().bytes(), before.data().bytes());
        let error = reader.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), read::fds_dropped_error().to_string());
        assert!(reader.next().await.is_none());
    });
}

/// The file descriptors that come in after those that the kernel dropped close, rather than go to
/// the message that lacks those, which is an error.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn fds_after_those_that_the_kernel_dropped_close() {
    if !in_own_process(
        module_path!(),
        "fds_after_those_that_the_kernel_dropped_close",
    ) {
        return;
    }
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let mut reader = reader_of(bus);
        let (_ours, theirs) = fd_pair();
        let lacking = signal_with_fds(&[&theirs]);
        let (start, rest) = lacking.data().bytes().split_at(40);
        send_raw(&client, start, &[theirs.as_fd()]);
        assert!(at_the_fd_limit(|| reader.next().now_or_never()).is_none());

        // The next FD to come, which the message would take, is the only read end of a pipe.
        let write_end = {
            let (read_end, write_end) = io::pipe().unwrap();
            send_raw(&client, rest, &[read_end.as_fd()]);

            write_end
        };
        let error = reader.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), read::fds_dropped_error().to_string());
        assert_read_end_closed(&write_end);
    });
}

/// A message that is longer than the reader reads at a time counts for the client's user by its
/// whole length, from its start until it is whole. That includes the sender field that the reader
/// adds to it. If the bus may keep less than that for the user, the start of the message ends the
/// input with an error.
#[test]
#[timeout(30000)]
fn long_messages_count_for_their_user() {
    crate::testing::block_on(async {
        let msg = signal(10_000, 1);
        let bytes = msg.data().bytes();
        let with_sender = sender::add_sender(bytes, &name()).unwrap();
        let user = Users::new(Resources::bytes(with_sender.len())).user(uid());
        let (bus, client) = pair();
        let mut reader = Reader::new(bus, user.clone()).with_sender(name());

        for after_short in [false, true] {
            if after_short {
                // The buffer then has room for the whole message.
                send_raw(&client, signal(10, 2).data(), &[]);
                next(&mut reader).await;
            }
            for piece in [&bytes[..5_000], &bytes[5_000..6_000]] {
                send_raw(&client, piece, &[]);
                assert!(poll_once(&mut reader).await.is_pending());
                assert!(user.charge(&user, Resources::bytes(1)).is_err());
            }
            send_raw(&client, &bytes[6_000..], &[]);
            assert_eq!(next(&mut reader).await.data().bytes(), with_sender);
            assert!(user.charge(&user, Resources::bytes(1)).is_ok());
        }

        let _byte = user.charge(&user, Resources::bytes(1)).unwrap();
        send_raw(&client, &bytes[..5_000], &[]);
        let error = reader.next().await.unwrap().unwrap_err();
        assert!(is_io_error(&error, io::ErrorKind::QuotaExceeded), "{error}");
        assert!(reader.next().await.is_none());
    });
}

/// The file descriptors that no message took yet count for the client's user. A read that brings
/// more than the bus may keep for the user ends the input with an error.
#[test]
#[timeout(30000)]
fn waiting_fds_count_for_their_user() {
    crate::testing::block_on(async {
        let user = Users::new(Resources::fds(2)).user(uid());
        let (bus, client) = pair();
        let mut reader = Reader::new(bus, user.clone());
        let (_ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs, &theirs]);
        let (start, rest) = msg.data().bytes().split_at(20);

        for _ in 0..2 {
            send_raw(&client, start, &[theirs.as_fd(); 2]);
            assert!(poll_once(&mut reader).await.is_pending());
            assert!(user.charge(&user, Resources::fds(1)).is_err());
            send_raw(&client, rest, &[]);
            assert_eq!(next(&mut reader).await.data().fds().len(), 2);
            assert!(user.charge(&user, Resources::fds(1)).is_ok());
        }

        // One read brings a message with a file descriptor, and the start of another one along with
        // its file descriptor. Only that one is left waiting then.
        let msgs = [(); 2].map(|()| signal_with_fds(&[&theirs]));
        let bytes = concat(&msgs);
        let (bytes, last) = bytes.split_at(bytes.len() - 1);
        send_raw(&client, bytes, &[theirs.as_fd(); 2]);
        assert_eq!(next(&mut reader).await.data().fds().len(), 1);
        {
            let _fd = user.charge(&user, Resources::fds(1)).unwrap();
            assert!(user.charge(&user, Resources::fds(1)).is_err());
        }
        send_raw(&client, last, &[]);
        assert_eq!(next(&mut reader).await.data().fds().len(), 1);
        assert!(user.charge(&user, Resources::fds(2)).is_ok());

        let _fd = user.charge(&user, Resources::fds(1)).unwrap();
        send_raw(&client, start, &[theirs.as_fd(); 2]);
        let error = reader.next().await.unwrap().unwrap_err();
        assert!(is_io_error(&error, io::ErrorKind::QuotaExceeded), "{error}");
        assert!(reader.next().await.is_none());
    });
}

/// The bus takes everything that the client sent before the bus shut the client's socket down,
/// file descriptors and all, and then EOF.
///
/// This needs Linux, which keeps what a socket holds readable after the shutdown of its own reads.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn what_the_bus_reads_of_a_client_that_it_cut() {
    crate::testing::block_on(async {
        let (msgs, read, ours) = cut().await;

        assert_eq!(read.len(), msgs.len(), "{read:?}");
        for (read, msg) in read.iter().zip(&msgs) {
            let read = read.as_ref().unwrap();
            assert_eq!(read.data().bytes(), msg.data().bytes());
            assert_eq!(read.data().fds().len(), msg.data().fds().len());
        }
        assert_end_of(read[1].as_ref().unwrap().data().fds()[0].as_fd(), &ours);
    });
}

/// The bus takes nothing of what the client sent before the bus shut the client's socket down, only
/// EOF. This is because shutting down a socket's reads on macOS discards what the socket holds,
/// file descriptors and all.
#[cfg(not(target_os = "linux"))]
#[test]
#[timeout(30000)]
fn what_the_bus_reads_of_a_client_that_it_cut() {
    crate::testing::block_on(async {
        let (_, read, _) = cut().await;

        assert!(
            read.is_empty(),
            "The bus read what the client sent before it shut the socket down: {read:?}"
        );
    });
}

/// The messages that a client sent before the bus shut its socket down, the messages that the bus
/// read after the shutdown, until EOF, and one end of a socket pair.
///
/// The bus shuts a client's socket down once a write to the client failed. One of the messages
/// carries the other end of the socket pair as a file descriptor.
async fn cut() -> ([Message; 3], Vec<zbus::Result<Message>>, net::UnixStream) {
    let (bus, client) = pair();
    let mut reader = reader_of(bus.clone());
    let (ours, theirs) = fd_pair();
    let msgs = [signal(10, 1), signal_with_fds(&[&theirs]), signal(20, 2)];
    send_raw(&client, msgs[0].data().bytes(), &[]);
    send_raw(&client, msgs[1].data().bytes(), &[theirs.as_fd()]);
    send_raw(&client, msgs[2].data().bytes(), &[]);

    bus.shutdown(Shutdown::Both).unwrap();
    let mut read = Vec::new();
    while let Some(msg) = within(reader.next()).await {
        read.push(msg);
    }

    (msgs, read, ours)
}

// The writes, through the grouping of what is queued into writes, which can't be seen from the
// other end of a socket.

/// A write takes up to 16 messages, however small they are, as zbus's writes do. The rest of a
/// partly written message counts among them.
#[test]
fn writes_of_16_messages_at_most() {
    let mut outgoing = outgoing(vec![signal(10, 1); 20]);

    assert_eq!(outgoing.next_write(), (16, false));
    outgoing.front_written = 5;
    assert_eq!(outgoing.next_write(), (16, false));
    outgoing.chunks.drain(..16);
    outgoing.front_written = 0;
    assert_eq!(outgoing.next_write(), (4, false));
}

/// A write ends with the message that brings it to 16 KiB or more, as zbus's writes end. After a
/// write that ended in the middle of the first message, only what is left of it counts.
#[test]
fn writes_of_16_kib_or_a_message_more() {
    // 12 KiB and some, which the third message brings to 18.
    let six_kib = signal(6 * 1024, 1);
    assert_eq!(outgoing(vec![six_kib; 4]).next_write(), (3, false));

    // A message of 16 KiB or more is the last of its write.
    let mut long_first = outgoing([signal(20 * 1024, 1), signal(10, 2)]);
    assert_eq!(long_first.next_write(), (1, false));
    // Unless its first bytes went with a write before, which leave less than 16 KiB of it.
    long_first.front_written = 18 * 1024;
    assert_eq!(long_first.next_write(), (2, false));

    // However long the message that brings a write to 16 KiB is, its first bytes go in that write.
    let mut msgs = vec![signal(30, 1); 10];
    msgs.extend([signal(100 * 1024, 2), signal(30, 3)]);
    assert_eq!(outgoing(msgs).next_write(), (11, false));
}

/// A message with file descriptors goes in its own writes, and the first of those carries the FDs
/// with the message's first byte. The rest of a partly written message goes without FDs.
#[test]
fn messages_with_fds_go_alone() {
    let (_ours, theirs) = fd_pair();
    let mut outgoing = outgoing([
        signal(10, 1),
        signal_with_fds(&[&theirs]),
        signal(10, 2),
        signal(10, 3),
    ]);

    // The message before it goes without it.
    assert_eq!(outgoing.next_write(), (1, false));
    outgoing.chunks.pop_front();
    // It goes alone, with its FDs.
    assert_eq!(outgoing.next_write(), (1, true));
    // The rest of it too, without them.
    outgoing.front_written = 10;
    assert_eq!(outgoing.next_write(), (1, false));
    // And the messages after it go together.
    outgoing.chunks.pop_front();
    outgoing.front_written = 0;
    assert_eq!(outgoing.next_write(), (2, false));
}

// The writes, through a socket.

/// What a connection writes is read as the messages that the bus sent, each with its file
/// descriptors.
#[test]
#[timeout(30000)]
fn messages_are_written_with_their_fds() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let connection = connection(bus);
        let mut client = reader_of(Rc::new(client));
        let pairs = [fd_pair(), fd_pair(), fd_pair()];
        let msgs = [
            signal(10, 1),
            signal_with_fds(&[&pairs[0].1]),
            signal(10, 2),
            signal_with_fds(&[&pairs[1].1, &pairs[2].1]),
            signal(10, 3),
        ];

        send(&connection, &msgs);
        let mut read = Vec::new();
        for msg in &msgs {
            let msg_read = next(&mut client).await;
            assert_eq!(msg_read.data().bytes(), msg.data().bytes());
            assert_eq!(msg_read.data().fds().len(), msg.data().fds().len());
            read.push(msg_read);
        }
        let fds = read[1].data().fds().iter().chain(read[3].data().fds());
        for (fd, (ours, _)) in fds.zip(&pairs) {
            assert_end_of(fd.as_fd(), ours);
        }
    });
}

/// A message whose file descriptors Linux refuses to pass is dropped, and the connection tells the
/// bus of it, unless the client gets it as a monitor. The bus can send another message in its
/// place. The client gets the messages around it, and those that come later, with their FDs.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn message_whose_fds_the_kernel_refuses_is_dropped() {
    if !in_own_process(
        module_path!(),
        "message_whose_fds_the_kernel_refuses_is_dropped",
    ) {
        return;
    }
    drop_privileges();
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let all_dropped = Rc::new(RefCell::new(Vec::new()));
        let instead = Rc::new(RefCell::new(None));
        let on_fds_refused = {
            let (all_dropped, instead) = (all_dropped.clone(), instead.clone());

            move |dropped: Dropped<'_>| {
                let bytes = dropped.message().data().bytes().to_vec();
                all_dropped.borrow_mut().push(bytes);
                if let Some(msg) = instead.take() {
                    dropped.replace(msg);
                }
            }
        };
        let connection =
            Connection::new(&reader_of(bus), name(), true, charge()).on_fds_refused(on_fds_refused);
        let connection = Rc::new(connection);
        let mut client = reader_of(Rc::new(client));
        let (_ours, theirs) = fd_pair();
        let with_fds = signal_with_fds(&[&theirs]);
        let msgs = [signal(10, 1), with_fds.clone(), signal(10, 2)];

        let bytes = with_fds.data().bytes().to_vec();
        for (monitored, replacement, told) in [
            (false, None, vec![bytes.clone()]),
            (false, Some(signal(10, 3)), vec![bytes]),
            (true, None, vec![]),
        ] {
            instead.replace(replacement.clone());
            {
                let _refused = FdsRefused::new();
                for msg in &msgs {
                    let amounts = Resources::of(msg, &msg.header());
                    let queued = if monitored {
                        connection.queue_monitored(msg, amounts, connection.user())
                    } else {
                        connection.queue(msg, amounts, connection.user())
                    };
                    queued.unwrap();
                }
                connection.flush();
                let received = [Some(&msgs[0]), replacement.as_ref(), Some(&msgs[2])];
                for msg in received.into_iter().flatten() {
                    assert_eq!(next(&mut client).await.data().bytes(), msg.data().bytes());
                }
            }
            assert_eq!(all_dropped.take(), told);
            assert_eq!(connection.queued(), Resources::NONE);
        }

        send(&connection, &[with_fds]);
        assert_eq!(next(&mut client).await.data().fds().len(), 1);
        assert!(all_dropped.take().is_empty());
    });
}

/// The bus refuses a message with file descriptors for a client that didn't negotiate passing
/// them, and for no other client.
#[test]
#[timeout(30000)]
fn messages_that_a_client_takes() {
    crate::testing::block_on(async {
        let (_ours, theirs) = fd_pair();
        let with_fds = signal_with_fds(&[&theirs]);
        for (fd_passing, queued) in [(false, Err(Refusal::UnexpectedFds)), (true, Ok(()))] {
            let (bus, _client) = pair();
            let connection = Connection::new(&reader_of(bus), name(), fd_passing, charge());

            assert_eq!(queue(&connection, &with_fds, connection.user()), queued);
        }
    });
}

/// What the socket doesn't take at once is written as the client reads, in the order that the bus
/// queued it.
#[test]
#[timeout(30000)]
fn messages_wait_for_the_client_in_order() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let connection = connection(bus);
        // Each message takes several writes, as the socket takes no more than the fill at once.
        let msgs = b"abcd".map(|byte| signal(filled, byte));

        for batch in msgs.chunks(2) {
            send(&connection, batch);
        }
        read_fill(&client, filled).await;
        let sent = concat(&msgs);
        assert_eq!(read_exact(&client, sent.len()).await, sent);
    });
}

/// A flush leaves a task for what the client has yet to get, and only for that, however many writes
/// the flush took. That includes the file descriptors that the client has yet to read.
#[test]
#[timeout(30000)]
fn only_a_rest_takes_a_task() {
    crate::testing::block_on(async {
        let (_ours, theirs) = fd_pair();
        for num_msgs in 1..=8 {
            for last in [signal(10, 1), signal_with_fds(&[&theirs])] {
                let (bus, _client) = pair();
                let connection = connection(bus);
                // Each of these messages goes in a write of its own.
                let mut msgs = vec![signal(16 * 1024, 1); num_msgs];
                msgs.push(last);
                send(&connection, &msgs);

                let outgoing = connection.outgoing();
                let has_rest = !outgoing.chunks.is_empty() || outgoing.fds_in_flight.is_some();
                assert_eq!(connection.writer.borrow().is_some(), has_rest);
            }
        }
    });
}

/// Only Linux tells when a client has read its file descriptors. On other platforms, they count
/// until they are written. So a flush that writes everything leaves no task there, even if its last
/// write took file descriptors.
#[cfg(not(target_os = "linux"))]
#[test]
#[timeout(30000)]
fn fds_count_until_they_are_written() {
    crate::testing::block_on(async {
        // As many as a flush writes at most. Each of these messages goes in a write of its own.
        const NUM_MSGS: usize = 4;

        let (_ours, theirs) = fd_pair();
        let user = user_with_room_for_fds(NUM_MSGS);
        let (bus, _client) = pair();
        let connection = connection_of(bus, &user);
        send(&connection, &vec![signal_with_fds(&[&theirs]); NUM_MSGS]);

        assert!(connection.outgoing().chunks.is_empty());
        assert!(connection.writer.borrow().is_none());
        let _ = user.charge(&user, Resources::fds(NUM_MSGS)).unwrap();
    });
}

/// A flush whose write fails leaves a task only if the client has file descriptors to read. The bus
/// wrote those before, with a part of their message.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn failed_write_leaves_a_task_only_for_unread_fds() {
    crate::testing::block_on(async {
        let (_ours, theirs) = fd_pair();
        let with_fds = long_signal_with_fds(&[&theirs]);
        for (msg, has_unread_fds) in [(signal(10, 1), false), (with_fds, true)] {
            let (bus, client) = pair();
            let connection = connection(bus);
            queue(&connection, &msg, connection.user()).unwrap();
            if has_unread_fds {
                // The reader of the client writes like this to make room, and starts no task.
                let _ = connection.outgoing().write(connection.socket.as_fd());
                assert_ne!(connection.outgoing().front_written, 0);
            }
            client.shutdown(Shutdown::Read).unwrap();
            connection.flush();

            assert_disconnecting(&connection);
            assert_eq!(connection.writer.borrow().is_some(), has_unread_fds);
        }
    });
}

/// The queue gives back the room that a lot of messages took, once the client has read them.
#[test]
#[timeout(30000)]
fn queue_gives_its_room_back() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let connection = connection(bus);
        let msgs = vec![signal(10, 1); 1000];
        let capacity = || connection.outgoing().chunks.capacity();

        send(&connection, &msgs);
        assert!(capacity() >= msgs.len());
        read_fill(&client, filled).await;
        read_exact(&client, concat(&msgs).len()).await;
        assert!(capacity() < 100, "room for {} chunks", capacity());
    });
}

/// Each flush also writes what was left before. It doesn't leave that to the task that writes the
/// rest, whose turn may come much later.
#[test]
#[timeout(30000)]
fn flush_writes_what_was_left() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let connection = connection(bus);
        send(&connection, &[signal(100, 1)]);
        assert!(!connection.outgoing().chunks.is_empty());

        // The task has no turn, as nothing awaits here.
        read_fill_now(&client, filled);
        send(&connection, &[signal(100, 2)]);
        assert!(connection.outgoing().chunks.is_empty());
    });
}

/// The other tasks have their turn while the bus writes a long message to a client that reads as
/// fast as the bus writes.
#[test]
#[timeout(30000)]
fn long_message_to_a_client_that_reads_fast() {
    crate::testing::block_on(async {
        let (bus, client) = std_pair();
        let bus = UnixStream::from_std(&runtime::local().unwrap(), bus).unwrap();
        let connection = connection(Rc::new(bus));
        let msg = signal(32 * 1024 * 1024, 1);
        let len = msg.data().len();
        let client = net::UnixStream::from(client.as_fd().try_clone_to_owned().unwrap());
        client.set_nonblocking(false).unwrap();
        let reading = thread::spawn(move || {
            let mut buf = vec![0; 1024 * 1024];
            let mut read = 0;
            while read < len {
                read += (&client).read(&mut buf).unwrap();
            }
        });

        send(&connection, &[msg]);
        // The most that the bus wrote between two turns of a task that is always ready.
        let mut written = 0;
        let mut most = 0;
        let most = spawn_local(poll_fn(move |cx| {
            let outgoing = connection.outgoing();
            if outgoing.chunks.is_empty() {
                return Poll::Ready(most);
            }
            let before = mem::replace(&mut written, outgoing.front_written);
            most = most.max(written - before);
            cx.waker().wake_by_ref();

            Poll::Pending
        }))
        .await
        .unwrap();
        reading.join().unwrap();
        assert!(most <= 1024 * 1024, "{most} bytes in one turn");
    });
}

/// The bus keeps a message for the client's user for as long as the message is left to write. It
/// refuses the messages beyond what it may keep.
#[test]
#[timeout(30000)]
fn messages_count_for_the_user_of_the_client() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let msg = signal(100, 1);
        let user = user_with_room_for(1, &msg);
        let connection = connection_of(bus, &user);

        send(&connection, slice::from_ref(&msg));
        assert_eq!(connection.queued(), Resources::of(&msg, &msg.header()));
        let refusal = out_of(&user, Resource::Bytes);
        assert_eq!(queue(&connection, &msg, &user), Err(refusal));
        read_fill(&client, filled).await;
        let read = read_exact(&client, msg.data().len()).await;
        assert_eq!(read, msg.data().bytes());
        assert_eq!(connection.queued(), Resources::NONE);
        // Any number of them go through a socket that has room.
        for _ in 0..10 {
            send(&connection, slice::from_ref(&msg));
        }
    });
}

/// Once the client has read what it got, there is room for a long message that it sends, even if
/// the task that writes to the client had no turn since.
#[test]
#[timeout(30000)]
fn read_messages_make_room_at_once() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let msg = signal(5_000, 1);
        let user = user_with_room_for(1, &msg);
        let (mut reader, connection) = halves_of(bus, &user);
        send(&connection, slice::from_ref(&msg));
        let refusal = out_of(&user, Resource::Bytes);
        assert_eq!(queue(&connection, &msg, &user), Err(refusal));

        // The task has no turn, as nothing awaits here.
        read_fill_now(&client, filled);
        send_raw(&client, &msg.data().bytes()[..100], &[]);
        assert!(poll_once(&mut reader).await.is_pending());
        assert!(connection.outgoing().chunks.is_empty());
    });
}

/// On Linux, the file descriptors of a message count for the client's user until the client has
/// read them. The bus writes nothing more until then. The bytes of the message only count until
/// they are written.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn fds_count_until_the_client_reads_them() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let (_ours, theirs) = fd_pair();
        let with_fds = signal_with_fds(&[&theirs, &theirs]);
        let after = signal(10, 1);
        let resources = |msg: &Message| Chunk::Message(msg.clone()).resources();
        // Just enough room for a connection and both messages.
        let mut max = Connection::RESOURCES;
        max += resources(&with_fds);
        max += resources(&after);
        let user = Users::new(max).user(uid());
        let connection = connection_of(bus, &user);
        let mut client = reader_of(Rc::new(client));

        for _ in 0..3 {
            send(&connection, &[with_fds.clone(), after.clone()]);
            for _ in 0..10 {
                yield_now().await;
            }
            assert_eq!(connection.unwritten_len(), after.data().len());
            let bytes = Resources::bytes(resources(&with_fds).num_bytes);
            assert!(user.charge(&user, bytes).is_ok());
            let refusal = out_of(&user, Resource::Fds);
            assert_eq!(queue(&connection, &with_fds, &user), Err(refusal));

            assert_eq!(next(&mut client).await.data().fds().len(), 2);
            assert_eq!(next(&mut client).await.data().bytes(), after.data().bytes());
            assert!(user.charge(&user, Resources::fds(2)).is_ok());
        }
    });
}

/// Once the client has read the file descriptors that it got, there is room for those that it
/// sends, even if the task that writes to the client had no turn since.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn read_fds_make_room_at_once() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let (_ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs, &theirs]);
        let user = user_with_room_for_fds(2);
        let (mut reader, connection) = halves_of(bus, &user);
        let client = Rc::new(client);
        let mut client_reader = reader_of(client.clone());

        for _ in 0..3 {
            send(&connection, slice::from_ref(&msg));
            assert!(queue(&connection, &msg, &user).is_err());
            assert_eq!(next(&mut client_reader).await.data().fds().len(), 2);

            send_raw(&client, msg.data().bytes(), &[theirs.as_fd(); 2]);
            let Poll::Ready(Some(Ok(sent))) = poll_once(&mut reader).await else {
                panic!("the bus didn't take what the client sent");
            };
            assert_eq!(sent.data().fds().len(), 2);
        }
    });
}

/// The file descriptors that a client got make room as soon as the client closes its end, even if
/// it never read them. That includes those of a message that the bus only wrote a part of. So the
/// bus still takes the ones that the client sent before.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn unread_fds_make_room_once_the_client_goes() {
    let (_ours, theirs) = fd_pair();
    let whole = signal_with_fds(&[&theirs, &theirs]);
    let long = long_signal_with_fds(&[&theirs, &theirs]);
    for msg in [&whole, &long] {
        crate::testing::block_on(async {
            let (bus, client) = pair();
            let (mut reader, connection) = halves_of(bus.clone(), &user_with_room_for_fds(2));
            send(&connection, slice::from_ref(msg));
            {
                let client = client;
                send_raw(&client, whole.data().bytes(), &[theirs.as_fd(); 2]);
            }
            // A child process of another test may have a copy of the client's end for a moment. The
            // task that writes to the client has no turn meanwhile.
            while socket::has_unread(bus.as_fd()) {
                thread::yield_now();
            }

            let Poll::Ready(Some(Ok(sent))) = poll_once(&mut reader).await else {
                panic!("the bus didn't take what the client sent");
            };
            assert_eq!(sent.data().fds().len(), 2);
        });
    }
}

/// A connection that the bus closed stays, and counts for the client's user, until the client has
/// read the file descriptors that it got, or closed its end. That includes those of a message that
/// the bus only wrote a part of.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn closed_connection_with_unread_fds() {
    let (_ours, theirs) = fd_pair();
    let whole = signal_with_fds(&[&theirs, &theirs]);
    let long = long_signal_with_fds(&[&theirs, &theirs]);
    let num_bytes = Chunk::Message(long.clone()).resources().num_bytes;
    for (msg, num_queued_bytes) in [(whole, 0), (long, num_bytes)] {
        for reads in [true, false] {
            crate::testing::block_on(async {
                let (bus, client) = pair();
                let user = user_with_room_for_fds(2);
                let connection = {
                    let connection = connection_of(bus, &user);
                    send(&connection, slice::from_ref(&msg));
                    // The file descriptors are on their way to the client. Closing the connection
                    // doesn't free them, so they don't count as queued.
                    assert_eq!(connection.queued(), Resources::bytes(num_queued_bytes));
                    connection.close();
                    assert_disconnecting(&connection);

                    Rc::downgrade(&connection)
                };
                for _ in 0..10 {
                    yield_now().await;
                }
                assert_eq!(connection.strong_count(), 1);
                assert!(user.charge(&user, Resources::fds(1)).is_err());

                if reads {
                    let read = within(read_to_end(&client)).await;
                    assert_eq!(read, msg.data().bytes()[..read.len()]);
                } else {
                    drop(client);
                }
                within(async {
                    while connection.strong_count() > 0 {
                        yield_now().await;
                    }
                })
                .await;
                // Nothing counts for the user any more.
                let all = Resources::fds(Connection::RESOURCES.num_fds + 2);
                assert!(user.charge(&user, all).is_ok());
            });
        }
    }
}

/// On other platforms than Linux, nothing tells when a client has read its file descriptors. There,
/// closing a connection frees those of a message that the bus only wrote a part of. So they count
/// as queued.
#[cfg(not(target_os = "linux"))]
#[test]
#[timeout(30000)]
fn closed_connection_frees_fds_of_a_partly_written_message() {
    crate::testing::block_on(async {
        let (_ours, theirs) = fd_pair();
        let long = long_signal_with_fds(&[&theirs, &theirs]);
        let (bus, _client) = pair();
        let user = user_with_room_for_fds(2);
        let connection = connection_of(bus, &user);
        send(&connection, slice::from_ref(&long));

        assert!(connection.outgoing().front_written > 0);
        assert_eq!(connection.queued(), Chunk::Message(long).resources());
        connection.close();
        let _ = user.charge(&user, Resources::fds(2)).unwrap();
    });
}

/// The bus keeps a message on behalf of the user that sent it. A user other than the client's gets
/// only a share of what the bus may keep.
#[test]
#[timeout(30000)]
fn messages_count_on_behalf_of_their_sender() {
    crate::testing::block_on(async {
        let (bus, _client) = pair();
        fill(&bus);
        let msg = signal(100, 1);
        let user = user_with_room_for(3, &msg);
        let sender = Users::new(Resources::MAX_PER_USER).user(uid() + 1);
        let connection = connection_of(bus, &user);

        assert_eq!(queue(&connection, &msg, &sender), Ok(()));
        let refusal = out_of(&user, Resource::Bytes);
        assert_eq!(queue(&connection, &msg, &sender), Err(refusal));
        assert_eq!(queue(&connection, &msg, &user), Ok(()));
    });
}

/// A client gets no message if the bus disconnects it while it makes room for the message.
#[test]
#[timeout(30000)]
fn client_disconnected_to_make_room() {
    crate::testing::block_on(async {
        let (bus, _client) = pair();
        let connection = Rc::new_cyclic(|connection: &Weak<Connection>| {
            let connection = connection.clone();
            // The bus writes to its clients to make room. A write that fails does the same.
            let make_room = move || connection.upgrade().unwrap().close();
            let user = Users::with_make_room(Connection::RESOURCES, make_room).user(uid());
            let charge = user.charge(&user, Connection::RESOURCES).unwrap();

            Connection::new(&Reader::new(bus, user), name(), true, charge)
        });

        let queued = queue(&connection, &signal(10, 1), connection.user());
        assert_eq!(queued, Ok(()));
        assert_disconnecting(&connection);
    });
}

/// The bus can disconnect a client in the middle of a read from it. The read needs room, so the bus
/// writes to the client, and that write fails. What was left to write no longer counts then. So the
/// bus still takes what the client sent.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn client_disconnected_to_make_room_for_what_it_sends() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        fill(&bus);
        let (mut reader, connection) = halves_of(bus, &user_with_room_for_fds(1));
        let (_ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);
        // The socket has no room for this, so a task waits to write it.
        send(&connection, slice::from_ref(&msg));
        yield_now().await;

        send_raw(&client, msg.data().bytes(), &[theirs.as_fd()]);
        client.shutdown(Shutdown::Read).unwrap();
        let Poll::Ready(Some(Ok(sent))) = poll_once(&mut reader).await else {
            panic!("the bus didn't take what the client sent");
        };
        assert_eq!(sent.data().fds().len(), 1);
        assert_disconnecting(&connection);
        assert!(within(reader.next()).await.is_none());
        // The task ends, because nothing is left to write.
        within(async {
            while Rc::strong_count(&connection) > 1 {
                yield_now().await;
            }
        })
        .await;
    });
}

/// A write that fails because the client shut its end down disconnects the client. The bus sends it
/// nothing more.
#[test]
#[timeout(30000)]
fn failed_write_disconnects() {
    crate::testing::block_on(async {
        let connection = {
            let (bus, _client) = pair();

            connection(bus)
        };

        // A child process of another test may have a copy of the client's end for a moment. The
        // writes fail once that is closed too.
        within(async {
            while !connection.outgoing().disconnecting {
                send(&connection, &[signal(10, 1)]);
                yield_now().await;
            }
        })
        .await;
        assert_disconnecting(&connection);
        send(&connection, &[signal(10, 2)]);
        assert_disconnecting(&connection);
    });
}

/// A client that shut its writes down still gets what the bus queued for it, and then EOF, though
/// nothing but the task that writes holds the connection by then.
#[test]
#[timeout(30000)]
fn client_that_shut_its_writes_down_gets_the_rest() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let msgs = [signal(filled, 1), signal(10, 2)];
        {
            let connection = connection(bus);
            send(&connection, &msgs);
            client.shutdown(Shutdown::Write).unwrap();
        }

        read_fill(&client, filled).await;
        assert_eq!(within(read_to_end(&client)).await, concat(&msgs));
    });
}

/// The bus lets go of what is left to write to a client that closes its end, and of the connection,
/// though the bus has nothing more to send to the client.
#[test]
#[timeout(30000)]
fn client_that_goes_with_messages_left() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        fill(&bus);
        let user = user();
        let connection = {
            let connection = connection_of(bus, &user);
            send(&connection, &[signal(10, 1)]);

            Rc::downgrade(&connection)
        };
        {
            let _client = client;
            yield_now().await;
            assert_eq!(connection.strong_count(), 1);
        }

        within(async {
            while connection.strong_count() > 0 {
                yield_now().await;
            }
        })
        .await;
        assert!(user.charge(&user, Resources::MAX_PER_USER).is_ok());
    });
}

/// Closing a connection disconnects its client. What is left to write is dropped, and nothing more
/// is written. Closing the connection again does nothing. The client reads what its socket took
/// before, a partly written message included, and then EOF.
#[test]
#[timeout(30000)]
fn closed_connections_disconnect_their_clients() {
    crate::testing::block_on(async {
        let (bus, client) = pair();
        let filled = fill(&bus);
        let connection = connection(bus);
        // Room for some of the message, but not all of it.
        let taken = filled / 2;
        read_fill(&client, taken).await;
        let msg = signal(4 * filled, 1);
        send(&connection, slice::from_ref(&msg));

        for _ in 0..2 {
            connection.close();
            assert_disconnecting(&connection);
        }
        send(&connection, &[signal(10, 2)]);
        assert_disconnecting(&connection);

        read_fill(&client, filled - taken).await;
        let read = within(read_to_end(&client)).await;
        assert!(!read.is_empty() && read.len() < msg.data().len());
        assert_eq!(read, msg.data().bytes()[..read.len()]);
    });
}

// The handshake.

/// The answers to the commands that a client sends while the bus waits for `AUTH`, as zbus 6.4's
/// server gives them.
#[test]
#[timeout(30000)]
fn handshake_waiting_for_auth() {
    let me = id(uid());
    let other = id(uid() + 1);
    let ok = ok();
    check_conversations(&[
        // The client is the user that its socket reports, which `OK` says, and begins.
        (
            &[&format!("AUTH EXTERNAL {me}"), "BEGIN"],
            &[&ok],
            Ends::Begun(false),
        ),
        // The client claims to be another user, and then who it is.
        (
            &[
                &format!("AUTH EXTERNAL {other}"),
                &format!("AUTH EXTERNAL {me}"),
                "BEGIN",
            ],
            &[REJECTED, &ok],
            Ends::Begun(false),
        ),
        // An ID that isn't UTF-8, a user that isn't a number, or a number that a uid can't hold.
        (
            &["AUTH EXTERNAL ff", &format!("AUTH EXTERNAL {me}")],
            &[],
            Ends::Failed,
        ),
        (
            &[&format!("AUTH EXTERNAL {}", id("me")), "BEGIN"],
            &[],
            Ends::Failed,
        ),
        (
            &[&format!("AUTH EXTERNAL {}", id(-1)), "BEGIN"],
            &[],
            Ends::Failed,
        ),
        (
            &[&format!("AUTH EXTERNAL {}", id(1u64 << 32)), "BEGIN"],
            &[],
            Ends::Failed,
        ),
        // `EXTERNAL` without an initial response, which `DATA` asks for.
        (
            &["AUTH EXTERNAL", &format!("DATA {me}"), "BEGIN"],
            &[DATA, &ok],
            Ends::Begun(false),
        ),
        // No mechanism, which asks for the bus's mechanisms, and another mechanism.
        (
            &[
                "AUTH",
                "AUTH ANONYMOUS",
                "AUTH ANONYMOUS 7a627573",
                &format!("AUTH EXTERNAL {me}"),
                "BEGIN",
            ],
            &[REJECTED, REJECTED, REJECTED, &ok],
            Ends::Begun(false),
        ),
        // The client gives up, or tells of an error.
        (
            &[
                "CANCEL",
                "ERROR",
                "ERROR Something went wrong",
                &format!("AUTH EXTERNAL {me}"),
                "BEGIN",
            ],
            &[REJECTED, REJECTED, REJECTED, &ok],
            Ends::Begun(false),
        ),
        // Any other command.
        (
            &[
                "BEGIN",
                "DATA",
                &format!("DATA {me}"),
                "NEGOTIATE_UNIX_FD",
                &format!("OK {GUID}"),
                "REJECTED EXTERNAL",
                "AGREE_UNIX_FD",
                &format!("AUTH EXTERNAL {me}"),
                "BEGIN",
            ],
            &[ERROR, ERROR, ERROR, ERROR, ERROR, ERROR, ERROR, &ok],
            Ends::Begun(false),
        ),
    ]);
}

/// The answers to the commands that a client sends while the bus waits for the `DATA` of `AUTH
/// EXTERNAL`, as zbus 6.4's server gives them.
#[test]
#[timeout(30000)]
fn handshake_waiting_for_data() {
    let me = id(uid());
    let other = id(uid() + 1);
    let ok = ok();
    check_conversations(&[
        // No data: the client is the user that its socket reports.
        (
            &["AUTH EXTERNAL", "DATA", "BEGIN"],
            &[DATA, &ok],
            Ends::Begun(false),
        ),
        // The data is the user, as for an initial response. Another user is rejected, and the
        // client starts over. The user that its socket reports is accepted.
        (
            &[
                "AUTH EXTERNAL",
                &format!("DATA {other}"),
                "AUTH EXTERNAL",
                &format!("DATA {me}"),
                "BEGIN",
            ],
            &[DATA, REJECTED, DATA, &ok],
            Ends::Begun(false),
        ),
        (&["AUTH EXTERNAL", "DATA ff", "DATA"], &[DATA], Ends::Failed),
        // Any other command, `CANCEL` among them.
        (
            &[
                "AUTH EXTERNAL",
                &format!("AUTH EXTERNAL {me}"),
                "CANCEL",
                "ERROR",
                "BEGIN",
                "NEGOTIATE_UNIX_FD",
                "DATA",
                "BEGIN",
            ],
            &[DATA, ERROR, ERROR, ERROR, ERROR, ERROR, &ok],
            Ends::Begun(false),
        ),
    ]);
}

/// The answers to the commands that a client sends once it is authenticated, as zbus 6.4's server
/// gives them.
#[test]
#[timeout(30000)]
fn handshake_waiting_for_begin() {
    let auth = format!("AUTH EXTERNAL {}", id(uid()));
    let ok = ok();
    check_conversations(&[
        // The client asks to pass file descriptors.
        (
            &[&auth, "NEGOTIATE_UNIX_FD", "BEGIN"],
            &[&ok, AGREE_UNIX_FD],
            Ends::Begun(true),
        ),
        // The client gives up, or tells of an error, and starts over.
        (
            &[&auth, "CANCEL", &auth, "ERROR Oops", &auth, "BEGIN"],
            &[&ok, REJECTED, &ok, REJECTED, &ok],
            Ends::Begun(false),
        ),
        // Any other command.
        (
            &[&auth, &auth, "DATA", &format!("OK {GUID}"), "BEGIN"],
            &[&ok, ERROR, ERROR, ERROR],
            Ends::Begun(false),
        ),
    ]);
}

/// The handshake fails, without an answer, on a line that holds no command that zbus knows, such as
/// `AUTH` of a mechanism that zbus doesn't support. It also fails, without an answer, on a line
/// that isn't UTF-8, and at EOF.
#[test]
#[timeout(30000)]
fn handshake_fails_on_what_is_no_command() {
    let me = id(uid());
    check_conversations(&[
        (
            &["HELLO", &format!("AUTH EXTERNAL {me}")],
            &[],
            Ends::Failed,
        ),
        (
            &["AUTH EXTERNAL 3", &format!("AUTH EXTERNAL {me}")],
            &[],
            Ends::Failed,
        ),
        (
            &["AUTH DBUS_COOKIE_SHA1 31303030", "AUTH"],
            &[],
            Ends::Failed,
        ),
        (&["", "AUTH"], &[], Ends::Failed),
        (&["AUTH", "HELLO", "AUTH"], &[REJECTED], Ends::Failed),
        // EOF, after a whole line and in the middle of one.
        (&["AUTH"], &[REJECTED], Ends::Failed),
        (&[], &[], Ends::Failed),
    ]);
    let ends_in_a_line = format!("\0AUTH EXTERNAL {me}");
    let not_utf8 = b"\0AUTH EXTERNAL \xff\r\n";
    for input in [ends_in_a_line.as_bytes(), not_utf8] {
        let (answers, ends) = crate::testing::block_on(handshake(input, uid()));
        assert_eq!((answers.as_str(), ends), ("", Ends::Failed), "{input:?}");
    }
}

/// The handshake fails, without an answer, on a first line that doesn't start with the 0 byte that
/// a client sends first. It also fails, without an answer, on a line that doesn't end with `\r\n`,
/// such as a line that starts with `\n`, on which zbus's server panics.
#[test]
#[timeout(30000)]
fn handshake_fails_on_lines_that_are_not_lines() {
    let auth = format!("AUTH EXTERNAL {}", id(uid()));
    let without_nul = format!("{auth}\r\nBEGIN\r\n");
    let lf = format!("\0{auth}\nBEGIN\r\n");
    let lf_first = "\n\0AUTH\r\n".to_string();
    let lf_line = format!("\0{auth}\r\n\nBEGIN\r\n");
    for (input, answers) in [
        (without_nul, String::new()),
        (lf, String::new()),
        (lf_first, String::new()),
        (lf_line, ok()),
    ] {
        let (answered, ends) = crate::testing::block_on(handshake(input.as_bytes(), uid()));
        assert_eq!((answered, ends), (answers, Ends::Failed), "{input:?}");
    }
}

/// The handshake fails, without an answer, on a line that doesn't fit in the 4 KiB that the bus
/// reads at a time. It takes the longest line that fits.
#[test]
#[timeout(30000)]
fn handshake_fails_on_lines_longer_than_4_kib() {
    let auth = format!("\0AUTH EXTERNAL {}\r\n", id(uid()));
    // `\r\n` included, and the whitespace after a command ignored.
    let line = |len: usize| format!("{:len$}\r\n", "NEGOTIATE_UNIX_FD", len = len - 2);
    for (len, answers, ends) in [
        (
            4 * 1024,
            format!("{}{AGREE_UNIX_FD}", ok()),
            Ends::Begun(true),
        ),
        (4 * 1024 + 1, ok(), Ends::Failed),
    ] {
        let input = format!("{auth}{}BEGIN\r\n", line(len));
        let (answered, ended) = crate::testing::block_on(handshake(input.as_bytes(), uid()));
        assert_eq!((answered, ended), (answers, ends), "{len}");
    }
}

/// The bus reads each line of the handshake as it comes, however the client splits it into writes,
/// and answers each as the client waits for the answer.
#[test]
#[timeout(30000)]
fn handshake_line_by_line() {
    crate::testing::block_on(async {
        let (bus, client) = std_pair();
        let auth = format!("\0AUTH EXTERNAL {}\r\n", id(uid()));
        let talking = async {
            // A line in two writes, the second once the bus read the first.
            let (start, end) = auth.as_bytes().split_at(8);
            write_all(&client, start, &[]).await;
            yield_now().await;
            write_all(&client, end, &[]).await;
            assert_eq!(read_line(&client).await, ok());
            write_all(&client, b"NEGOTIATE_UNIX_FD\r\n", &[]).await;
            assert_eq!(read_line(&client).await, AGREE_UNIX_FD);
            write_all(&client, b"BEGIN\r\n", &[]).await;
        };

        let (accepted, ()) = join(
            Connection::accept(bus, &guid(), uid(), name(), charge()),
            talking,
        )
        .await;
        let (_reader, connection) = accepted.unwrap();
        assert!(connection.fd_passing);
    });
}

/// The other tasks of the bus have their turn after each answer of the handshake, even if the
/// client sends many lines at once.
#[test]
#[timeout(30000)]
fn handshake_of_many_lines_at_once() {
    crate::testing::block_on(async {
        let (bus, client) = std_pair();
        let num_lines = 5;
        let mut input = vec![0];
        input.extend(b"AUTH\r\n".repeat(num_lines));
        send_raw(&client, &input, &[]);
        let _accepting = zruntime::spawn_local(async move {
            Connection::accept(bus, &guid(), uid(), name(), charge()).await
        });

        // The most that the bus answered between two turns of a task that is always ready.
        let mut answered = 0;
        let mut most = 0;
        let most = zruntime::spawn_local(poll_fn(move |cx| {
            let before = mem::replace(&mut answered, unread(&client).unwrap());
            most = most.max(answered - before);
            if answered == num_lines * REJECTED.len() {
                return Poll::Ready(most);
            }
            cx.waker().wake_by_ref();

            Poll::Pending
        }))
        .await
        .unwrap();
        assert_eq!(most, REJECTED.len());
    });
}

/// `REJECTED` answers a client that claims to be the user that its socket reports, when the bus
/// authenticates another user. A zbus client then gives up.
#[test]
#[timeout(30000)]
fn handshake_of_another_user() {
    crate::testing::block_on(async {
        let (bus, client) = net::UnixStream::pair().unwrap();
        let (accepted, connected) = join(
            Connection::accept(bus, &guid(), uid() + 1, name(), charge()),
            zbus::connection::Builder::unix_stream(client).p2p().build(),
        )
        .await;

        let error = connected.unwrap_err();
        assert!(matches!(error, zbus::Error::Handshake(_)), "{error}");
        assert!(accepted.is_err());
    });
}

/// What the client sends after `BEGIN`, in the same write, file descriptors included, starts its
/// first message.
#[test]
#[timeout(30000)]
fn bytes_and_fds_after_begin_start_the_first_message() {
    crate::testing::block_on(async {
        let (bus, client) = std_pair();
        let (ours, theirs) = fd_pair();
        let first = signal_with_fds(&[&theirs]);
        let second = signal(10, 1);
        let mut input = format!(
            "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
            id(uid())
        )
        .into_bytes();
        input.extend_from_slice(first.data().bytes());
        send_raw(&client, &input, &[theirs.as_fd()]);

        let (mut reader, connection) = Connection::accept(bus, &guid(), uid(), name(), charge())
            .await
            .unwrap();
        assert!(connection.fd_passing);
        let read = next(&mut reader).await;
        assert_eq!(read.data().bytes(), first.data().bytes());
        assert_end_of(read.data().fds()[0].as_fd(), &ours);
        send_raw(&client, second.data().bytes(), &[]);
        assert_eq!(
            next(&mut reader).await.data().bytes(),
            second.data().bytes()
        );
        let answers = format!("{}{AGREE_UNIX_FD}", ok());
        assert_eq!(read_exact(&client, answers.len()).await, answers.as_bytes());
    });
}

/// File descriptors that come with the lines of the handshake, in up to 3 reads, wait for the first
/// message, which takes them. A fourth read that brings some fails the handshake.
///
/// The test writes each line only once the bus has answered the line before, so that each read
/// brings the FDs of one write.
#[test]
#[timeout(30000)]
fn fds_with_the_handshake() {
    crate::testing::block_on(async {
        for sets in [3, 4] {
            let (bus, client) = std_pair();
            let pairs: Vec<_> = (0..sets).map(|_| fd_pair()).collect();
            let theirs: Vec<_> = pairs.iter().map(|(_, theirs)| theirs).collect();
            let lines = [
                (format!("\0AUTH EXTERNAL {}\r\n", id(uid())), ok()),
                (
                    "NEGOTIATE_UNIX_FD\r\n".to_string(),
                    AGREE_UNIX_FD.to_string(),
                ),
                (
                    "NEGOTIATE_UNIX_FD\r\n".to_string(),
                    AGREE_UNIX_FD.to_string(),
                ),
            ];
            // The first message counts the FDs of the first 3 lines.
            let msg = signal_with_fds(&theirs[..3]);
            let talking = async {
                for ((line, answer), fd) in lines.iter().zip(&theirs) {
                    send_raw(&client, line.as_bytes(), &[fd.as_fd()]);
                    assert_eq!(&read_line(&client).await, answer);
                }
                // `BEGIN`, with the fourth FD if there is one, and the first message.
                let mut input = b"BEGIN\r\n".to_vec();
                input.extend_from_slice(msg.data().bytes());
                let fourth: Vec<_> = theirs[3..].iter().map(|fd| fd.as_fd()).collect();
                send_raw(&client, &input, &fourth);
            };

            let guid = guid();
            let accepting = Connection::accept(bus, &guid, uid(), name(), charge());
            let (accepted, ()) = join(accepting, talking).await;
            match sets {
                3 => {
                    let (mut reader, _connection) = accepted.unwrap();
                    let read = next(&mut reader).await;
                    assert_eq!(read.data().bytes(), msg.data().bytes());
                    for (fd, (ours, _)) in read.data().fds().iter().zip(&pairs) {
                        assert_end_of(fd.as_fd(), ours);
                    }
                }
                _ => {
                    let error = accepted.unwrap_err();
                    assert!(is_io_error(&error, io::ErrorKind::InvalidData), "{error}");
                }
            }
        }
    });
}

/// A zbus client connects, and its messages and the bus's go through, file descriptors and all.
#[test]
#[timeout(30000)]
fn zbus_client() {
    crate::testing::block_on(async {
        let (bus, client) = net::UnixStream::pair().unwrap();
        let (accepted, connected) = join(
            Connection::accept(bus, &guid(), uid(), name(), charge()),
            zbus::connection::Builder::unix_stream(client).p2p().build(),
        )
        .await;
        let (mut reader, connection) = accepted.unwrap();
        let client = connected.unwrap();
        assert!(connection.fd_passing);
        let mut stream = MessageStream::from(&client);

        let (ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);
        client.send(&msg).await.unwrap();
        let read = next(&mut reader).await;
        assert_eq!(read.header().member(), msg.header().member());
        assert_end_of(read.data().fds()[0].as_fd(), &ours);

        let (ours, theirs) = fd_pair();
        let msg = signal_with_fds(&[&theirs]);
        send(&Rc::new(connection), slice::from_ref(&msg));
        let received = within(stream.next()).await.unwrap().unwrap();
        assert_eq!(received.data().bytes(), msg.data().bytes());
        assert_end_of(received.data().fds()[0].as_fd(), &ours);
    });
}

/// The tests that need what Linux alone is known to do, or code that only the hand-over uses.
///
/// Linux alone has the hand-over.
#[cfg(target_os = "linux")]
mod linux {
    use super::{read::Unread, *};

    /// A client that closed its end of the socket while bytes that the bus sent it were still
    /// unread in it is read to its end all the same, though Linux reports such a close with
    /// `ECONNRESET`. The reader yields what the client sent, and then EOF, without an error.
    #[test]
    #[timeout(30000)]
    fn client_that_closed_with_bytes_unread() {
        crate::testing::block_on(async {
            let msgs = [signal(10, 1), signal(20, 2)];
            let mut reader = {
                let (bus, client) = pair();
                send_raw(&*bus, b"unread", &[]);
                send_raw(&client, &concat(&msgs), &[]);

                reader_of(bus)
            };

            for msg in &msgs {
                assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
            }
            assert!(within(reader.next()).await.is_none());
        });
    }

    /// A reader reports that the client shut its writes down, or closed its end, or that the bus
    /// shut the socket down, whatever the socket still holds to read, and not before.
    #[test]
    #[timeout(30000)]
    fn is_closed() {
        crate::testing::block_on(async {
            let (bus, client) = pair();
            let mut reader = reader_of(bus);
            assert!(!reader.is_closed());
            let msg = signal(10, 1);
            send_raw(&client, msg.data().bytes(), &[]);
            assert!(!reader.is_closed());
            client.shutdown(Shutdown::Write).unwrap();
            assert!(reader.is_closed());
            assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
            assert!(reader.next().await.is_none());

            let reader = {
                let (bus, client) = pair();
                send_raw(&client, msg.data().bytes(), &[]);

                reader_of(bus)
            };
            // If another test starts a process meanwhile, that one holds a copy of the client's end
            // until it runs its own program. The end only closes then.
            within(async {
                while !reader.is_closed() {
                    yield_now().await;
                }
            })
            .await;

            let (bus, _client) = pair();
            let reader = reader_of(bus.clone());
            bus.shutdown(Shutdown::Both).unwrap();
            assert!(reader.is_closed());
        });
    }

    /// A pause leaves what the client didn't take for the hand-over, whatever room the client makes
    /// from then on. A flush writes what the socket takes at once, and nothing after that.
    #[test]
    #[timeout(30000)]
    fn pause_leaves_the_rest_for_the_hand_over() {
        crate::testing::block_on(async {
            let (bus, client) = pair();
            let filled = fill(&bus);
            let connection = connection(bus);
            let msgs = [signal(10, 1), signal(4 * filled, 2)];
            let len = |msg: &Message| msg.data().len();
            send(&connection, &msgs[..1]);

            connection.pause();
            assert_eq!(Rc::strong_count(&connection), 1, "a task writes on");
            read_fill(&client, filled).await;
            assert_eq!(connection.unwritten_len(), len(&msgs[0]));
            connection.flush();
            assert_eq!(connection.unwritten_len(), 0);

            // Nothing is left to write by now. It's the same when the bus answers a call as it
            // settles.
            send(&connection, &msgs[1..]);
            assert_eq!(Rc::strong_count(&connection), 1, "a task writes on");
            let left = connection.unwritten_len();
            assert!(left > 0 && left < len(&msgs[1]));
            let sent = concat(&msgs);
            let written = sent.len() - left;
            assert_eq!(read_exact(&client, written).await, sent[..written]);
            assert_eq!(connection.unwritten_len(), left);
            assert!(!connection.is_disconnecting());
        });
    }

    /// A reader that took over the start of a message, and nothing more, reads the rest of the
    /// message off the socket once it comes, whether or not the start holds all of the message's
    /// primary header. The message is shorter than the reader reads at a time.
    #[test]
    #[timeout(30000)]
    fn taken_over_start_of_a_message() {
        crate::testing::block_on(async {
            let msg = signal(100, 1);
            let bytes = msg.data().bytes();
            for taken in [5, 30] {
                let (bus, client) = pair();
                let mut reader =
                    Reader::taken_over(bus, Outgoing::new(), user(), unread_bytes(&bytes[..taken]));

                assert!(poll_once(&mut reader).await.is_pending());
                send_raw(&client, &bytes[taken..], &[]);
                assert_eq!(next(&mut reader).await.data().bytes(), bytes);
                assert!(poll_once(&mut reader).await.is_pending());
            }
        });
    }

    /// A reader that took over a message longer than it reads at a time, or the start of one, and
    /// nothing more, yields the message once the rest of it has come, and then the messages after
    /// it. The file descriptors that the reader took over go to the first message that counts
    /// them. In the middle of such a message, the reader hands over what it has read of the
    /// message.
    #[test]
    #[timeout(30000)]
    fn taken_over_long_message() {
        crate::testing::block_on(async {
            let long = signal(10_000, 7);
            let bytes = long.data().bytes();
            let (bus, client) = pair();
            let mut reader =
                Reader::taken_over(bus.clone(), Outgoing::new(), user(), unread_bytes(bytes));
            assert_eq!(next(&mut reader).await.data().bytes(), bytes);
            assert!(poll_once(&mut reader).await.is_pending());

            let (ours, theirs) = fd_pair();
            let after = signal_with_fds(&[&theirs]);
            let start = Unread {
                fds: vec![theirs.try_clone().unwrap().into()],
                ..unread_bytes(&bytes[..3000])
            };
            let mut reader = Reader::taken_over(bus.clone(), Outgoing::new(), user(), start);
            assert!(poll_once(&mut reader).await.is_pending());
            send_raw(&client, &bytes[3000..6000], &[]);
            assert!(poll_once(&mut reader).await.is_pending());
            let start = reader.into_unread();
            assert_eq!(start.bytes, bytes[..6000]);
            assert_eq!(start.fds.len(), 1);

            let mut reader = Reader::taken_over(bus, Outgoing::new(), user(), start);
            let mut rest = bytes[6000..].to_vec();
            rest.extend_from_slice(after.data().bytes());
            send_raw(&client, &rest, &[]);
            assert_eq!(next(&mut reader).await.data().bytes(), bytes);
            let read = next(&mut reader).await;
            assert_eq!(read.data().bytes(), after.data().bytes());
            assert_end_of(read.data().fds()[0].as_fd(), &ours);
        });
    }

    /// A reader that took over the start of a long message, to which the previous instance added a
    /// sender field, yields the message with that one field.
    #[test]
    #[timeout(30000)]
    fn taken_over_long_message_with_a_sender() {
        crate::testing::block_on(async {
            let long = signal(10_000, 7);
            let bytes = long.data().bytes();
            let expected = sender::add_sender(bytes, &name()).unwrap();
            let (bus, client) = pair();
            let mut reader = reader_of(bus.clone()).with_sender(name());
            send_raw(&client, &bytes[..6000], &[]);
            assert!(poll_once(&mut reader).await.is_pending());
            let unread = reader.into_unread();
            assert_eq!(unread.bytes, expected[..unread.bytes.len()]);

            let mut reader =
                Reader::taken_over(bus, Outgoing::new(), user(), unread).with_sender(name());
            send_raw(&client, &bytes[6000..], &[]);
            assert_eq!(next(&mut reader).await.data().bytes(), expected);
            assert!(poll_once(&mut reader).await.is_pending());
        });
    }

    /// A reader that took over the start of a long message goes on where the previous one was. It
    /// keeps the bytes as they are, even if the previous one added no sender field because the
    /// header came with more than one read. The message counts for the client's user as much as
    /// before, and gets the field once it is whole.
    #[test]
    #[timeout(30000)]
    fn taken_over_long_message_stays_as_it_is() {
        crate::testing::block_on(async {
            let long = signal(10_000, 7);
            let bytes = long.data().bytes();
            for num_read in [3000, 6000] {
                let user = Users::new(Resources::bytes(bytes.len() + 1)).user(uid());
                let (bus, client) = pair();
                let mut reader = Reader::new(bus.clone(), user.clone()).with_sender(name());
                // The first piece tells the length of the message, and lacks most of its header.
                for piece in [&bytes[..20], &bytes[20..num_read]] {
                    send_raw(&client, piece, &[]);
                    assert!(poll_once(&mut reader).await.is_pending());
                }

                for _ in 0..3 {
                    assert!(user.charge(&user, Resources::bytes(1)).is_ok());
                    assert!(user.charge(&user, Resources::bytes(2)).is_err());
                    let unread = reader.into_unread();
                    assert_eq!(unread.bytes, bytes[..num_read]);
                    reader = Reader::taken_over(bus.clone(), Outgoing::new(), user.clone(), unread)
                        .with_sender(name());
                    assert!(poll_once(&mut reader).await.is_pending());
                }

                send_raw(&client, &bytes[num_read..], &[]);
                let expected = sender::add_sender(bytes, &name()).unwrap();
                assert_eq!(next(&mut reader).await.data().bytes(), expected);
                assert!(user.charge(&user, Resources::bytes(2)).is_ok());
            }
        });
    }

    /// The file descriptors that a reader took over count for the client's user until a message
    /// takes them, even beyond what the bus may keep for the user.
    #[test]
    #[timeout(30000)]
    fn taken_over_fds_count_for_their_user() {
        crate::testing::block_on(async {
            let user = Users::new(Resources::fds(1)).user(uid());
            let (bus, client) = pair();
            let (_ours, theirs) = fd_pair();
            let msg = signal_with_fds(&[&theirs, &theirs]);
            let (start, rest) = msg.data().bytes().split_at(20);
            let start = Unread {
                fds: [(); 2].map(|()| theirs.try_clone().unwrap().into()).into(),
                ..unread_bytes(start)
            };
            let mut reader = Reader::taken_over(bus, Outgoing::new(), user.clone(), start);

            assert!(user.charge(&user, Resources::fds(1)).is_err());
            send_raw(&client, rest, &[]);
            assert_eq!(next(&mut reader).await.data().fds().len(), 2);
            assert!(user.charge(&user, Resources::fds(1)).is_ok());
        });
    }

    /// A reader that took over a message and then the start of a message longer than it reads at a
    /// time yields the message, then the long message once the rest of it has come, and then the
    /// messages after it. A reader that read both at once hands such bytes over.
    #[test]
    #[timeout(30000)]
    fn taken_over_message_and_the_start_of_a_long_one() {
        crate::testing::block_on(async {
            let (bus, client) = pair();
            let msg = signal(100, 1);
            let long = signal(10_000, 2);
            let bytes = long.data().bytes();
            let mut both = msg.data().bytes().to_vec();
            both.extend_from_slice(&bytes[..3000]);
            let mut reader = Reader::taken_over(bus, Outgoing::new(), user(), unread_bytes(&both));
            assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
            assert!(poll_once(&mut reader).await.is_pending());

            // The rest of the long message, and messages that come to several times what the
            // reader reads at a time, in one write.
            let after: Vec<_> = (0..100).map(|n| signal(100, n)).collect();
            let mut sent = bytes[3000..].to_vec();
            sent.extend(concat(&after));
            send_raw(&client, &sent, &[]);
            assert_eq!(next(&mut reader).await.data().bytes(), bytes);
            for msg in &after {
                assert_eq!(next(&mut reader).await.data().bytes(), msg.data().bytes());
            }
            assert!(poll_once(&mut reader).await.is_pending());
        });
    }

    /// `bytes` alone, as what a reader read and no message took.
    fn unread_bytes(bytes: &[u8]) -> Unread {
        Unread {
            bytes: bytes.to_vec(),
            ..Unread::default()
        }
    }
}

/// Whether `error` is an I/O error of `kind`.
pub(super) fn is_io_error(error: &zbus::Error, kind: io::ErrorKind) -> bool {
    matches!(error, zbus::Error::InputOutput(e) if e.kind() == kind)
}

/// How a handshake ends: with `BEGIN`, and whether the client asked to pass file descriptors, or
/// with a failure.
#[derive(Debug, PartialEq, Eq)]
enum Ends {
    Begun(bool),
    Failed,
}

/// Check that the bus gives the answers that each of `conversations` lists, and that the handshake
/// ends as the conversation says.
///
/// In each conversation, the client sends the lines that the conversation lists, and then shuts
/// its writes down.
fn check_conversations(conversations: &[(&[&str], &[&str], Ends)]) {
    for (lines, answers, ends) in conversations {
        let mut input = vec![0];
        for line in lines.iter() {
            input.extend_from_slice(line.as_bytes());
            input.extend_from_slice(b"\r\n");
        }
        let (answered, ended) = crate::testing::block_on(handshake(&input, uid()));
        assert_eq!(
            (answered, &ended),
            (answers.concat(), ends),
            "the answers to {lines:?}"
        );
    }
}

/// What the bus answers a client that sends `input` and then shuts its writes down, and how the
/// handshake ends, when the bus authenticates the user `uid`.
async fn handshake(input: &[u8], uid: u32) -> (String, Ends) {
    let (bus, client) = std_pair();
    let talking = async {
        write_all(&client, input, &[]).await;
        client.shutdown(Shutdown::Write).unwrap();
    };
    let (accepted, ()) = join(
        Connection::accept(bus, &guid(), uid, name(), charge()),
        talking,
    )
    .await;
    let ends = match accepted {
        Ok((_reader, connection)) => Ends::Begun(connection.fd_passing),
        Err(_) => Ends::Failed,
    };
    // The bus has let go of the socket, so the client reads EOF after the answers.
    let answers = within(read_to_end(&client)).await;

    (String::from_utf8(answers).unwrap(), ends)
}

/// The answer of a line, read off `client` once it is whole, `\r\n` included.
async fn read_line(client: &UnixStream<Local>) -> String {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        line.extend(read_exact(client, 1).await);
    }

    String::from_utf8(line).unwrap()
}

/// `id` as `EXTERNAL` has it, in decimal, in hex.
fn id(id: impl Display) -> String {
    id.to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `OK` that the bus answers with.
fn ok() -> String {
    format!("OK {GUID}\r\n")
}

/// The answer to a client that isn't who it claims to be, or that gives up.
///
/// It names the one mechanism of the bus.
const REJECTED: &str = "REJECTED EXTERNAL\r\n";
/// The answer to `AUTH EXTERNAL` without an initial response, which asks for it.
const DATA: &str = "DATA\r\n";
/// The answer to a command that has no place where the client sends it.
const ERROR: &str = "ERROR Unsupported or misplaced command\r\n";
/// The answer to `NEGOTIATE_UNIX_FD`.
const AGREE_UNIX_FD: &str = "AGREE_UNIX_FD\r\n";

/// [`GUID`], as `Connection::accept` takes it.
fn guid() -> OwnedGuid {
    Guid::try_from(GUID).unwrap().into()
}

/// The GUID of the bus of the tests.
const GUID: &str = "0123456789abcdef0123456789abcdef";

/// The bus's end of a pair of connected sockets, and the client's end, both on the runtime that
/// runs the test.
pub(super) fn pair() -> (Rc<UnixStream<Local>>, UnixStream<Local>) {
    let (bus, client) = UnixStream::pair(&runtime::local().unwrap()).unwrap();

    (Rc::new(bus), client)
}

/// The bus's end of a pair of connected sockets, as `Connection::accept` takes it, and the client's
/// end, on the runtime that runs the test.
fn std_pair() -> (net::UnixStream, UnixStream<Local>) {
    let (bus, client) = net::UnixStream::pair().unwrap();
    let client = UnixStream::from_std(&runtime::local().unwrap(), client).unwrap();

    (bus, client)
}

/// A connection to the client of [`user`] at the other end of `bus`. The client passes file
/// descriptors.
fn connection(bus: Rc<UnixStream<Local>>) -> Rc<Connection> {
    connection_of(bus, &user())
}

/// A connection to the client of `user` at the other end of `bus`. The client passes file
/// descriptors.
fn connection_of(bus: Rc<UnixStream<Local>>, user: &User) -> Rc<Connection> {
    halves_of(bus, user).1
}

/// Both halves of a connection to the client of [`user`] at the other end of `bus`. The client
/// passes file descriptors.
#[cfg(target_os = "linux")]
pub(super) fn halves(bus: Rc<UnixStream<Local>>) -> (Reader, Rc<Connection>) {
    halves_of(bus, &user())
}

/// Both halves of a connection to the client of `user` at the other end of `bus`. The client passes
/// file descriptors.
pub(super) fn halves_of(bus: Rc<UnixStream<Local>>, user: &User) -> (Reader, Rc<Connection>) {
    let reader = Reader::new(bus, user.clone());
    let charge = user.charge(user, Connection::RESOURCES).unwrap();
    let connection = Connection::new(&reader, name(), true, charge);

    (reader, Rc::new(connection))
}

/// The reader of the client of [`user`] at the other end of `bus`.
pub(super) fn reader_of(bus: Rc<UnixStream<Local>>) -> Reader {
    Reader::new(bus, user())
}

/// What is left to write to a client of [`user`]: `msgs`.
fn outgoing<M>(msgs: M) -> Outgoing
where
    M: IntoIterator<Item = Message>,
{
    let user = user();
    let mut outgoing = Outgoing::new();
    for msg in msgs {
        let chunk = Chunk::Message(msg);
        let charge = user.charge(&user, chunk.resources()).unwrap();
        outgoing.push(chunk, charge);
    }

    outgoing
}

/// The user that runs the tests, with just enough room for `num_fds` file descriptors besides those
/// of a connection.
fn user_with_room_for_fds(num_fds: usize) -> User {
    let max = Resources {
        num_fds: Connection::RESOURCES.num_fds + num_fds,
        ..Resources::MAX_PER_USER
    };

    Users::new(max).user(uid())
}

/// The user that runs the tests, with just enough room for a connection and for `num_msgs` times
/// `msg` to write.
fn user_with_room_for(num_msgs: usize, msg: &Message) -> User {
    let mut max = Connection::RESOURCES;
    for _ in 0..num_msgs {
        max += Chunk::Message(msg.clone()).resources();
    }

    Users::new(max).user(uid())
}

/// The refusal to keep a message for a client of `user` because the bus keeps as many `resource`
/// for the user as it may.
fn out_of(user: &User, resource: Resource) -> Refusal {
    Refusal::QuotaExceeded(QuotaExceeded {
        uid: user.uid(),
        resource,
    })
}

/// The charge of a connection of [`user`].
fn charge() -> Charge {
    let user = user();

    user.charge(&user, Connection::RESOURCES).unwrap()
}

/// The user that runs the tests, with nothing charged to it yet and the default maximum.
pub(super) fn user() -> User {
    Users::new(Resources::MAX_PER_USER).user(uid())
}

/// The uid of this process, which its sockets report.
pub(super) fn uid() -> u32 {
    crate::process::getuid()
}

/// The unique name of the client of the tests.
pub(super) fn name() -> OwnedUniqueName {
    OwnedUniqueName::try_from(":busd.1").unwrap()
}

/// The start of a message whose header tells that it is longer than [`LONG_MESSAGE`].
#[cfg(target_os = "linux")]
fn start_of_a_long_message() -> Vec<u8> {
    let mut bytes = signal(0, 0).data().to_vec();
    // The length of the body.
    bytes[4..8].copy_from_slice(&u32::try_from(LONG_MESSAGE).unwrap().to_ne_bytes());

    bytes
}

/// A signal with `len` times `byte` in its body.
pub(super) fn signal(len: usize, byte: u8) -> Message {
    Message::signal("/org/busd/Test", "org.busd.Test", "Bytes")
        .build(&(Bytes::new(&vec![byte; len]),))
        .unwrap()
}

/// A signal that carries duplicates of `fds`.
pub(super) fn signal_with_fds(fds: &[&net::UnixStream]) -> Message {
    let fds: Vec<_> = fds.iter().map(|&fd| Fd::from(fd)).collect();

    Message::signal("/org/busd/Test", "org.busd.Test", "Fds")
        .build(&(fds,))
        .unwrap()
}

/// A signal that carries duplicates of `fds`, longer than what a socket holds.
pub(super) fn long_signal_with_fds(fds: &[&net::UnixStream]) -> Message {
    let fds: Vec<_> = fds.iter().map(|&fd| Fd::from(fd)).collect();

    Message::signal("/org/busd/Test", "org.busd.Test", "Fds")
        .build(&(fds, Bytes::new(&vec![0; 4 * 1024 * 1024])))
        .unwrap()
}

/// The bytes of `msgs`, one after the other.
pub(super) fn concat(msgs: &[Message]) -> Vec<u8> {
    msgs.iter()
        .flat_map(|msg| msg.data().bytes())
        .copied()
        .collect()
}

/// A pair of sockets.
///
/// A test passes the second as a file descriptor, and identifies it by what comes out of the first,
/// which doesn't block.
pub(super) fn fd_pair() -> (net::UnixStream, net::UnixStream) {
    let (ours, theirs) = net::UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();

    (ours, theirs)
}

/// Assert that `fd` is the socket whose peer is `ours`, as a byte written to it comes out of
/// `ours`.
fn assert_end_of(fd: BorrowedFd<'_>, ours: &net::UnixStream) {
    let theirs = net::UnixStream::from(fd.try_clone_to_owned().unwrap());
    (&theirs).write_all(b"!").unwrap();
    let mut byte = [0];
    (&*ours).read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"!");
}

/// The next message that `reader` yields, as soon as it is whole.
pub(super) async fn next(reader: &mut Reader) -> Message {
    within(reader.next()).await.unwrap().unwrap()
}

/// What `reader` yields at once, polled once, whatever share of I/O operations the poll of the
/// test has left.
pub(super) async fn poll_once(reader: &mut Reader) -> Poll<Option<zbus::Result<Message>>> {
    zruntime::unconstrained(async { poll!(pin!(reader.next())) }).await
}

/// Queue `msgs` for the client of `connection`, on behalf of its own user. Then write to it like
/// the bus does.
pub(super) fn send(connection: &Rc<Connection>, msgs: &[Message]) {
    for msg in msgs {
        queue(connection, msg, connection.user()).unwrap();
    }
    connection.flush();
}

/// Queue `msg` for the client of `connection`, on behalf of the user `sender`.
pub(super) fn queue(connection: &Connection, msg: &Message, sender: &User) -> Result<(), Refusal> {
    connection.queue(msg, Resources::of(msg, &msg.header()), sender)
}

/// Assert that the bus is disconnecting the client of `connection`, and that the queue of what is
/// left to write to it takes up no room.
fn assert_disconnecting(connection: &Connection) {
    let outgoing = connection.outgoing();
    assert!(outgoing.disconnecting);
    assert_eq!(outgoing.chunks.capacity(), 0);
    assert_eq!(outgoing.queued(), Resources::NONE);
}

/// Fill the socket of `bus` with [`FILL`] until a write would block, and return how many bytes
/// that took.
///
/// The writes go through a non-blocking duplicate of the socket.
pub(super) fn fill(bus: &UnixStream<Local>) -> usize {
    // The duplicate shares the mode of the socket, which the runtime set to non-blocking.
    let duplicate = net::UnixStream::from(bus.as_fd().try_clone_to_owned().unwrap());
    let chunk = vec![FILL; 64 * 1024];
    let mut filled = 0;
    // Writes of a byte last, so that not a byte more fits once one would block.
    for len in [chunk.len(), 1] {
        loop {
            match (&duplicate).write(&chunk[..len]) {
                Ok(written) => filled += written,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("Filling the socket failed: {e}"),
            }
        }
    }

    filled
}

/// Read `len` bytes of what [`fill`] wrote off `client`, as they come.
pub(super) async fn read_fill(client: &UnixStream<Local>, len: usize) {
    let read = read_exact(client, len).await;
    assert!(read.iter().all(|&byte| byte == FILL));
}

/// Read `len` bytes of what [`fill`] wrote off `client`, which are there to read already, without
/// letting the runtime run.
fn read_fill_now(client: &UnixStream<Local>, len: usize) {
    let mut read = vec![0; len];
    let mut got = 0;
    while got < len {
        let came = Socket::new(client)
            .recv(&mut read[got..])
            .expect("the bytes of the fill are there to read")
            .bytes()
            .len();
        assert_ne!(came, 0, "the input ended after {got} of {len} bytes");
        got += came;
    }
    assert!(read.iter().all(|&byte| byte == FILL));
}

/// What [`fill`] fills a socket with.
const FILL: u8 = b'#';

/// Write `bytes` to the socket of `client` in one write, with `fds` along with the first byte.
pub(super) fn send_raw(client: &impl AsFd, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
    let msg = zocket::Message::new(bytes).with_fds(fds);
    let sent = Socket::new(client).send(&msg).unwrap();
    assert_eq!(sent, bytes.len(), "the socket took only part of the write");
}

/// Write `byte` to the socket of `client` as urgent data, and return whether the kernel takes any.
///
/// Linux can be built without urgent data on unix sockets.
#[cfg(target_os = "linux")]
fn send_urgent(client: &impl AsFd, byte: u8) -> bool {
    let socket = client.as_fd().as_raw_fd();
    // SAFETY: The call reads one byte, from `byte`. The socket stays open for as long as the call
    // lasts.
    let sent = unsafe { libc::send(socket, (&raw const byte).cast(), 1, libc::MSG_OOB) };
    if sent == 1 {
        return true;
    }
    let error = io::Error::last_os_error();
    assert_eq!(error.raw_os_error(), Some(libc::EOPNOTSUPP), "{error}");

    false
}

/// Write all of `bytes` to `client`, with `fds` along with the first byte, as the socket takes
/// them.
pub(super) async fn write_all(client: &UnixStream<Local>, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
    let mut written = 0;
    let mut fds = fds;
    while written < bytes.len() {
        let msg = zocket::Message::new(&bytes[written..]).with_fds(fds);
        let sent = client
            .write_with(|stream| Socket::new(stream).send(&msg))
            .await
            .unwrap();
        written += sent;
        fds = &[];
    }
}

/// Read `len` bytes off `client`, as they come.
pub(super) async fn read_exact(client: &UnixStream<Local>, len: usize) -> Vec<u8> {
    recv_exact(client, len).await.0
}

/// Read `len` bytes off `client`, as they come, with the file descriptors that come along.
pub(super) async fn recv_exact(client: &UnixStream<Local>, len: usize) -> (Vec<u8>, Vec<OwnedFd>) {
    let mut bytes = vec![0; len];
    let mut fds = Vec::new();
    let mut read = 0;
    while read < len {
        let room = &mut bytes[read..];
        let (count, received) = client
            .read_with(|stream| {
                let msg = Socket::new(stream).recv(room)?;

                Ok((msg.bytes().len(), msg.into_fds()))
            })
            .await
            .unwrap();
        assert_ne!(count, 0, "the input ended after {read} of {len} bytes");
        read += count;
        fds.extend(received);
    }

    (bytes, fds)
}

/// Read what `client` reads until EOF.
///
/// A bus can close its end of the socket while what the client sent is still unread in it, as a
/// bus whose handshake with the client failed does. On Linux, the client's read then fails with
/// `ECONNRESET`, which [`Socket::recv`] takes for EOF. This takes `ECONNRESET` for EOF on other
/// platforms too.
pub(super) async fn read_to_end(client: &UnixStream<Local>) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buf = vec![0; 64 * 1024];
    loop {
        let came = client
            .read_with(|stream| {
                let msg = Socket::new(stream).recv(&mut buf)?;

                Ok(msg.bytes().len())
            })
            .await;
        match came {
            Ok(0) => return bytes,
            Ok(came) => bytes.extend_from_slice(&buf[..came]),
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return bytes,
            Err(e) => panic!("Reading what the bus wrote failed: {e}"),
        }
    }
}

/// How long a message is that a test only starts, in bytes.
#[cfg(target_os = "linux")]
const LONG_MESSAGE: usize = 100 * 1024 * 1024;

/// How much memory the process has in use, in bytes.
#[cfg(target_os = "linux")]
fn resident_memory() -> usize {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .unwrap();
    let kib: usize = line.trim().trim_end_matches(" kB").parse().unwrap();

    kib * 1024
}

/// Check that `write_end` has no read end open, which makes a write fail.
#[cfg(target_os = "linux")]
pub(super) fn assert_read_end_closed(write_end: &io::PipeWriter) {
    let written = (&*write_end).write(b"!");
    assert!(
        matches!(&written, Err(e) if e.kind() == io::ErrorKind::BrokenPipe),
        "a read end is open: {written:?}"
    );
}

/// What `f` gives, called while the process has as many file descriptors open as it may, so that
/// opening or duplicating an FD in `f` fails.
#[cfg(target_os = "linux")]
pub(super) fn at_the_fd_limit<F, T>(f: F) -> T
where
    F: FnOnce() -> T,
{
    let limit = crate::process::fd_limit().unwrap();
    // A duplicate takes the first FD that isn't open, and this one closes at once. With the limit
    // at that FD, every FD that the process may have is open.
    let first_free = io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .unwrap()
        .as_raw_fd();
    let at_the_limit = libc::rlimit {
        rlim_cur: libc::rlim_t::try_from(first_free).unwrap(),
        ..limit
    };
    crate::process::set_fd_limit(&at_the_limit).unwrap();
    let given = f();
    crate::process::set_fd_limit(&limit).unwrap();

    given
}
