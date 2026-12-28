use crate::{debug, warn};
use anyhow::{bail, Context, Ok, Result};
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
use std::{
    env,
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    time::Duration,
};
use zbus::{
    address::{
        transport::{Unix, UnixSocket},
        Transport,
    },
    fdo::ConnectionCredentials,
    Address, Guid, OwnedGuid,
};
use zruntime::spawn_local;

#[cfg(target_os = "linux")]
pub(crate) mod handover;
mod listener;
#[cfg(target_os = "linux")]
pub use crate::peers::handover::ClientHandover;
#[cfg(target_os = "linux")]
pub use handover::{Handover, STOP_TIMEOUT};
use listener::Listener;
#[cfg(target_os = "linux")]
mod systemd;
#[cfg(target_os = "linux")]
pub use systemd::STORE_KEY;

use crate::{config::Config, peer::SEND_TIMEOUT, peers::Peers, policy::Policy, user::Resources};

/// The bus.
///
/// The bus runs on a [zruntime] `LocalRuntime`, with all of its tasks and the connections of its
/// clients. Create and run it from inside [`LocalRuntime::block_on`], or from a task of that
/// runtime. The thread that runs the runtime then runs all of them.
///
/// [zruntime]: https://docs.rs/zruntime
/// [`LocalRuntime::block_on`]: zruntime::Runtime::block_on
#[derive(Debug)]
pub struct Bus {
    listener: Listener,
    address: Address,
    peers: Peers,
    guid: OwnedGuid,
    /// The number of the last client that connected.
    next_id: usize,
    send_timeout: Duration,
}

impl Bus {
    pub async fn for_address(address: Option<&str>) -> Result<Self> {
        let address = match address {
            Some(address) => Address::from_str(address)?,
            None => default_address(),
        };
        let Transport::Unix(unix) = address.transport() else {
            bail!("Unsupported address `{address}`: the bus only listens on unix sockets.");
        };
        let guid: OwnedGuid = match address.guid() {
            Some(guid) => guid.to_owned().into(),
            None => Guid::generate().into(),
        };
        let listener = Listener::bind(unix).await?;

        Self::new(listener, guid)
    }

    /// Create a bus that listens on `listener`, a socket that listens already, such as the one that
    /// systemd's socket activation passes.
    ///
    /// The bus gives the address of the socket out as its own, with a GUID of its own. The socket
    /// stays with whoever passed it: the bus doesn't remove its file as it goes.
    #[cfg(target_os = "linux")]
    pub async fn for_listener(listener: OwnedFd) -> Result<Self> {
        let listener = Listener::from_fd(listener, false)?;

        Self::new(listener, Guid::generate().into())
    }

    pub fn address(&self) -> &Address {
        &self.address
    }

    /// Set how long the bus waits for a client to take a message, before it disconnects the client.
    ///
    /// It is [`SEND_TIMEOUT`] unless set otherwise, or given to `Bus::take_over`, and applies to
    /// the clients that connect from then on.
    pub fn set_send_timeout(&mut self, timeout: Duration) {
        self.send_timeout = timeout;
    }

    /// Set how much the bus keeps for each user at most, of what [`Users`] accounts.
    ///
    /// The bus refuses a connection of a user beyond the maximum. It disconnects a client that
    /// sends more of a message that isn't whole yet than it may keep for the client's user. It
    /// answers a call to a connection of a user beyond the maximum with a `LimitsExceeded` error.
    /// The calls of other users only get a share of the maximum: see [`User::charge`].
    ///
    /// The maximum is [`Resources::MAX_PER_USER`] unless set otherwise, or given to
    /// `Bus::take_over`, and applies to every user at once.
    ///
    /// [`Users`]: crate::user::Users
    /// [`User::charge`]: crate::user::User::charge
    pub fn set_max_per_user(&mut self, max: Resources) {
        self.peers.users().set_max(max);
    }

    /// Set the policy that the bus goes by: who may connect, own which names, and send and receive
    /// which messages.
    ///
    /// It is the open policy of [`Policy::default`] unless set otherwise, or given to
    /// `Bus::take_over`, and applies to the clients that connect from then on, and to those that
    /// the bus has.
    pub fn set_policy(&mut self, policy: Rc<Policy>) {
        self.peers.set_policy(policy);
    }

    /// Have `ReloadConfig` set the policy and the limits of the configuration that `read` returns:
    /// see [`Bus::set_policy`] and [`Bus::set_max_per_user`].
    ///
    /// `read` reads the configuration of the bus again, on a thread of its own, as that may block.
    /// On that thread, the bus also reads the ids of the users and groups that the policy may name.
    /// It goes on forwarding the messages of its peers meanwhile, but the calls to the bus itself
    /// wait for the reload, as the bus answers them one at a time. If `read` fails, so does the
    /// call, and the bus goes on by the policy and the limits that it has. Until the bus is told
    /// how to read its configuration again, it has nothing to reload, and the call fails.
    pub fn set_reload<F>(&mut self, read: F)
    where
        F: FnMut() -> Result<Config> + Send + 'static,
    {
        self.peers.set_reload(read);
    }

    /// Accept new connections, and serve each client in its own task, until the listening socket
    /// breaks.
    ///
    /// When accepting fails because the bus runs out of resources, such as file descriptors, the
    /// bus pauses accepting new connections, keeps serving its existing clients, and retries until
    /// accepting succeeds. This returns only when the listening socket is broken, with the error
    /// that says so.
    pub async fn run(&mut self) -> Result<()> {
        loop {
            self.accept_next().await?;
        }
    }

    // AsyncDrop would have been nice!
    pub async fn cleanup(self) -> Result<()> {
        self.listener.remove().await.map_err(Into::into)
    }

    pub fn peers(&self) -> &Peers {
        &self.peers
    }

    pub fn guid(&self) -> &OwnedGuid {
        &self.guid
    }

    /// Create a bus with `guid` that listens on `listener`.
    fn new(listener: Listener, guid: OwnedGuid) -> Result<Self> {
        let address = listener.address(&guid)?;
        let peers = Peers::new(guid.clone());

        Ok(Self::with_peers(listener, address, guid, peers))
    }

    /// Create a bus with `guid` that listens on `listener` at `address`, and whose peers are
    /// `peers`.
    fn with_peers(listener: Listener, address: Address, guid: OwnedGuid, peers: Peers) -> Self {
        Self {
            listener,
            address,
            peers,
            guid,
            next_id: 0,
            send_timeout: SEND_TIMEOUT,
        }
    }

    async fn accept_next(&mut self) -> Result<()> {
        let stream = self.listener.accept().await?;
        debug!("Accepted connection on address `{}`", self.address);

        let id = self.next_id();
        let peers = self.peers.clone();
        let guid = self.guid.clone();
        let send_timeout = self.send_timeout;
        spawn_local(async move {
            let res = async {
                // The client is an object of its user from the start, before its handshake, so
                // its user is the one that its socket tells, for a client in another PID namespace
                // too. The peer keeps these credentials.
                let credentials = ConnectionCredentials::from_socket(&stream)?;
                let uid = credentials
                    .unix_user_id()
                    .context("The client has no user")?;
                let gids = credentials.unix_group_ids().map_or(&[][..], Vec::as_slice);
                // Dropping the stream closes the connection.
                if !peers.may_connect(uid, gids) {
                    warn!(
                        "Refusing a client of the user {uid}, as the policy does not let it \
                         connect"
                    );

                    return Ok(());
                }
                peers
                    .add(&guid, id, stream, credentials, send_timeout, uid)
                    .await
            };
            if let Err(e) = res.await {
                warn!("Failed to establish connection: {}", e);
            }
        })
        .detach();

        Ok(())
    }

    fn next_id(&mut self) -> usize {
        self.next_id += 1;

        self.next_id
    }
}

/// The address of the unix socket file at `path`.
///
/// The address percent-encodes the characters of the path that an address can't hold as they are,
/// such as `%` and `,`. The tests and the benchmarks build the addresses of their sockets with it.
pub fn address_of(path: &Path) -> String {
    let unix = Unix::new(UnixSocket::File(path.to_owned()));

    Address::new(Transport::Unix(unix)).to_string()
}

/// A socket in the user's runtime directory, `$XDG_RUNTIME_DIR` or else `/run/user/<uid>`, or in
/// the directory for temporary files if the user has no runtime directory.
///
/// The address holds the path of the directory as it is. Parsed out of an address, the path would
/// end at a `,`, and a `%` in it would start an escape.
fn default_address() -> Address {
    let dir = env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let dir = Path::new("/run/user").join(crate::process::getuid().to_string());

            dir.is_dir().then_some(dir)
        })
        .unwrap_or_else(env::temp_dir);

    Address::new(Transport::Unix(Unix::new(UnixSocket::Dir(dir))))
}
