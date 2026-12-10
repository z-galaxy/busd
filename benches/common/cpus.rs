//! Pinning the threads of a benchmark to CPUs of their own.
//!
//! Left to itself, the operating system places a benchmark's threads afresh in every process: on
//! one core or on several, and on cores near each other or far apart. The threads keep to where
//! they first ran, so every sample of a process measures the same placement, and the next process
//! measures another. Where the threads wait for each other, the placement changes how long the
//! waits take by more than the code being measured does. Pinned, each thread runs on the same CPU
//! in every process.
//!
//! Pinning is only done on Linux, which is where the benchmarks are tracked. Elsewhere, the
//! threads are left where the operating system places them.

#[cfg(target_os = "linux")]
use std::{io, mem};

/// The CPUs a thread may run on, in the order they are handed out to threads to be pinned to.
pub struct Cpus {
    /// Their ids, in ascending order.
    #[cfg(target_os = "linux")]
    ids: Vec<usize>,
}

impl Cpus {
    /// The CPUs the calling thread may run on.
    pub fn allowed() -> Self {
        #[cfg(target_os = "linux")]
        {
            let allowed = affinity().expect("the CPUs this thread may run on");
            // All the CPUs that a `cpu_set_t` has room for: libc's `CPU_SETSIZE` is less than that
            // on musl, unless libc is built for musl 1.2.
            let ids = (0..8 * mem::size_of::<libc::cpu_set_t>())
                // SAFETY: The call only reads `allowed`, which has room for each of these CPUs.
                .filter(|&id| unsafe { libc::CPU_ISSET(id, &allowed) })
                .collect();

            Self { ids }
        }
        #[cfg(not(target_os = "linux"))]
        Self {}
    }

    /// The `n`th of them, if there are that many. A thread past the last is better left unpinned
    /// than pinned to a CPU that another thread has, which the scheduler could not move it off.
    pub fn get(&self, n: usize) -> Option<Cpu> {
        #[cfg(target_os = "linux")]
        {
            self.ids.get(n).map(|&id| Cpu { id })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = n;

            Some(Cpu {})
        }
    }
}

/// One of [`Cpus`].
#[derive(Clone, Copy)]
pub struct Cpu {
    /// Its id, as the kernel numbers the CPUs.
    #[cfg(target_os = "linux")]
    id: usize,
}

impl Cpu {
    /// Pins the calling thread to this CPU, until the returned guard is dropped.
    pub fn pin(self) -> Pinned {
        #[cfg(target_os = "linux")]
        {
            let previous = affinity().expect("the CPUs this thread may run on");
            // SAFETY: All zeros is a valid `cpu_set_t`, which has no CPU.
            let mut pinned: libc::cpu_set_t = unsafe { mem::zeroed() };
            // SAFETY: The call only writes `pinned`, which has room for `self.id`, one of the CPUs
            // of a set that `Cpus::allowed` got.
            unsafe { libc::CPU_SET(self.id, &mut pinned) };
            set_affinity(&pinned).expect("pin the thread to its CPU");

            Pinned { previous }
        }
        #[cfg(not(target_os = "linux"))]
        Pinned {}
    }
}

/// A thread's pinning to a CPU, which ends when this is dropped: the thread may then run on the
/// CPUs it could before again.
#[must_use = "the thread is unpinned as soon as this is dropped"]
pub struct Pinned {
    /// The CPUs that the thread could run on before it was pinned.
    #[cfg(target_os = "linux")]
    previous: libc::cpu_set_t,
}

#[cfg(target_os = "linux")]
impl Drop for Pinned {
    fn drop(&mut self) {
        set_affinity(&self.previous).expect("unpin the thread");
    }
}

/// The CPUs that the calling thread may run on.
#[cfg(target_os = "linux")]
fn affinity() -> io::Result<libc::cpu_set_t> {
    // SAFETY: All zeros is a valid `cpu_set_t`, which has no CPU.
    let mut set: libc::cpu_set_t = unsafe { mem::zeroed() };
    // SAFETY: `set` is the `cpu_set_t` that the call writes, of the size that it is told.
    if unsafe { libc::sched_getaffinity(0, mem::size_of_val(&set), &mut set) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(set)
}

/// Has the calling thread run on the CPUs of `set` alone.
#[cfg(target_os = "linux")]
fn set_affinity(set: &libc::cpu_set_t) -> io::Result<()> {
    // SAFETY: `set` is the `cpu_set_t` that the call reads, of the size that it is told.
    if unsafe { libc::sched_setaffinity(0, mem::size_of_val(set), set) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}
