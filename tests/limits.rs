//! The limits on what the bus keeps for each user.
#![cfg(feature = "testing")]

use std::{fs::File, os::fd::AsFd};

use anyhow::ensure;
use busd::{
    connection,
    testing::{check_served, init_tracing, path_of, with_max_per_user, RawClient, TestBus},
    user::Resources,
};
use ntest::timeout;
use tracing::instrument;
use zbus::{wire::Fd, Message};
use zruntime::unblock;

/// The bus refuses a connection beyond the file descriptors that it may keep for the user of the
/// client. It takes another one once a connection of that user goes.
#[test]
#[instrument]
#[timeout(30000)]
fn connections() {
    init_tracing();

    let max = fds(2 * connection::Connection::RESOURCES.num_fds);
    busd::testing::block_on(with_max_per_user(max, connections_));
}

/// The bus disconnects a client that sends more file descriptors ahead of the rest of a message
/// than the bus may keep for the user of the client. It serves the other clients of that user on.
#[test]
#[instrument]
#[timeout(30000)]
fn fds_of_an_unfinished_message() {
    init_tracing();

    // The bus may keep one more than those of the two connections.
    let max = fds(2 * connection::Connection::RESOURCES.num_fds + 1);
    busd::testing::block_on(with_max_per_user(max, fds_of_an_unfinished_message_));
}

async fn connections_(bus: TestBus) -> anyhow::Result<()> {
    let first = bus.connect().await?;
    let second = bus.connect().await?;
    ensure!(bus.connect().await.is_err(), "the bus took a third client");
    check_served(&first).await?;

    second.close().await?;
    // The bus may take a moment to see that the client went.
    while bus.connect().await.is_err() {}

    Ok(())
}

async fn fds_of_an_unfinished_message_(bus: TestBus) -> anyhow::Result<()> {
    let other = bus.connect().await?;
    let path = path_of(bus.address());
    unblock(move || {
        let (client, _) = RawClient::connect(&path)?;
        let null = File::open("/dev/null")?;
        let msg = Message::signal("/org/zbus/Limits", "org.zbus.Limits", "Fds")
            .build(&[Fd::from(&null), Fd::from(&null)])?;
        client.send_with_fds(&msg.data()[..20], &[null.as_fd(); 2])?;

        client.disconnected().map_err(anyhow::Error::from)
    })
    .await?;
    check_served(&other).await?;
    // The bus no longer keeps anything of the client that it disconnected.
    let _ = bus.connect().await?;

    Ok(())
}

/// The maximum of a user that the bus keeps `num_fds` file descriptors for.
fn fds(num_fds: usize) -> Resources {
    Resources {
        num_fds,
        ..Resources::MAX_PER_USER
    }
}
