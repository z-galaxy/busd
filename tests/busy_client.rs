#![cfg(feature = "testing")]

use std::{future::poll_fn, path::Path, sync::Arc, task::Poll, thread};

use anyhow::ensure;
use busd::testing::{init_tracing, path_of, unread, with_bus, RawClient};
use ntest::timeout;
use tracing::instrument;
use zbus::{names::OwnedUniqueName, Message};
use zruntime::unblock;

/// The turn of a client ends after a while, even if the client sends messages as fast as the bus
/// forwards them. The bus looks for messages of the others then. So the message of another client
/// gets to its recipient soon.
#[test]
#[instrument]
#[timeout(30000)]
fn message_while_others_keep_the_bus_busy() {
    init_tracing();

    busd::testing::block_on(with_bus(message_while_others_keep_the_bus_busy_));
}

async fn message_while_others_keep_the_bus_busy_(address: String) -> anyhow::Result<()> {
    let ((client, name), others) = client_and_others(&address).await?;
    let others = others
        .into_iter()
        .map(|(other, name)| Ok(keep_busy(other, &signal_to_itself(&name)?)))
        .collect::<anyhow::Result<_>>()?;

    expect_soon(client, signal_to_itself(&name)?, others).await
}

/// A client, and [`NUM_OTHERS`] others, each with its unique name.
async fn client_and_others(address: &str) -> anyhow::Result<(NamedClient, Vec<NamedClient>)> {
    let path = path_of(address);
    unblock(move || {
        let others: anyhow::Result<_> = (0..NUM_OTHERS).map(|_| connect(&path)).collect();

        Ok((connect(&path)?, others?))
    })
    .await
}

/// Have `client` send `msg` [`NUM_MESSAGES`] times, as fast as the bus takes them.
fn keep_busy(client: RawClient, msg: &Message) -> Arc<RawClient> {
    let client = Arc::new(client);
    let messages = msg.data().repeat(NUM_MESSAGES);
    let sender = client.clone();
    // They don't fit in the socket. The test may disconnect the client before all of them are sent.
    thread::spawn(move || sender.send_with_fds(&messages, &[]).ok());

    client
}

/// Have `client` send `msg` while `others` keep the bus busy, and check that the bus soon sends
/// something to `client` for that.
///
/// The others may get up to a quarter of [`NUM_MESSAGES`] in all meanwhile. That is far more than
/// the bus sends them in a turn of each.
async fn expect_soon(
    client: RawClient,
    msg: Message,
    others: Vec<Arc<RawClient>>,
) -> anyhow::Result<()> {
    // How many bytes the others got since `client` sent `msg`.
    let mut num_bytes_meanwhile = None;
    let num_bytes_meanwhile = poll_fn(|cx| {
        let mut num_bytes = 0;
        for other in &others {
            num_bytes += other.read_available()?.len();
        }
        if let Some(num_bytes_meanwhile) = &mut num_bytes_meanwhile {
            *num_bytes_meanwhile += num_bytes;
            if unread(&client)? > 0 {
                return Poll::Ready(anyhow::Ok(*num_bytes_meanwhile));
            }
        } else if num_bytes > 0 {
            client.send(&msg)?;
            num_bytes_meanwhile = Some(0);
        }
        cx.waker().wake_by_ref();

        Poll::Pending
    })
    .await?;
    for other in &others {
        other.disconnect()?;
    }
    // The messages that the bus sends the others are as long.
    let len = client.read_message()?.len();
    ensure!(
        num_bytes_meanwhile <= NUM_MESSAGES / 4 * len,
        "the others got {} messages meanwhile",
        num_bytes_meanwhile / len
    );

    Ok(())
}

/// How many messages a client sends to keep the bus busy.
const NUM_MESSAGES: usize = 10_000;

/// How many clients keep the bus busy while another one sends a message.
const NUM_OTHERS: usize = 4;

/// A signal of the client `name` to itself.
fn signal_to_itself(name: &OwnedUniqueName) -> zbus::Result<Message> {
    Message::signal("/org/zbus/Busy", "org.zbus.Busy", "Signal")
        .sender(name)
        .destination(name)
        .build(&())
}

/// A client of the bus on `path`, and its unique name. The client has read all that the bus sent
/// it.
fn connect(path: &Path) -> anyhow::Result<NamedClient> {
    let (client, name) = RawClient::connect(path)?;
    // The `NameAcquired` signal of its unique name.
    client.read_message()?;

    Ok((client, name))
}

/// A client, and its unique name.
type NamedClient = (RawClient, OwnedUniqueName);
