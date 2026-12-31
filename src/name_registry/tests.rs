use zbus::fdo::Error;

use super::*;
use crate::user::Users;

/// The peaks follow the names that have an owner, and the names that one owner has, and only
/// ever go up.
#[test]
fn peaks_of_names_taken_and_released() {
    let mut registry = NameRegistry::default();
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (0, 0)
    );

    request(
        &mut registry,
        "org.busd.One",
        ":busd.1",
        RequestNameFlags::empty(),
    );
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (1, 1)
    );
    request(
        &mut registry,
        "org.busd.Two",
        ":busd.1",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.Three",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (3, 2)
    );

    for name in ["org.busd.One", "org.busd.Two", "org.busd.Three"] {
        let owner = registry.lookup(&name.try_into().unwrap()).unwrap().clone();
        registry.release_name(name.try_into().unwrap(), owner.inner().clone());
    }
    assert_eq!(registry.all_names().len(), 0);
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (3, 2)
    );
}

/// A client that queues for a name does not own it, so it does not raise the peaks.
#[test]
fn peaks_ignore_queued_names() {
    let mut registry = NameRegistry::default();
    request(
        &mut registry,
        "org.busd.One",
        ":busd.1",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.Two",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.Two",
        ":busd.1",
        RequestNameFlags::empty(),
    );

    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (2, 1)
    );
}

/// A name that another client takes over counts for its new owner.
#[test]
fn peaks_of_names_replaced() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    request(
        &mut registry,
        "org.busd.Two",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.Three",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (3, 2)
    );

    let (_, changed) = request(
        &mut registry,
        "org.busd.One",
        ":busd.2",
        RequestNameFlags::REPLACE_EXISTING,
    );
    assert!(changed.is_some());
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (3, 3)
    );
}

/// A name that goes to the first client in its queue as its owner releases it counts for that
/// client.
#[test]
fn peaks_of_names_released_to_the_queue() {
    let mut registry = NameRegistry::default();
    request(
        &mut registry,
        "org.busd.One",
        ":busd.1",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.Two",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    request(
        &mut registry,
        "org.busd.One",
        ":busd.2",
        RequestNameFlags::empty(),
    );
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (2, 1)
    );

    let (_, changed) = registry.release_name(
        "org.busd.One".try_into().unwrap(),
        UniqueName::try_from(":busd.1").unwrap(),
    );
    assert!(changed.is_some_and(|changed| changed.new_owner.is_some()));
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (2, 2)
    );
}

/// The names that another instance of the bus hands over count too.
#[test]
fn peaks_of_names_inserted() {
    let mut registry = NameRegistry::default();
    for (name, owner_name) in [
        ("org.busd.One", ":busd.1"),
        ("org.busd.Two", ":busd.1"),
        ("org.busd.Three", ":busd.2"),
    ] {
        let owners = [owner_name, ":busd.3"].map(owner);
        registry.insert(name.try_into().unwrap(), owners);
    }

    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (3, 2)
    );
}

/// The peak of the names of one owner follows the names that the owner has at a time: a name
/// that it lost, by letting go of it, by its being taken over or by going, no longer counts
/// once it gains another.
#[test]
fn peak_of_an_owner_counts_the_names_that_it_has() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;
    let owner = UniqueName::try_from(":busd.1").unwrap();

    request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    registry.release_name("org.busd.One".try_into().unwrap(), owner.clone());
    request(&mut registry, "org.busd.Two", ":busd.1", replaceable);
    assert_eq!(registry.peak_names_per_owner(), 1);

    request(&mut registry, "org.busd.Two", ":busd.2", replace);
    request(&mut registry, "org.busd.Three", ":busd.1", replaceable);
    assert_eq!(registry.peak_names_per_owner(), 1);

    registry.release_all(owner);
    request(&mut registry, "org.busd.Four", ":busd.1", replaceable);
    assert_eq!(registry.peak_names_per_owner(), 1);

    request(&mut registry, "org.busd.Five", ":busd.1", replaceable);
    assert_eq!(registry.peak_names_per_owner(), 2);
}

/// A peer that queued for a name and then took it over is in the queue no more: the name that
/// it lets go of doesn't come back to it. The peer that it took the name from asked not to be
/// queued, so no one is left to get the name.
#[test]
fn taking_a_name_over_leaves_its_queue() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let first = replaceable | RequestNameFlags::DO_NOT_QUEUE;
    request(&mut registry, "org.busd.One", ":busd.1", first);
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.2", replaceable);
    assert_eq!(reply, RequestNameReply::InQueue);
    let replace = RequestNameFlags::REPLACE_EXISTING;
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(reply, RequestNameReply::PrimaryOwner);
    assert_eq!(queue(&registry, "org.busd.One"), [""; 0]);

    let owner = UniqueName::try_from(":busd.2").unwrap();
    let (_, changed) = registry.release_name("org.busd.One".try_into().unwrap(), owner);
    assert_eq!(changed.unwrap().new_owner, None);
    assert_eq!(registry.lookup(&"org.busd.One".try_into().unwrap()), None);
    assert_eq!(
        (registry.peak_names(), registry.peak_names_per_owner()),
        (1, 1)
    );
    let owned = registry.owned_by(":busd.2");
    assert_eq!((owned.now, owned.peak), (0, 1));
}

/// The owner that a name is taken over from is first in line to get it back, ahead of those
/// that queued before, unless it asked not to queue.
#[test]
fn a_replaced_owner_queues_for_its_name() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;
    request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    request(&mut registry, "org.busd.One", ":busd.3", replaceable);
    let (reply, changed) = request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(reply, RequestNameReply::PrimaryOwner);
    let changed = changed.unwrap();
    assert_eq!(changed.old_owner.unwrap(), ":busd.1");
    assert_eq!(queue(&registry, "org.busd.One"), [":busd.1", ":busd.3"]);

    let name = WellKnownName::try_from("org.busd.One").unwrap();
    let owner = UniqueName::try_from(":busd.2").unwrap();
    let (_, changed) = registry.release_name(name.clone(), owner);
    assert_eq!(changed.unwrap().new_owner.unwrap(), ":busd.1");
    // It queued as it asked for the name, so it lets another take the name over still.
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(reply, RequestNameReply::PrimaryOwner);

    let unqueued = replaceable | RequestNameFlags::DO_NOT_QUEUE;
    request(&mut registry, "org.busd.Two", ":busd.1", unqueued);
    request(&mut registry, "org.busd.Two", ":busd.2", replace);
    assert_eq!(queue(&registry, "org.busd.Two"), [""; 0]);
}

/// The flags of an owner are those of its last request for the name: one that asks again
/// changes whether it queues once another takes the name over, and whether another may.
#[test]
fn an_owner_that_asks_again_changes_its_flags() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;
    let unqueued = replaceable | RequestNameFlags::DO_NOT_QUEUE;
    request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.1", unqueued);
    assert_eq!(reply, RequestNameReply::AlreadyOwner);
    request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(queue(&registry, "org.busd.One"), [""; 0]);

    // The new owner asked without `ALLOW_REPLACEMENT`, and then asks again with it.
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.1", replace);
    assert_eq!(reply, RequestNameReply::InQueue);
    request(&mut registry, "org.busd.One", ":busd.2", replaceable);
    let (reply, _) = request(&mut registry, "org.busd.One", ":busd.1", replace);
    assert_eq!(reply, RequestNameReply::PrimaryOwner);
}

/// A peer that asks for a taken name more than once is in its queue once, with the flags of
/// its last request, so that a peer that is gone never gets the name.
#[test]
fn queueing_twice_is_queueing_once() {
    let mut registry = NameRegistry::default();
    let flags = RequestNameFlags::empty();
    request(&mut registry, "org.busd.One", ":busd.1", flags);
    for flags in [flags, RequestNameFlags::ALLOW_REPLACEMENT] {
        let (reply, _) = request(&mut registry, "org.busd.One", ":busd.2", flags);
        assert_eq!(reply, RequestNameReply::InQueue);
    }
    assert_eq!(queue(&registry, "org.busd.One"), [":busd.2"]);
    let name = WellKnownName::try_from("org.busd.One").unwrap();
    let queued = registry.waiting_list(name.clone()).unwrap().next().unwrap();
    assert!(queued.allow_replacement());

    // The peer goes, and then the owner lets go of the name: no one has it.
    let gone = UniqueName::try_from(":busd.2").unwrap();
    assert!(registry.release_all(gone).is_empty());
    let owner = UniqueName::try_from(":busd.1").unwrap();
    let (_, changed) = registry.release_name(name.clone(), owner);
    assert_eq!(changed.unwrap().new_owner, None);
    assert_eq!(registry.lookup(&name), None);
}

/// A peer in the queue of a name leaves it if it asks for the name again, but not to queue. It
/// doesn't get the name later.
#[test]
fn asking_not_to_queue_leaves_the_queue() {
    let mut registry = NameRegistry::default();
    let flags = RequestNameFlags::empty();
    for peer in [":busd.1", ":busd.2", ":busd.3"] {
        request(&mut registry, "org.busd.One", peer, flags);
    }
    let unqueued = RequestNameFlags::DO_NOT_QUEUE;
    let (reply, changed) = request(&mut registry, "org.busd.One", ":busd.2", unqueued);
    assert_eq!(reply, RequestNameReply::Exists);
    assert!(changed.is_none());
    assert_eq!(queue(&registry, "org.busd.One"), [":busd.3"]);
    assert_eq!(names_of(&registry, ":busd.2"), [""; 0]);

    let owner = UniqueName::try_from(":busd.1").unwrap();
    let (_, changed) = registry.release_name("org.busd.One".try_into().unwrap(), owner);
    assert_eq!(changed.unwrap().new_owner.unwrap(), ":busd.3");
}

/// The clients that left the queue for a name take up no room any more, however many they were.
#[test]
fn queue_gives_its_room_back() {
    let mut registry = NameRegistry::default();
    let clients: Vec<_> = (0..1000).map(|i| format!(":busd.{i}")).collect();
    for client in &clients {
        let flags = RequestNameFlags::empty();
        request(&mut registry, "org.busd.One", client, flags);
    }

    // The first half own the name, one after the other. Most of the others leave the queue.
    for client in clients[..500].iter().chain(&clients[510..750]) {
        release(&mut registry, "org.busd.One", client);
    }
    for client in &clients[750..] {
        let unqueued = RequestNameFlags::DO_NOT_QUEUE;
        request(&mut registry, "org.busd.One", client, unqueued);
    }
    assert_eq!(queue(&registry, "org.busd.One"), clients[501..510]);
    let capacity = registry.names["org.busd.One"].waiting_list.capacity();
    assert!(capacity < 100, "{capacity}");
}

/// The registry tells how many names an owner has and the most that it had. Releasing a name
/// keeps the peak, and `release_all`, as for a peer that disconnects, resets both.
#[test]
fn names_of_one_owner() {
    let mut registry = NameRegistry::default();
    let flags = RequestNameFlags::empty();
    let owner = UniqueName::try_from(":busd.1").unwrap();
    let owned = registry.owned_by(":busd.1");
    assert_eq!((owned.now, owned.peak), (0, 0));

    request(&mut registry, "org.busd.One", ":busd.1", flags);
    request(&mut registry, "org.busd.Two", ":busd.1", flags);
    request(&mut registry, "org.busd.Three", ":busd.2", flags);
    // Queueing for a name is not owning it.
    request(&mut registry, "org.busd.Three", ":busd.1", flags);
    let owned = registry.owned_by(":busd.1");
    assert_eq!((owned.now, owned.peak), (2, 2));

    registry.release_name("org.busd.One".try_into().unwrap(), owner.clone());
    let owned = registry.owned_by(":busd.1");
    assert_eq!((owned.now, owned.peak), (1, 2));

    registry.release_all(owner);
    let owned = registry.owned_by(":busd.1");
    assert_eq!((owned.now, owned.peak), (0, 0));
    let owned = registry.owned_by(":busd.2");
    assert_eq!((owned.now, owned.peak), (1, 1));
}

/// A peer is known by the names that it owns and those that it queues for, each once.
#[test]
fn names_of_owners_and_queued_peers() {
    let mut registry = NameRegistry::default();
    assert!(registry.names_of(":busd.1").is_empty());

    let flags = RequestNameFlags::empty();
    request(&mut registry, "org.busd.One", ":busd.1", flags);
    request(&mut registry, "org.busd.Two", ":busd.2", flags);
    request(&mut registry, "org.busd.Two", ":busd.1", flags);
    request(&mut registry, "org.busd.Two", ":busd.1", flags);
    assert_eq!(
        names_of(&registry, ":busd.1"),
        ["org.busd.One", "org.busd.Two"]
    );
    assert_eq!(names_of(&registry, ":busd.2"), ["org.busd.Two"]);
}

/// A name that another peer takes over is a name of that peer. It stays one of the peer that
/// had it, which queues for it, unless that peer asked not to queue.
#[test]
fn names_of_peers_after_a_name_is_taken_over() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;
    request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(names_of(&registry, ":busd.1"), ["org.busd.One"]);
    assert_eq!(names_of(&registry, ":busd.2"), ["org.busd.One"]);

    let unqueued = replaceable | RequestNameFlags::DO_NOT_QUEUE;
    request(&mut registry, "org.busd.Two", ":busd.1", unqueued);
    request(&mut registry, "org.busd.Two", ":busd.2", replace);
    assert_eq!(names_of(&registry, ":busd.1"), ["org.busd.One"]);
    assert_eq!(
        names_of(&registry, ":busd.2"),
        ["org.busd.One", "org.busd.Two"]
    );
}

/// A name that its owner releases goes from the names of the owner, and stays one of the peer
/// that it goes to from the queue; a peer that leaves the queue loses it too.
#[test]
fn names_of_peers_after_a_name_is_released() {
    let mut registry = NameRegistry::default();
    let flags = RequestNameFlags::empty();
    request(&mut registry, "org.busd.One", ":busd.1", flags);
    request(&mut registry, "org.busd.Two", ":busd.1", flags);
    request(&mut registry, "org.busd.One", ":busd.2", flags);
    request(&mut registry, "org.busd.One", ":busd.3", flags);

    release(&mut registry, "org.busd.One", ":busd.1");
    assert_eq!(names_of(&registry, ":busd.1"), ["org.busd.Two"]);
    assert_eq!(names_of(&registry, ":busd.2"), ["org.busd.One"]);
    release(&mut registry, "org.busd.One", ":busd.3");
    assert!(registry.names_of(":busd.3").is_empty());

    release(&mut registry, "org.busd.Two", ":busd.1");
    assert!(registry.names_of(":busd.1").is_empty());
    let changes = registry.release_all(UniqueName::try_from(":busd.2").unwrap());
    assert_eq!(changes.len(), 1);
    assert!(registry.names_of(":busd.2").is_empty());
}

/// A peer that queued for a name and then took it over has the name once, and no more once
/// it lets go of it.
#[test]
fn names_of_a_peer_that_took_over_a_name_it_queued_for() {
    let mut registry = NameRegistry::default();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;
    let first = replaceable | RequestNameFlags::DO_NOT_QUEUE;
    request(&mut registry, "org.busd.One", ":busd.1", first);
    request(&mut registry, "org.busd.One", ":busd.2", replaceable);
    request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(names_of(&registry, ":busd.2"), ["org.busd.One"]);

    release(&mut registry, "org.busd.One", ":busd.2");
    assert!(registry.names_of(":busd.2").is_empty());
}

/// The names that another instance of the bus hands over are names of their owners and of the
/// peers that queue for them.
#[test]
fn names_of_peers_after_names_are_inserted() {
    let mut registry = NameRegistry::default();
    let owners = [":busd.1", ":busd.2", ":busd.3"].map(owner);
    registry.insert("org.busd.One".try_into().unwrap(), owners);
    registry.insert("org.busd.Two".try_into().unwrap(), [owner(":busd.2")]);
    // Nobody is left to have this one.
    let name = OwnedWellKnownName::try_from("org.busd.Three").unwrap();
    registry.insert(name.clone(), []);

    assert_eq!(registry.lookup(&name), None);
    assert_eq!(registry.all_names().len(), 2);
    assert_eq!(names_of(&registry, ":busd.1"), ["org.busd.One"]);
    assert_eq!(
        names_of(&registry, ":busd.2"),
        ["org.busd.One", "org.busd.Two"]
    );
    assert_eq!(names_of(&registry, ":busd.3"), ["org.busd.One"]);
}

/// A name that another instance of the bus hands over takes up no room for a queue if nobody queues
/// for it.
#[test]
fn inserted_name_without_a_queue() {
    let mut registry = NameRegistry::default();
    let owners = Vec::from([owner(":busd.1")]);
    registry.insert("org.busd.One".try_into().unwrap(), owners);

    let queue = &registry.names["org.busd.One"].waiting_list;
    assert_eq!(queue.capacity(), 0);
}

/// The bus has its own name, which nothing that the registry is asked to do takes from it.
#[test]
fn names_of_the_bus() {
    let mut registry = NameRegistry::default();
    assert_eq!(names_of(&registry, fdo::BUS_NAME), [fdo::BUS_NAME]);

    let flags = RequestNameFlags::empty();
    request(&mut registry, "org.busd.One", fdo::BUS_NAME, flags);
    assert_eq!(names_of(&registry, fdo::BUS_NAME), [fdo::BUS_NAME]);
    release(&mut registry, "org.busd.One", fdo::BUS_NAME);
    registry.insert("org.busd.Two".try_into().unwrap(), [owner(fdo::BUS_NAME)]);
    release(&mut registry, "org.busd.Two", fdo::BUS_NAME);
    assert_eq!(names_of(&registry, fdo::BUS_NAME), [fdo::BUS_NAME]);
}

/// The bus keeps each name that a client owns or queues for, for the user of the client. Beyond the
/// maximum of the user, a request fails and changes nothing.
#[test]
fn names_of_a_user() {
    let mut registry = NameRegistry::default();
    let user = Users::new(Resources {
        num_objects: 2,
        ..Resources::MAX_PER_USER
    })
    .user(1);
    let request = |registry: &mut NameRegistry, name, owner, flags| {
        let result = request_for(&user, registry, name, owner, flags);

        match result {
            Ok((reply, _)) => Some(reply),
            Err(Error::LimitsExceeded(_)) => None,
            Err(e) => panic!("{e}"),
        }
    };
    let flags = RequestNameFlags::empty();
    let replaceable = RequestNameFlags::ALLOW_REPLACEMENT;
    let replace = RequestNameFlags::REPLACE_EXISTING;

    let reply = request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    assert_eq!(reply, Some(RequestNameReply::PrimaryOwner));
    let reply = request(&mut registry, "org.busd.One", ":busd.2", flags);
    assert_eq!(reply, Some(RequestNameReply::InQueue));
    // A name without an owner, a queue, and a name to take over.
    for (name, owner, flags) in [
        ("org.busd.Two", ":busd.2", flags),
        ("org.busd.One", ":busd.3", flags),
        ("org.busd.One", ":busd.3", replace),
    ] {
        assert_eq!(request(&mut registry, name, owner, flags), None);
    }

    // Neither of these has the bus keep more: the two clients swap their places.
    let reply = request(&mut registry, "org.busd.One", ":busd.1", replaceable);
    assert_eq!(reply, Some(RequestNameReply::AlreadyOwner));
    let reply = request(&mut registry, "org.busd.One", ":busd.2", replace);
    assert_eq!(reply, Some(RequestNameReply::PrimaryOwner));
    assert_eq!(queue(&registry, "org.busd.One"), [":busd.1"]);
    assert_eq!(registry.all_names().len(), 1);

    // A client that leaves a queue makes room for another name, and so does the release of a name.
    let unqueued = RequestNameFlags::DO_NOT_QUEUE;
    let reply = request(&mut registry, "org.busd.One", ":busd.1", unqueued);
    assert_eq!(reply, Some(RequestNameReply::Exists));
    let reply = request(&mut registry, "org.busd.Two", ":busd.1", flags);
    assert_eq!(reply, Some(RequestNameReply::PrimaryOwner));
    assert_eq!(
        request(&mut registry, "org.busd.Three", ":busd.1", flags),
        None
    );
    release(&mut registry, "org.busd.Two", ":busd.1");
    let reply = request(&mut registry, "org.busd.Three", ":busd.1", flags);
    assert_eq!(reply, Some(RequestNameReply::PrimaryOwner));
}

/// The names of `peer` in `registry`, sorted.
fn names_of<'r>(registry: &'r NameRegistry, peer: &str) -> Vec<&'r str> {
    let mut names: Vec<_> = registry
        .names_of(peer)
        .iter()
        .map(|name| name.as_str())
        .collect();
    names.sort_unstable();

    names
}

/// Release `name` for `owner`.
fn release(registry: &mut NameRegistry, name: &str, owner: &str) -> ReleaseNameReply {
    let (reply, _) = registry.release_name(
        name.try_into().unwrap(),
        UniqueName::try_from(owner).unwrap(),
    );

    reply
}

/// The unique names of the peers that queue for `name` in `registry`, in order.
fn queue<'r>(registry: &'r NameRegistry, name: &str) -> Vec<&'r str> {
    registry
        .waiting_list(name.try_into().unwrap())
        .unwrap()
        .map(|waiting| waiting.unique_name().as_str())
        .collect()
}

/// Request `name` for `owner`.
fn request(
    registry: &mut NameRegistry,
    name: &str,
    owner: &str,
    flags: RequestNameFlags,
) -> (RequestNameReply, Option<NameOwnerChanged>) {
    let user = Users::new(Resources::MAX_PER_USER).user(1);

    request_for(&user, registry, name, owner, flags).unwrap()
}

/// Request `name` for `owner`, a client of `user`.
fn request_for(
    user: &User,
    registry: &mut NameRegistry,
    name: &str,
    owner: &str,
    flags: RequestNameFlags,
) -> Result<(RequestNameReply, Option<NameOwnerChanged>)> {
    registry.request_name(
        name.try_into().unwrap(),
        UniqueName::try_from(owner).unwrap(),
        flags,
        user,
    )
}

/// The client `name` as one that owns or queues for a name.
fn owner(name: &str) -> NameOwner {
    let user = Users::new(Resources::MAX_PER_USER).user(1);

    NameOwner::new(name.try_into().unwrap(), RequestNameFlags::empty(), &user).unwrap()
}
