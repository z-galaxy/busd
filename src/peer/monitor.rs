use zbus::{message::Header, names::BusName, Message};

use crate::name_registry::NameRegistry;

use super::Client;

/// A monitor: a client that, as a peer, asked the bus to see the messages that go through it
/// (`org.freedesktop.DBus.Monitoring.BecomeMonitor`), and is not a peer anymore.
///
/// The bus sends it the messages that it is [`interested`](Self::interested) in, and takes no
/// messages from it: the bus disconnects a monitor that sends a message.
#[derive(Debug)]
pub struct Monitor {
    client: Client,
}

impl Monitor {
    /// The monitor, as a client of the bus.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Whether the monitor gets `msg`, whose header is `header`. It gets the messages that one of
    /// its match rules matches, and the messages for the monitor itself.
    pub fn interested(
        &self,
        msg: &Message,
        header: &Header<'_>,
        name_registry: &NameRegistry,
    ) -> bool {
        header.destination() == Some(&BusName::from(self.client.unique_name()))
            || self
                .client
                .match_rules()
                .matches(msg, header, name_registry)
    }

    /// The monitor, as a client of the bus, as a mutable reference.
    #[cfg(target_os = "linux")]
    pub(crate) fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }

    /// The monitor's client, which the monitor gives up.
    #[cfg(target_os = "linux")]
    pub(crate) fn into_client(self) -> Client {
        self.client
    }

    /// Turn `client`, a peer until then, into a monitor.
    pub(super) fn new(mut client: Client) -> Self {
        client.set_monitor();

        Self { client }
    }
}
