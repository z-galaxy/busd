//! The process that busd runs in: the IDs of the user and of the group that it runs as, and its
//! limit of open file descriptors.

use std::io;

/// The real user ID of the process.
pub fn getuid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::getuid() }
}

/// The effective user ID of the process.
pub fn geteuid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::geteuid() }
}

/// The effective group ID of the process.
pub fn getegid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::getegid() }
}

/// How many file descriptors the process can have open.
pub fn max_open_fds() -> usize {
    // The call only fails for arguments that aren't valid.
    fd_limit().map_or(usize::MAX, |limit| {
        // `RLIM_INFINITY`, no limit, compares above any limit.
        usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
    })
}

/// The limits of the file descriptors that the process may have open: the soft one, which holds,
/// and the hard one, up to which the process may raise the soft one.
pub fn fd_limit() -> io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is the `rlimit` that the call writes.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(limit)
}

/// Set the limits of the file descriptors that the process may have open to `limit`.
pub fn set_fd_limit(limit: &libc::rlimit) -> io::Result<()> {
    // SAFETY: `limit` is the `rlimit` that the call reads.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}
