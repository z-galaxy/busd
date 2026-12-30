//! The busd binary, run the way that a service manager or a script runs it.
#![cfg(feature = "testing")]

#[cfg(target_os = "linux")]
use std::os::unix::net::UnixDatagram;
#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
use std::{
    collections::HashSet,
    io::{self, Write},
    os::unix::net::UnixStream,
    process::ChildStderr,
    ptr,
    sync::mpsc::{self, Receiver},
};
use std::{
    env::temp_dir,
    fs,
    io::{BufRead, BufReader, Read},
    os::raw::c_int,
    path::Path,
    process::{Child, ChildStdout, Command, ExitStatus, Stdio},
    str::FromStr,
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use busd::testing::unix_address;
use busd::testing::{address_of, socket_path};
use ntest::timeout;
use rand::{
    distr::{Alphanumeric, SampleString},
    rng,
};
use zbus::{
    address::{transport::UnixSocket, Transport},
    connection, fdo, Address, Connection,
};

/// On SIGTERM, which service managers and `kill` send to stop a service, busd stops as it does on
/// SIGINT: it removes the file of its socket, and exits successfully.
#[test]
#[timeout(30000)]
fn sigterm() {
    let path = socket_path();
    let mut busd = Busd::spawn(&address_of(&path), None);
    // Once busd prints its address, it listens.
    busd.address();
    assert!(path.exists(), "busd doesn't listen on {}", path.display());

    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
    assert!(!path.exists(), "busd left {} behind", path.display());
}

/// What `--print-address` prints to stdout is the address alone, however much busd logs, so that
/// a script can read it from there.
#[test]
#[timeout(30000)]
fn print_address() {
    let path = socket_path();
    let mut busd = Busd::spawn(&address_of(&path), Some("trace"));
    busd.address();

    busd.stop(libc::SIGTERM);
    let mut rest = String::new();
    busd.stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "", "busd printed more than its address");
}

/// Without an address to listen on, from its arguments or its configuration, busd listens on a
/// socket in the directory that `XDG_RUNTIME_DIR` names, even where its path holds a `%`, which
/// would start an escape in an address.
#[test]
#[timeout(30000)]
fn listens_in_the_runtime_directory_by_default() {
    let name = Alphanumeric.sample_string(&mut rng(), 10);
    let runtime_dir = temp_dir().join(format!("{name}%20x"));
    // Where busd would listen, were the `%20` of the runtime directory taken for an escape.
    let decoded = temp_dir().join(format!("{name} x"));
    let config = temp_dir().join(format!("{name}.conf"));
    for dir in [&runtime_dir, &decoded] {
        fs::create_dir(dir).unwrap();
    }
    write_config(&config, "", "");
    let mut command = Busd::command_with(config.to_str().unwrap(), None, None);
    command.env("XDG_RUNTIME_DIR", &runtime_dir);
    let mut busd = Busd::start(command);
    let address = busd.address();

    let Transport::Unix(unix) = address.transport() else {
        panic!("busd listens on {address}");
    };
    let UnixSocket::File(path) = unix.path() else {
        panic!("busd listens on {address}");
    };
    assert_eq!(path.parent(), Some(runtime_dir.as_path()), "{address}");
    // The address that busd prints reaches it.
    let _ = zruntime::block_on(connection::Builder::address(address.clone()).build()).unwrap();

    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
    fs::remove_file(&config).unwrap();
    // Each is empty again: busd removed the file of its socket as it stopped.
    for dir in [&runtime_dir, &decoded] {
        fs::remove_dir(dir).unwrap();
    }
}

/// busd logs where it listens without being asked to, and without the escape codes of colors, as
/// what it logs to is a pipe rather than a terminal, as a journal or a file would be.
#[cfg(feature = "tracing-subscriber")]
#[test]
#[timeout(30000)]
fn logs_plainly_by_default() {
    let path = socket_path();
    let mut command = Busd::command(&address_of(&path), None);
    command.stderr(Stdio::piped());
    let mut busd = Busd::start(command);
    busd.address();

    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
    let mut logs = String::new();
    let mut stderr = busd.child.stderr.take().unwrap();
    stderr.read_to_string(&mut logs).unwrap();
    assert!(logs.contains("Listening on UNIX socket file"), "{logs}");
    assert!(!logs.contains('\x1b'), "{logs:?}");
}

/// Without being asked to, busd logs a warning about what it ignores of its configuration, which
/// says where that is, and in which file, one that the configuration file includes here.
#[cfg(feature = "tracing-subscriber")]
#[test]
#[timeout(30000)]
fn warns_about_what_it_ignores_of_its_configuration() {
    let name = Alphanumeric.sample_string(&mut rng(), 10);
    let config = temp_dir().join(format!("{name}.conf"));
    let included = temp_dir().join(format!("{name}-included.conf"));
    let include = format!("<include>{name}-included.conf</include>");
    fs::write(&config, format!("<busconfig>{include}</busconfig>")).unwrap();
    let policy = r#"<policy at_console="true"/>"#;
    fs::write(&included, format!("<busconfig>\n  {policy}\n</busconfig>")).unwrap();
    let mut command = Busd::command_with(
        config.to_str().unwrap(),
        Some(&address_of(&socket_path())),
        None,
    );
    command.stderr(Stdio::piped());
    let mut busd = Busd::start(command);
    busd.address();

    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
    let mut logs = String::new();
    let mut stderr = busd.child.stderr.take().unwrap();
    stderr.read_to_string(&mut logs).unwrap();
    let warning = format!(
        "in '{}': unsupported rules of an `at_console` policy ignored at line 2, column 3",
        included.canonicalize().unwrap().display(),
    );
    assert!(logs.contains(&warning), "{logs}");
    for file in [&config, &included] {
        fs::remove_file(file).unwrap();
    }
}

/// Under a unit that systemd takes notifications from, but keeps no file descriptor store for,
/// busd fails to start, as it tells systemd that it has started through the store: it says which
/// setting the unit lacks.
#[cfg(target_os = "linux")]
#[test]
#[timeout(30000)]
fn no_start_without_a_store() {
    let notify_socket = socket_path();
    let _manager = UnixDatagram::bind(&notify_socket).unwrap();
    let mut command = Busd::command(&unix_address(), None);
    command
        .env("NOTIFY_SOCKET", &notify_socket)
        .stderr(Stdio::piped());
    let mut busd = Busd::start(command);

    let status = busd.wait();
    assert!(!status.success(), "busd started without a store");
    let mut errors = String::new();
    let mut stderr = busd.child.stderr.take().unwrap();
    stderr.read_to_string(&mut errors).unwrap();
    assert!(errors.contains("`FileDescriptorStoreMax=`"), "{errors}");
    fs::remove_file(&notify_socket).unwrap();
}

/// On `ReloadConfig`, busd reads its configuration again, and goes by the policy of it from then
/// on: it refuses a name to a client that it let own one, once the configuration lets no one own
/// names. A configuration that it can't read leaves it as it is.
#[test]
#[timeout(30000)]
fn reloads_its_configuration() {
    let s = Alphanumeric.sample_string(&mut rng(), 10);
    let address = address_of(&temp_dir().join(&s));
    let config = temp_dir().join(format!("{s}.conf"));
    write_config(&config, "", r#"<allow own="*"/>"#);
    let mut busd = Busd::start(Busd::command_with(
        config.to_str().unwrap(),
        Some(&address),
        None,
    ));
    let address = busd.address();

    zruntime::block_on(async {
        let client = connection::Builder::address(address).build().await.unwrap();
        request_name(&client, "org.busd.Daemon.Before")
            .await
            .unwrap();

        write_config(&config, "", r#"<deny own="*"/>"#);
        call_bus(&client, "ReloadConfig", &()).await.unwrap();
        let refused = request_name(&client, "org.busd.Daemon.After").await;
        assert!(
            matches!(refused, Err(fdo::Error::AccessDenied(_))),
            "busd goes by the configuration that it started with: {refused:?}"
        );

        fs::write(&config, "<busconfig>").unwrap();
        let failed = call_bus(&client, "ReloadConfig", &()).await;
        let ignored = "Config invalid. Reload ignored.";
        assert!(
            matches!(&failed, Err(fdo::Error::Failed(why)) if why == ignored),
            "busd took a configuration that it can't read: {failed:?}"
        );
        let refused = request_name(&client, "org.busd.Daemon.Still").await;
        assert!(
            matches!(refused, Err(fdo::Error::AccessDenied(_))),
            "busd let go of its policy: {refused:?}"
        );
    });

    fs::remove_file(&config).unwrap();
    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
}

/// busd keeps no more for a user than the limits of its configuration let it. `ReloadConfig` has it
/// go by those of the configuration as it is then.
#[test]
#[timeout(30000)]
fn goes_by_the_limits_of_its_configuration() {
    let s = Alphanumeric.sample_string(&mut rng(), 10);
    let config = temp_dir().join(format!("{s}.conf"));
    // As many file descriptors for each user as `num_connections` connections take.
    let limit_connections = |num_connections| {
        let max_fds = num_connections * busd::connection::Connection::RESOURCES.num_fds;
        let limits = format!(
            r#"<limit name="max_connections_per_user">1</limit>
            <limit name="max_outgoing_unix_fds">{max_fds}</limit>"#
        );
        write_config(&config, &limits, "");
    };
    limit_connections(2);
    let mut busd = Busd::start(Busd::command_with(
        config.to_str().unwrap(),
        Some(&address_of(&temp_dir().join(&s))),
        None,
    ));
    let address = busd.address();

    zruntime::block_on(async {
        let connect = || connection::Builder::address(address.clone()).build();
        let first = connect().await.unwrap();
        let _second = connect().await.unwrap();
        assert!(connect().await.is_err(), "busd took a third client");

        limit_connections(3);
        call_bus(&first, "ReloadConfig", &()).await.unwrap();
        let _third = connect().await.unwrap();
        assert!(connect().await.is_err(), "busd took a fourth client");
    });

    fs::remove_file(&config).unwrap();
    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
}

/// When busd runs out of file descriptors, it keeps serving its existing clients instead of
/// stopping, and logs a single warning. Once some clients disconnect, it accepts the client that
/// was waiting.
#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
#[test]
#[timeout(30000)]
fn serves_its_clients_out_of_file_descriptors() {
    let path = socket_path();
    let mut command = Busd::command(&address_of(&path), None);
    command.stderr(Stdio::piped());
    let mut busd = Busd::start(command);
    let address = busd.address();
    let logs = Logs::of(busd.child.stderr.take().unwrap());
    let served = zruntime::block_on(connection::Builder::address(address.clone()).build()).unwrap();

    let late = {
        // Clients stuck in their handshake: busd keeps file descriptors open for each until it
        // disconnects.
        let _held = [authenticating(&path), authenticating(&path)];
        // From now on, busd can't open another file descriptor: every one below the limit is open,
        // as the kernel always hands out the lowest free one, the ones held for `_held` included.
        let pid = busd.child.id();
        let limit = lowest_free_fd(pid);
        let limit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        let pid = libc::pid_t::try_from(pid).unwrap();
        // SAFETY: `limit` is the `rlimit` that the call reads, and the null pointer has it write
        // no other.
        let set = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, ptr::null_mut()) };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());

        let late = thread::spawn(move || {
            zruntime::block_on(async {
                let conn = connection::Builder::address(address).build().await?;
                call_bus(&conn, "GetId", &()).await?;

                zbus::Result::Ok(())
            })
        });
        let warning = logs.until("Failed to accept a new connection");
        assert!(warning.contains("Too many open files"), "{warning}");
        zruntime::block_on(call_bus(&served, "GetId", &())).unwrap();
        // Meanwhile, busd keeps retrying to accept the late client.
        thread::sleep(Duration::from_secs(2));
        assert!(busd.child.try_wait().unwrap().is_none(), "busd stopped");
        let warnings: Vec<_> = logs
            .so_far()
            .into_iter()
            .filter(|line| line.contains("Failed to accept a new connection"))
            .collect();
        assert!(warnings.is_empty(), "busd warned again: {warnings:?}");

        late
    };

    late.join().unwrap().unwrap();
    logs.until("Accepting new connections again");
    let status = busd.stop(libc::SIGTERM);
    assert!(status.success(), "busd exited with {status}");
}

/// Write a configuration with `limits` to `path`. Its policy lets everyone send and receive
/// everything, and has the rule `own` for the names that they ask for.
fn write_config(path: &Path, limits: &str, own: &str) {
    let config = format!(
        r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
        "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig>
            {limits}
            <policy context="default">
                <allow send_destination="*"/>
                <allow eavesdrop="true"/>
                {own}
            </policy>
        </busconfig>"#
    );

    fs::write(path, config).unwrap();
}

/// Have `conn` ask the bus for the well-known `name`.
async fn request_name(conn: &Connection, name: &str) -> fdo::Result<()> {
    call_bus(conn, "RequestName", &(name, 0u32)).await
}

/// Have `conn` call `method` of the bus, with `body`, and wait for the reply.
async fn call_bus<B>(conn: &Connection, method: &str, body: &B) -> fdo::Result<()>
where
    B: serde::Serialize + zbus::wire::DynamicType,
{
    let bus = "org.freedesktop.DBus";
    conn.call_method(Some(bus), "/org/freedesktop/DBus", Some(bus), method, body)
        .await?;

    Ok(())
}

/// A client that connects to the bus listening at `path` and authenticates, but never sends
/// `BEGIN`: busd keeps the file descriptors of its handshake open until the client disconnects.
///
/// This waits for busd to accept the authentication, by which time busd has opened all of them.
#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
fn authenticating(path: &Path) -> UnixStream {
    let mut client = UnixStream::connect(path).unwrap();
    let uid: String = busd::process::getuid()
        .to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    write!(client, "\0AUTH EXTERNAL {uid}\r\n").unwrap();
    let mut reply = String::new();
    BufReader::new(&client).read_line(&mut reply).unwrap();
    assert!(reply.starts_with("OK "), "busd replied `{reply}`");

    client
}

/// The lowest file descriptor number that the process `pid` doesn't have open. With its limit of
/// open file descriptors set to this, the process can't open any more.
#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
fn lowest_free_fd(pid: u32) -> libc::rlim_t {
    let open: HashSet<libc::rlim_t> = fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();

    (0..).find(|fd| !open.contains(fd)).unwrap()
}

/// The lines that busd logs, as it logs them.
#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
struct Logs(Receiver<String>);

#[cfg(all(target_os = "linux", feature = "tracing-subscriber"))]
impl Logs {
    /// The lines that busd logs to `stderr`, read on a thread of their own.
    fn of(stderr: ChildStderr) -> Self {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });

        Self(receiver)
    }

    /// Waits a few seconds at most for busd to log a line that contains `text`, and returns it.
    fn until(&self, text: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let timeout = deadline.saturating_duration_since(Instant::now());
            let line = self
                .0
                .recv_timeout(timeout)
                .unwrap_or_else(|e| panic!("busd logged no `{text}`: {e}"));
            if line.contains(text) {
                return line;
            }
        }
    }

    /// The lines that busd logged since the last of them that was looked at.
    fn so_far(&self) -> Vec<String> {
        self.0.try_iter().collect()
    }
}

/// A busd process, killed if it's still running when dropped.
struct Busd {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Busd {
    /// Starts busd, listening on `address`, and logging what `log` says, as `RUST_LOG` would.
    ///
    /// It reads the session configuration of the tests, rather than the one of the system. Without
    /// `log`, it logs as it does without `RUST_LOG`, whatever the `RUST_LOG` of the tests.
    fn spawn(address: &str, log: Option<&str>) -> Self {
        Self::start(Self::command(address, log))
    }

    /// The command that [`Busd::spawn`] runs.
    ///
    /// busd runs as it would without systemd, whatever the environment of the tests tells of it.
    fn command(address: &str, log: Option<&str>) -> Command {
        Self::command_with(CONFIG, Some(address), log)
    }

    /// The command that [`Busd::spawn`] runs, with the configuration file `config` rather than the
    /// session configuration of the tests. Without `address`, busd listens where `config` says, or
    /// where it does by default.
    fn command_with(config: &str, address: Option<&str>, log: Option<&str>) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_busd"));
        command
            .args(["--config", config, "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(address) = address {
            command.args(["--address", address]);
        }
        match log {
            Some(log) => command.env("RUST_LOG", log),
            None => command.env_remove("RUST_LOG"),
        };
        for var in SYSTEMD_VARS {
            command.env_remove(var);
        }

        command
    }

    /// Starts busd with `command`, as [`Busd::command`] makes it.
    fn start(mut command: Command) -> Self {
        let mut child = command.spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());

        Self { child, stdout }
    }

    /// Waits for busd to listen, and returns the address that it prints for its clients.
    fn address(&mut self) -> Address {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let line = line.trim_end();

        Address::from_str(line)
            .unwrap_or_else(|e| panic!("busd printed `{line}` rather than an address: {e}"))
    }

    /// Sends `signal` to busd, and waits a few seconds at most for it to exit.
    ///
    /// A busd that doesn't exit so fails the test, which then kills it, rather than hang the test
    /// until it times out, which would leave busd running.
    fn stop(&mut self, signal: c_int) -> ExitStatus {
        busd::testing::kill(&self.child, signal).unwrap();

        self.wait()
    }

    /// Waits a few seconds at most for busd to exit.
    ///
    /// A busd that doesn't exit so fails the test, which then kills it, rather than hang the test
    /// until it times out, which would leave busd running.
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "busd didn't exit");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Busd {
    fn drop(&mut self) {
        // It has already exited, unless a test failed before it stopped it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const CONFIG: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/session.conf");

/// What systemd tells a service of in its environment: the sockets that it passes, the socket to
/// send notifications to, and how many file descriptors it may store.
const SYSTEMD_VARS: [&str; 6] = [
    "LISTEN_PID",
    "LISTEN_PIDFDID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    "NOTIFY_SOCKET",
    "FDSTORE",
];
