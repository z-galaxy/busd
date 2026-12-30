//! What the busd tests share to run a bus and to connect clients to it.
//!
//! A test runs its buses on a `LocalRuntime` of its own thread, through [`block_on`], which waits
//! for them to be gone before it returns. It runs its zbus clients on zruntime's process-wide
//! runtime, which a helper thread runs.
//!
//! [`with`] and [`with_bus`] stop the bus and remove its socket file before they look at the
//! outcome of the test. A test that panics skips this clean-up and leaves the socket file behind.

use std::{
    cell::RefCell,
    env::temp_dir,
    future::{Future, IntoFuture},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        raw::c_int,
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    pin::pin,
    process::Child,
    str::FromStr,
    sync::OnceLock,
    time::Duration,
};
#[cfg(target_os = "linux")]
use std::{collections::HashSet, fs, ptr};
#[cfg(all(test, target_os = "linux"))]
use std::{env, process::Command};

use anyhow::ensure;
use futures_util::future::{join, select, Either};
use serde::Serialize;
use zbus::{
    address::{transport::UnixSocket, Transport},
    connection,
    fdo::ConnectionCredentials,
    message,
    names::OwnedUniqueName,
    wire::DynamicType,
    Address, Connection, Message, OwnedGuid,
};
use zruntime::{Event, Local, LocalRuntime, SharedRuntime, Task};

pub use crate::bus::address_of;
use crate::{
    bus::Bus,
    connection::num_queued,
    fdo::{BUS_NAME, PATH},
    peer::MAX_MESSAGE_FDS,
    peers::{Peers, WeakPeers},
    process::getuid,
    tracing_subscriber::{self, Log},
    user::Resources,
};

/// Run `future` to completion on a `LocalRuntime` of the calling thread.
///
/// The runtime runs the buses that `future` creates, with all of their tasks. The zbus clients that
/// `future` builds run on zruntime's process-wide runtime, on its helper thread: zbus picks that
/// runtime for a connection built from inside a `LocalRuntime`.
///
/// Once `future` is done, this waits until every bus that it created is gone, with all of its
/// tasks, and only then returns. It holds the output of `future` meanwhile, so an output that holds
/// a client or a bus keeps that bus there, and the wait fails.
///
/// # Panics
///
/// If the runtime can't be created, if the calling thread runs a runtime already, or if a bus
/// outlives `future` by more than [`WAIT`]. A client that `future` leaves connected, or a task of
/// the bus that never ends, makes a bus outlive `future`.
pub fn block_on<F>(future: F) -> F::Output
where
    F: Future,
{
    let runtime = LocalRuntime::new().expect("Failed to create the runtime of the buses");
    let _tracking = Tracking::start();

    runtime.block_on(async {
        let output = future.await;
        until_gone(&runtime).await;

        output
    })
}

/// Set up the tracing subscriber, once per process.
///
/// The tests of a file run in one process, and a subscriber can be set only once.
pub fn init_tracing() {
    static LOG: OnceLock<Log> = OnceLock::new();
    LOG.get_or_init(|| tracing_subscriber::init().unwrap());
}

/// Run `test` against a bus of its own. `test` is given the bus's address.
///
/// The address has no GUID.
pub async fn with_bus<F, T>(test: F)
where
    F: FnOnce(String) -> T,
    T: Future<Output = anyhow::Result<()>>,
{
    let address = unix_address();
    let bus = Bus::for_address(Some(&address)).await.unwrap();

    run(bus, address, |bus| test(bus.address)).await;
}

/// Run `test` against a bus of its own that keeps up to `max` for each user.
pub async fn with_max_per_user<F, T>(max: Resources, test: F)
where
    F: FnOnce(TestBus) -> T,
    T: Future<Output = anyhow::Result<()>>,
{
    let mut bus = Bus::for_address(Some(&unix_address())).await.unwrap();
    bus.set_max_per_user(max);

    with(bus, test).await;
}

/// Run `test` against `bus`. The caller sets the bus up: its limits and its policy.
///
/// The bus is stopped and its socket file removed before the outcome of `test` is looked at, so a
/// test that returns an error leaves nothing behind. A test that panics skips this clean-up and
/// leaves the socket file behind: dropping the bus's task doesn't remove it.
pub async fn with<F, T>(bus: Bus, test: F)
where
    F: FnOnce(TestBus) -> T,
    T: Future<Output = anyhow::Result<()>>,
{
    // The bus's address without its GUID, as a test that starts its own bus gets it.
    let address = Address::new(bus.address().transport().clone()).to_string();

    run(bus, address, test).await;
}

/// The bus as a test sees it: its address, its peers and its GUID.
#[derive(Clone, Debug)]
pub struct TestBus {
    /// The bus's listening address, without its GUID.
    address: String,
    /// The peers of the bus.
    peers: Peers,
    /// The GUID of the bus.
    guid: OwnedGuid,
}

impl TestBus {
    /// The address that clients connect to.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The bus's peers. [`TestBus::connect_as`] adds its clients to them.
    pub fn peers(&self) -> &Peers {
        &self.peers
    }

    /// Connect a client through the bus's listening socket.
    pub async fn connect(&self) -> zbus::Result<Connection> {
        connect(&self.address).await
    }

    /// Connect a client of `uid`, numbered `id`, to this bus. The client connects over a pair of
    /// sockets, not through the bus's listening socket.
    ///
    /// The client belongs to that user, whichever user runs the test. Its credentials, as its
    /// socket reports them, are those of the user that runs the test.
    pub async fn connect_as(&self, id: usize, uid: u32) -> anyhow::Result<Connection> {
        let (ours, theirs) = UnixStream::pair()?;
        let credentials = ConnectionCredentials::from_socket(&theirs)?;
        let adding = self.peers.add(&self.guid, id, theirs, credentials, uid);
        let connecting = connection::Builder::unix_stream(ours).build();
        let (added, conn) = join(adding, connecting).await;
        added?;

        Ok(conn?)
    }
}

/// A bus that runs in a task of its own until it is stopped.
pub struct Running {
    /// The event that stops the bus when it is notified.
    stop: Event,
    /// The task that runs the bus, and gives it back once it is stopped.
    task: Task<Bus, Local>,
}

impl Running {
    /// Run `bus` until [`Running::stop`], in a task of the `LocalRuntime` that the calling thread
    /// runs, as in [`block_on`].
    ///
    /// # Panics
    ///
    /// If the calling thread runs no `LocalRuntime`. The task panics if the bus stops on its own.
    pub fn new(mut bus: Bus) -> Self {
        let stop = Event::new();
        let stopped = stop.listen();
        let task = zruntime::spawn_local(async move {
            {
                let running = pin!(bus.run());
                match select(stopped, running).await {
                    Either::Left(_) => (),
                    Either::Right((Ok(()), _)) => panic!("Bus exited unexpectedly"),
                    Either::Right((Err(e), _)) => panic!("Bus exited with an error: {e}"),
                }
            }

            bus
        });

        Self { stop, task }
    }

    /// Stop the bus and give it back, so that the caller can hand it over or look at what it
    /// leaves behind.
    pub async fn stop(self) -> Bus {
        self.stop.notify(usize::MAX);

        self.task.await.unwrap()
    }

    /// Stop the bus and remove its socket.
    pub async fn finish(self) {
        self.stop().await.cleanup().await.unwrap();
    }
}

/// Connect a client to the bus at `address`.
pub async fn connect(address: &str) -> zbus::Result<Connection> {
    connection::Builder::address(address).build().await
}

/// Check that the bus answers `client`.
pub async fn check_served(client: &Connection) -> zbus::Result<()> {
    client
        .call_method(Some(BUS_NAME), PATH, Some(BUS_NAME), "GetId", &())
        .await?;

    Ok(())
}

/// Await `future` for at most [`WAIT`].
///
/// # Panics
///
/// If `future` takes longer.
pub async fn within<F>(future: F) -> F::Output
where
    F: IntoFuture,
{
    SharedRuntime::current()
        .unwrap()
        .timeout(WAIT, future)
        .await
        .expect("Timed out")
}

/// How long a test waits for something that should happen at once.
pub const WAIT: Duration = Duration::from_secs(10);

/// The address of a test's own UNIX socket, at [`socket_path`].
pub fn unix_address() -> String {
    address_of(&socket_path())
}

/// The decoded path of the UNIX socket file that `address` names, such as one that [`address_of`]
/// gives.
///
/// # Panics
///
/// If `address` is not the address of a UNIX socket file.
pub fn path_of(address: &str) -> PathBuf {
    let parsed =
        Address::from_str(address).unwrap_or_else(|e| panic!("`{address}` is not an address: {e}"));
    let Transport::Unix(unix) = parsed.transport() else {
        panic!("`{address}` is not the address of a UNIX socket");
    };
    let UnixSocket::File(path) = unix.path() else {
        panic!("`{address}` is not the address of a UNIX socket file");
    };

    path.clone()
}

/// A path for a test's own socket, in the directory for temporary files.
pub fn socket_path() -> PathBuf {
    let name: String = std::iter::repeat_with(fastrand::alphanumeric)
        .take(10)
        .collect();

    temp_dir().join(name)
}

/// A client on a socket of its own. It reads and writes only when a test has it do so.
///
/// It passes the file descriptors of a message over as many writes as Linux needs, where zbus
/// passes them all with the first write. Its calls block the thread. Run those that wait for the
/// bus on another thread than the one that runs the bus, for example with [`zruntime::unblock()`].
#[derive(Debug)]
pub struct RawClient(UnixStream);

impl RawClient {
    /// Connect to the bus on `path`, negotiate passing file descriptors, and say hello.
    ///
    /// Returns the client, and the unique name that the bus gave it.
    pub fn connect(path: &Path) -> anyhow::Result<(Self, OwnedUniqueName)> {
        let mut stream = UnixStream::connect(path)?;
        let uid = getuid().to_string();
        let uid: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        stream.write_all(format!("\0AUTH EXTERNAL {uid}\r\n").as_bytes())?;
        read_line(&stream, "OK ")?;
        stream.write_all(b"NEGOTIATE_UNIX_FD\r\n")?;
        read_line(&stream, "AGREE_UNIX_FD")?;
        stream.write_all(b"BEGIN\r\n")?;
        stream.write_all(call_bus("Hello", &())?.data())?;
        // Wait for the reply, as clients do, since zbus takes the file descriptors that it reads
        // along with the handshake for those of the first message after it.
        let client = Self(stream);
        let reply = client.read_message()?;
        // The body is the unique name, a string: its length, and then its bytes.
        let body = &reply[body_start(&reply)..];
        let name = &body[4..4 + u32_at(body, 0)];
        let name = OwnedUniqueName::try_from(std::str::from_utf8(name)?)?;

        Ok((client, name))
    }

    /// Send `msg`, with at most [`MAX_MESSAGE_FDS`] of its file descriptors per write.
    pub fn send(&self, msg: &Message) -> io::Result<()> {
        let data = msg.data();
        let fds: Vec<_> = data.fds().iter().map(AsFd::as_fd).collect();

        self.send_with_fds(data, &fds)
    }

    /// Send the message of `data` with `fds`, whatever its header declares, with at most
    /// [`MAX_MESSAGE_FDS`] of them per write.
    pub fn send_with_fds(&self, data: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let chunks: Vec<_> = fds.chunks(MAX_MESSAGE_FDS).collect();
        let socket = zocket::Socket::new(&self.0);
        let mut sent = 0;
        for (i, chunk) in chunks.iter().enumerate() {
            // A byte goes with each write of file descriptors but the last, which takes the rest.
            let end = if i + 1 < chunks.len() {
                sent + 1
            } else {
                data.len()
            };
            let msg = zocket::Message::new(&data[sent..end]).with_fds(chunk);
            sent += socket.send(&msg)?;
        }

        (&self.0).write_all(&data[sent..])
    }

    /// Read the next message that the bus sends.
    pub fn read_message(&self) -> io::Result<Vec<u8>> {
        self.read_message_with_fds().map(|(msg, _)| msg)
    }

    /// Read the next message that the bus sends, and the file descriptors that come with it.
    ///
    /// The reads take no more than the bytes of the message, so the file descriptors are those
    /// that the bus sends with any of them.
    pub fn read_message_with_fds(&self) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
        let mut msg = vec![0; 16];
        let mut fds = vec![];
        self.read_exact_with_fds(&mut msg, &mut fds)?;
        msg.resize(message_len(&msg), 0);
        self.read_exact_with_fds(&mut msg[16..], &mut fds)?;

        Ok((msg, fds))
    }

    /// Read the messages that the bus sends, up to the first that isn't a signal.
    ///
    /// Fails unless that one is the reply to `call`. An error is no reply.
    pub fn ensure_replied(&self, call: &Message) -> anyhow::Result<()> {
        let reply = loop {
            let msg = Message::from_parts(self.read_message()?, &mut vec![])?;
            if msg.message_type() != message::Type::Signal {
                break msg;
            }
        };
        let serial = call.primary_header().serial_num();
        ensure!(
            reply.message_type() == message::Type::MethodReturn
                && reply.header().reply_serial() == Some(serial),
            "{call:?} got {reply:?}"
        );

        Ok(())
    }

    /// Read what the bus has sent so far, be it whole messages or not. This leaves out the file
    /// descriptors that come with them.
    ///
    /// This doesn't block, as long as nothing else reads from the client meanwhile.
    pub fn read_available(&self) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; unread(self)?];
        if bytes.is_empty() {
            // Even a read of no bytes would wait for some.
            return Ok(bytes);
        }
        // The socket can count more bytes than the read brings: see `num_queued`.
        let len = (&self.0).read(&mut bytes)?;
        bytes.truncate(len);

        Ok(bytes)
    }

    /// Fill `buf` from the socket, and add the file descriptors that come with it to `fds`.
    fn read_exact_with_fds(&self, mut buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<()> {
        let socket = zocket::Socket::new(&self.0);
        while !buf.is_empty() {
            let received = socket.recv(buf)?;
            let len = received.bytes().len();
            fds.extend(received.into_fds());
            if len == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf = &mut buf[len..];
        }

        Ok(())
    }

    /// Shut the writes of the client down, like a client that sends nothing more. It can still read
    /// what the bus sends.
    pub fn shut_writes_down(&self) -> io::Result<()> {
        self.0.shutdown(Shutdown::Write)
    }

    /// Disconnect from the bus. This also ends a call on the client in another thread.
    pub fn disconnect(&self) -> io::Result<()> {
        self.0.shutdown(Shutdown::Both)
    }

    /// Wait for the bus to disconnect the client, and return what it sends until then.
    pub fn disconnected(&self) -> io::Result<Vec<u8>> {
        self.0.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut received = vec![];
        (&self.0).read_to_end(&mut received)?;

        Ok(received)
    }
}

impl AsFd for RawClient {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A call to the bus, of `method` with `body`.
pub fn call_bus<B>(method: &str, body: &B) -> zbus::Result<Message>
where
    B: Serialize + DynamicType,
{
    Message::method_call(PATH, method)
        .destination(BUS_NAME)
        .interface(BUS_NAME)
        .build(body)
}

/// How many bytes are in `socket`, yet to be read.
pub fn unread(socket: impl AsFd) -> io::Result<usize> {
    num_queued(socket)
}

/// Read a line of the handshake, which must start with `expected`.
pub fn read_line(mut stream: &UnixStream, expected: &str) -> anyhow::Result<()> {
    let mut line = vec![];
    let mut byte = [0];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    let line = String::from_utf8_lossy(&line);
    ensure!(
        line.starts_with(expected),
        "unexpected `{}`",
        line.trim_end()
    );

    Ok(())
}

/// The length of the message that `bytes` start with, from the 16 bytes that every message starts
/// with. The bus sends messages in the byte order of the machine.
pub fn message_len(bytes: &[u8]) -> usize {
    body_start(bytes) + u32_at(bytes, 4)
}

/// Where the body of the message that `bytes` start with starts: after the header fields, the
/// length of which is in the first 16 bytes, padded to 8 bytes.
pub fn body_start(bytes: &[u8]) -> usize {
    (16 + u32_at(bytes, 12)).next_multiple_of(8)
}

fn u32_at(bytes: &[u8], at: usize) -> usize {
    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap()) as usize
}

/// Send `signal` to the process of `child`.
pub fn kill(child: &Child, signal: c_int) -> io::Result<()> {
    let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    // SAFETY: The call has no preconditions.
    if unsafe { libc::kill(pid, signal) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Lower the limit of open file descriptors of the process of `child`, so that it can open only
/// `num_spare` more.
#[cfg(target_os = "linux")]
pub fn limit_spare_fds(child: &Child, num_spare: usize) -> io::Result<()> {
    let mut open = HashSet::new();
    for entry in fs::read_dir(format!("/proc/{}/fd", child.id()))? {
        let fd = entry?.file_name().into_string().ok();
        open.extend(fd.and_then(|fd| fd.parse::<libc::rlim_t>().ok()));
    }
    // A process gets the lowest free number for each file descriptor that it opens, and none that
    // reaches the limit.
    let limit = (0..)
        .filter(|fd| !open.contains(fd))
        .nth(num_spare)
        .expect("a free number");
    let limit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    let pid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
    // SAFETY: `limit` is the `rlimit` that the call reads, and the null pointer has it write no
    // other.
    if unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, ptr::null_mut()) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Whether `test`, a test of `module`, runs in this process on its own.
///
/// A test that changes what the whole process may do, such as how many file descriptors it may
/// have open, can't run among the threads of the other tests. In the test's own process, which
/// runs that test alone, this is true, and the test goes on. Anywhere else, this runs the test in
/// its own process and checks that it passed, and the test is done.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn in_own_process(module: &str, test: &str) -> bool {
    if env::var_os(OWN_PROCESS).is_some() {
        return true;
    }
    // A test goes by its path in the crate, which leaves the name of the crate out.
    let (_, module) = module.split_once("::").expect("the module is in the crate");
    let test = format!("{module}::{test}");
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", &test])
        .env(OWN_PROCESS, "1")
        .output()
        .unwrap();
    // A process that finds no test of that name succeeds all the same.
    let passed = String::from_utf8_lossy(&output.stdout).contains(&format!("test {test} ... ok"));
    assert!(output.status.success() && passed, "{output:?}");

    false
}

/// The environment variable that tells a test that it runs in its own process.
#[cfg(all(test, target_os = "linux"))]
const OWN_PROCESS: &str = "BUSD_TEST_OWN_PROCESS";

/// Have the process go on as a user without privileges, if it runs as root.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn drop_privileges() {
    if crate::process::geteuid() == 0 {
        // SAFETY: The call has no preconditions.
        let ret = unsafe { libc::setuid(NOBODY) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());
    }
}

/// The uid of a user without privileges on Linux.
#[cfg(all(test, target_os = "linux"))]
const NOBODY: u32 = 65534;

/// Linux refuses to pass any more file descriptors for the process while this lives.
///
/// Linux limits how many file descriptors a user may have on their way, but for a process with
/// certain capabilities. So a test that runs as root has to call [`drop_privileges`] first.
#[cfg(all(test, target_os = "linux"))]
pub(crate) struct FdsRefused {
    /// The limit of open file descriptors that the process had before.
    limit: libc::rlimit,
    /// A socket that nobody reads, with more file descriptors on their way than Linux allows now.
    _socket: (UnixStream, UnixStream),
}

#[cfg(all(test, target_os = "linux"))]
impl FdsRefused {
    pub(crate) fn new() -> Self {
        let socket = UnixStream::pair().unwrap();
        let stderr = io::stderr();
        let fds = [stderr.as_fd(); 200];
        let msg = zocket::Message::new(b"!").with_fds(&fds);
        zocket::Socket::new(&socket.0).send(&msg).unwrap();
        // The limit is that of the files that the process may have open.
        let limit = crate::process::fd_limit().unwrap();
        let below = libc::rlimit {
            rlim_cur: 100,
            ..limit
        };
        crate::process::set_fd_limit(&below).unwrap();

        Self {
            limit,
            _socket: socket,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for FdsRefused {
    fn drop(&mut self) {
        crate::process::set_fd_limit(&self.limit).unwrap();
    }
}

/// Note the bus of `peers` for [`block_on`] to wait for, if `block_on` runs on this thread.
pub(crate) fn track(peers: &Peers) {
    BUSES.with_borrow_mut(|buses| {
        if let Some(buses) = buses {
            buses.push(peers.downgrade());
        }
    });
}

/// While this lives, the buses that the thread creates are noted in [`BUSES`]. Once it is dropped,
/// including when a panic unwinds, they no longer are.
struct Tracking;

impl Tracking {
    /// Note the buses that the thread creates from now on, none so far.
    fn start() -> Self {
        BUSES.set(Some(Vec::new()));

        Self
    }
}

impl Drop for Tracking {
    fn drop(&mut self) {
        BUSES.set(None);
    }
}

/// Wait until the buses that the thread created while [`block_on`] runs on it are gone, with all
/// of their tasks.
///
/// This looks every [`LOOK`], on `runtime`, which runs the buses.
///
/// # Panics
///
/// If a bus is still there after [`WAIT`].
async fn until_gone(runtime: &LocalRuntime) {
    let gone = async {
        while BUSES.with_borrow(|buses| buses.iter().flatten().any(|bus| bus.upgrade().is_some())) {
            runtime.sleep(LOOK).await;
        }
    };
    if runtime.timeout(WAIT, gone).await.is_err() {
        panic!(
            "A bus outlived the test by more than {WAIT:?}: a client that the test left connected, \
             or a task of the bus that never ends, holds it"
        );
    }
}

/// How often [`until_gone`] looks whether the buses are gone.
const LOOK: Duration = Duration::from_millis(10);

thread_local! {
    /// The buses that the thread created while [`block_on`] runs on it.
    ///
    /// It is `None` while no `block_on` runs on the thread, as in the benchmarks or in the busd
    /// binary that the tests run. Those note nothing.
    static BUSES: RefCell<Option<Vec<WeakPeers>>> = const { RefCell::new(None) };
}

/// Run `bus` while `test` runs against it at `address`, then stop the bus and clean up after it.
async fn run<F, T>(bus: Bus, address: String, test: F)
where
    F: FnOnce(TestBus) -> T,
    T: Future<Output = anyhow::Result<()>>,
{
    let test_bus = TestBus {
        address,
        peers: bus.peers().clone(),
        guid: bus.guid().clone(),
    };
    let running = Running::new(bus);

    let ret = test(test_bus).await;
    running.finish().await;
    ret.unwrap();
}
