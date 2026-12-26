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

/// A signal that a client sends with two flags, one of which the bus doesn't know, gets to its
/// recipient with the other one alone. The client can still call the bus after that.
#[test]
#[instrument]
#[timeout(30000)]
fn unknown_flag() {
    init_tracing();

    busd::testing::block_on(with_bus(unknown_flag_));
}

async fn unknown_flag_(address: String) -> anyhow::Result<()> {
    let recipient = connect(&address).await?;
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface(INTERFACE)
        .build()?;
    let mut signals = MessageStream::for_match_rule(rule, &recipient, None).await?;
    let sender = connect(&address).await?;

    let signal = Message::signal(PATH, INTERFACE, "Unknown")
        .with_flags(Flags::NO_AUTO_START | Flags::from_bits_retain(0x40))
        .build(&())?;
    sender.send(&signal).await?;

    let msg = signals.try_next().await?.unwrap();
    let flags = msg.primary_header().flags();
    ensure!(
        flags == Flags::NO_AUTO_START,
        "the signal got to its recipient with {flags:?}",
    );
    DBusProxy::new(&sender).await?.get_id().await?;

    Ok(())
}

const PATH: &str = "/org/zbus/Flags";
const INTERFACE: &str = "org.zbus.Flags";
