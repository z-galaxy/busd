//! The system calls that the runner makes on processes, for which std has no API: the signals that
//! it sends, the waits for processes that std's `Child` doesn't cover, and what the kernel does
//! with the processes that it starts, and with those that they leave behind.

use std::{fmt, io, mem, process::Child};

/// The ID of a process, which is positive: 0 and the negative IDs stand for groups of processes in
/// the calls that take an ID, such as kill(2) and waitpid(2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pid(libc::pid_t);

impl Pid {
    /// The ID `raw`, if it is that of a process.
    pub fn from_raw(raw: libc::pid_t) -> Option<Self> {
        (raw > 0).then_some(Self(raw))
    }

    /// The ID of the process of `child`.
    pub fn from_child(child: &Child) -> Self {
        libc::pid_t::try_from(child.id())
            .ok()
            .and_then(Self::from_raw)
            .expect("the ID of a child process")
    }
}

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Sends `signal` to the process `pid`.
pub fn kill(pid: Pid, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: The call has no preconditions.
    if unsafe { libc::kill(pid.0, signal) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Reaps the process `pid`, a child of the runner, if it has exited, and tells whether it had.
pub fn reap(pid: Pid) -> io::Result<bool> {
    let mut status = 0;
    // SAFETY: `status` is the `int` that the call writes.
    match unsafe { libc::waitpid(pid.0, &mut status, libc::WNOHANG) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(false),
        _ => Ok(true),
    }
}

/// Waits until the process `pid`, a child of the runner, has exited, and leaves it unreaped, so
/// that its ID stays its own until it is reaped.
pub fn wait_exited(pid: Pid) -> io::Result<()> {
    let id = libc::id_t::try_from(pid.0).map_err(io::Error::other)?;
    // SAFETY: All zeros is a valid `siginfo_t`.
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
    let options = libc::WEXITED | libc::WNOWAIT;
    // SAFETY: `info` is the `siginfo_t` that the call writes.
    if unsafe { libc::waitid(libc::P_PID, id, &mut info, options) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Makes the runner the subreaper of the processes that it starts: those that they leave behind as
/// they end come to it, rather than to init.
pub fn become_subreaper() -> io::Result<()> {
    let on: libc::c_ulong = 1;
    // SAFETY: The call has no preconditions.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, on) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Has the kernel send SIGKILL to the calling process once the thread that started it ends.
///
/// It is async-signal-safe: it makes one system call, prctl, which takes no lock, and allocates
/// nothing, as an `io::Error` made of an errno needs no allocation.
pub fn die_with_parent() -> io::Result<()> {
    // SAFETY: The call has no preconditions.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// How many clock ticks there are in a second.
pub fn clock_ticks_per_second() -> u64 {
    // SAFETY: The call has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };

    u64::try_from(ticks).expect("the clock ticks in a second")
}
