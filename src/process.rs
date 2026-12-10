//! The IDs of the user and of the group that the process runs as.

/// The real user ID of the process.
pub(crate) fn getuid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::getuid() }
}

/// The effective user ID of the process.
pub(crate) fn geteuid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::geteuid() }
}

/// The effective group ID of the process.
pub(crate) fn getegid() -> u32 {
    // SAFETY: The call has no preconditions, and always succeeds.
    unsafe { libc::getegid() }
}
