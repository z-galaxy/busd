//! What the kernel tells of the socket of a client, and how the bus sets the socket up.

use std::{
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

/// How many bytes `socket` holds for the bus to read.
///
/// The kernel can count too many. macOS counts the file descriptors that wait in the socket, too.
/// Some versions of Linux count all bytes of a write until the last one of them was read. So the
/// reads can bring fewer bytes than this, or none.
pub(crate) fn num_queued(socket: impl AsFd) -> io::Result<usize> {
    let mut num_bytes: libc::c_int = 0;
    // SAFETY: The call writes one `int`, to `num_bytes`. The socket stays open for as long as the
    // call lasts.
    let ret = unsafe { libc::ioctl(socket.as_fd().as_raw_fd(), libc::FIONREAD, &mut num_bytes) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(usize::try_from(num_bytes).unwrap_or(0))
}

/// Have the reads of `socket` bring the bytes that the client sends as urgent data, too.
///
/// By default, a read leaves them out. Some versions of Linux count them in [`num_queued`] all the
/// same, for as long as the socket is open.
#[cfg(target_os = "linux")]
pub(super) fn read_urgent_data(socket: impl AsFd) -> io::Result<()> {
    let enable: libc::c_int = 1;
    // SAFETY: The call reads one `int`, from `enable`. The socket stays open for as long as the
    // call lasts.
    let ret = unsafe {
        libc::setsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_OOBINLINE,
            (&raw const enable).cast(),
            size_of_val(&enable) as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Whether the client at the other end of `socket` has yet to read some of what the bus wrote.
///
/// Only Linux tells. Elsewhere, this is never the case.
pub(super) fn has_unread(socket: BorrowedFd<'_>) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut num_bytes: libc::c_int = 0;
        // SAFETY: The call writes one `int`, to `num_bytes`. The socket stays open for as long as
        // the call lasts.
        let ret = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut num_bytes) };

        // The kernel counts the memory that unread writes take. That is more than 128 bytes for a
        // write of a single byte. The kernel can still count a byte while it reports that the
        // client read the last of them.
        ret == 0 && num_bytes > 128
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = socket;

        false
    }
}
