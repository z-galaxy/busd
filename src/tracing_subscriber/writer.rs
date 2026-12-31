//! The thread that writes the log.
//!
//! The bus logs what its clients do wrong, so a client can have it log a lot. The journal, or
//! whatever else reads the log, can be slower than that. If the bus wrote the log itself, it would
//! have to wait for that reader, and would serve no client meanwhile.
//!
//! The lines go to the thread through a pair of sockets, so the threads share no state.

use std::{
    cell::Cell,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    thread,
    time::Duration,
};

use tracing_subscriber::fmt::MakeWriter;

/// Start the thread, which writes to `output`.
///
/// The first of the returned pair takes the lines. The thread runs until the second is dropped.
pub(super) fn start<W>(output: W) -> io::Result<(Lines, Writer)>
where
    W: Write + Send + 'static,
{
    let (ours, theirs) = UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    let writer = Writer(ours.try_clone()?);
    thread::Builder::new()
        .name("busd-log".to_string())
        .spawn(move || write_lines(theirs, output))?;

    Ok((Lines(ours), writer))
}

/// What takes the lines of the log, and sends them to the thread.
///
/// Each write to this is a line. It never waits for the thread, and never fails. If it failed, the
/// formatter of the lines would tell of that on stderr, and panic if nobody reads that any more.
///
/// If there is no room for a line, the line is dropped. dbus-broker drops lines of its log too. The
/// next line that there is room for comes after a notice of how many are missing there. Each thread
/// that logs counts the lines that it dropped.
#[derive(Debug)]
pub(super) struct Lines(UnixStream);

impl Lines {
    /// Send a notice of the lines that the calling thread dropped, if any, and return whether there
    /// was room for that.
    ///
    /// If there was room for only a part of the last line, the notice follows that part on the same
    /// line.
    fn tell_of_dropped(&self) -> bool {
        let num_dropped = NUM_DROPPED.get();
        if num_dropped == 0 {
            return true;
        }
        let notice =
            format!("[Dropped lines here, as there was no room for them: {num_dropped}]\n");
        let is_told = self.send(notice.as_bytes());
        if is_told {
            NUM_DROPPED.set(0);
        }

        is_told
    }

    /// Send `text` to the thread, and return whether there was room for all of it.
    fn send(&self, text: &[u8]) -> bool {
        matches!((&self.0).write(text), Ok(num_bytes) if num_bytes == text.len())
    }
}

impl<'a> MakeWriter<'a> for Lines {
    type Writer = &'a Self;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

impl Write for &Lines {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        let is_sent = self.tell_of_dropped() && self.send(line);
        if !is_sent {
            NUM_DROPPED.set(NUM_DROPPED.get() + 1);
        }

        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The thread that writes the log.
///
/// Dropping this ends the thread, and waits until the lines are written, for [`MAX_WAIT`] at most.
#[derive(Debug)]
pub(super) struct Writer(UnixStream);

impl Writer {
    /// Take no more lines, and wait until the thread has written those before.
    ///
    /// # Errors
    ///
    /// Fails if that takes the thread longer than [`MAX_WAIT`].
    fn finish(&self) -> io::Result<()> {
        let mut socket = &self.0;
        socket.shutdown(Shutdown::Write)?;
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(MAX_WAIT))?;
        // The thread sends nothing. It closes its end once it has written the lines.
        socket.read_to_end(&mut Vec::new())?;

        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

/// Write to `output` what comes in on `lines`, until nothing more can come.
fn write_lines<W>(mut lines: UnixStream, mut output: W)
where
    W: Write,
{
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match lines.read(&mut buffer) {
            Ok(0) => return,
            Ok(num_bytes) => {
                // This fails if nobody reads the log any more, for example. There is nobody to tell
                // then, and the next lines may get through.
                let _ = output.write_all(&buffer[..num_bytes]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(_) => return,
        }
    }
}

thread_local! {
    /// How many lines the calling thread dropped since the last one that there was room for.
    static NUM_DROPPED: Cell<usize> = const { Cell::new(0) };
}

/// How long the end of a [`Writer`] waits for its thread at most.
const MAX_WAIT: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use std::{fs::File, os::fd::FromRawFd, ptr, sync::mpsc};

    use ntest::timeout;

    use super::*;

    /// Nobody who logs waits for a slow reader of the log. The reader gets the lines in order, with
    /// the numbers of those that are missing in their places.
    #[test]
    #[timeout(30000)]
    fn slow_reader() {
        check_slow_reader(UnixStream::pair().unwrap());
        check_slow_reader(io::pipe().unwrap());
        check_slow_reader(terminal());
    }

    /// The thread goes on if the lines fail to be written, as they do if nobody reads them any
    /// more.
    #[test]
    #[timeout(30000)]
    fn no_reader() {
        let (output, attempts) = mpsc::channel();
        let (lines, _writer) = start(Broken(output)).unwrap();
        for line in ["a line", "another line"] {
            log(&lines, line);
            assert_eq!(attempts.recv().unwrap(), format!("{line}\n").as_bytes());
        }
    }

    /// The end of the writer waits for a slow reader of the log, but not for one that stopped.
    #[test]
    #[timeout(30000)]
    fn end() {
        for reads in [true, false] {
            let (reader, output) = mpsc::channel();
            let (lines, writer) = start(Stuck(output)).unwrap();
            log(&lines, "a line");
            if reads {
                thread::spawn(move || {
                    thread::sleep(MAX_WAIT / 10);
                    reader.send(()).unwrap();
                });
            }

            assert_eq!(writer.finish().is_ok(), reads);
        }
    }

    /// Check what `reader` gets of the lines that the thread writes to `output`, the other end.
    fn check_slow_reader<R, W>((mut reader, output): (R, W))
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let line = |n| format!("{n} {}", "x".repeat(1000));
        let (lines, writer) = start(output).unwrap();
        let mut num_lines = 0;
        // There is room for only some of them until the reader reads.
        while NUM_DROPPED.get() < 3 {
            log(&lines, &line(num_lines));
            num_lines += 1;
        }
        let read = thread::spawn(move || {
            let mut text = Vec::new();
            // On Linux, a terminal ends with an error.
            let _ = reader.read_to_end(&mut text);

            String::from_utf8(text).unwrap()
        });
        while NUM_DROPPED.get() > 0 {
            log(&lines, &line(num_lines));
            num_lines += 1;
        }
        writer.finish().unwrap();

        let mut next = 0;
        for text in read.join().unwrap().lines() {
            // A terminal ends each line with `\r\n`. On macOS, it sends the `\r` twice if it has no
            // room for the `\n` at first.
            let text = text.trim_end_matches('\r');
            next += match text.rsplit_once("no room for them: ") {
                Some((_, num_dropped)) => num_dropped.trim_end_matches(']').parse().unwrap(),
                None => {
                    assert_eq!(text, line(next));

                    1
                }
            };
        }
        assert_eq!(next, num_lines);
    }

    fn log(mut lines: &Lines, line: &str) {
        lines.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// A terminal: the end that shows what is written to the other, and that other end.
    fn terminal() -> (File, File) {
        let (mut screen, mut output) = (-1, -1);
        // SAFETY: The call writes to the two integers. The other pointers may be null.
        let opened = unsafe {
            libc::openpty(
                &mut screen,
                &mut output,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);

        // SAFETY: The call opened both file descriptors, and nothing else owns them.
        unsafe { (File::from_raw_fd(screen), File::from_raw_fd(output)) }
    }

    /// An output whose writes all fail. It sends on what it was to write.
    struct Broken(mpsc::Sender<Vec<u8>>);

    impl Write for Broken {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.send(bytes.to_vec()).unwrap();

            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// An output that waits for a message before each write.
    struct Stuck(mpsc::Receiver<()>);

    impl Write for Stuck {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.0.recv();

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
