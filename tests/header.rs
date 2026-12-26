#![cfg(feature = "testing")]

use anyhow::ensure;
use busd::testing::{connect, init_tracing, with_bus};
use futures_util::TryStreamExt;
use ntest::timeout;
use tracing::instrument;
use zbus::{
    fdo::DBusProxy,
    message::{self, Flags},
    MatchRule, Message, MessageStream,
};

/// A signal that a client sends with a header field that the bus doesn't know gets to its recipient
/// without the field.
#[test]
#[instrument]
#[timeout(30000)]
fn unknown_field() {
    init_tracing();

    busd::testing::block_on(with_bus(unknown_field_));
}

/// A signal that a client sends with two flags, one of which the bus doesn't know, gets to its
/// recipient with the other one alone.
#[test]
#[instrument]
#[timeout(30000)]
fn unknown_flag() {
    init_tracing();

    busd::testing::block_on(with_bus(unknown_flag_));
}

async fn unknown_field_(address: String) -> anyhow::Result<()> {
    // The code of the sender field, which the signature of its value follows, becomes one that the
    // bus doesn't know.
    let with_sender = Message::signal(PATH, INTERFACE, "Unknown")
        .sender(":busd.1")
        .build(&"body")?;
    let mut bytes = with_sender.data().to_vec();
    let code = bytes
        .windows(4)
        .position(|start| start == [7, 1, b's', 0])
        .unwrap();
    bytes[code] = 10;
    let signal = Message::from_parts(bytes, &mut vec![])?;

    let msg = relayed(&address, &signal).await?;
    ensure!(
        !msg.has_unknown_header_fields(),
        "the signal got to its recipient with the field",
    );
    let body: String = msg.body().deserialize()?;
    ensure!(body == "body", "the body is {body:?}");

    Ok(())
}

async fn unknown_flag_(address: String) -> anyhow::Result<()> {
    let signal = Message::signal(PATH, INTERFACE, "Unknown")
        .with_flags(Flags::NO_AUTO_START | Flags::from_bits_retain(0x40))
        .build(&())?;

    let msg = relayed(&address, &signal).await?;
    let flags = msg.primary_header().flags();
    ensure!(
        flags == Flags::NO_AUTO_START,
        "the signal got to its recipient with {flags:?}",
    );

    Ok(())
}

/// `signal` as a recipient gets it from another client of the bus at `address`. That client stays
/// connected: it calls the bus once the recipient has the signal.
async fn relayed(address: &str, signal: &Message) -> anyhow::Result<Message> {
    let recipient = connect(address).await?;
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface(INTERFACE)
        .build()?;
    let mut signals = MessageStream::for_match_rule(rule, &recipient, None).await?;
    let sender = connect(address).await?;

    sender.send(signal).await?;
    let relayed = signals.try_next().await?.unwrap();
    DBusProxy::new(&sender).await?.get_id().await?;

    Ok(relayed)
}

const PATH: &str = "/org/zbus/Header";
const INTERFACE: &str = "org.zbus.Header";
