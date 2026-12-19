# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 0.9.0 - 2026-12-19

### 💥 Breaking
- Take over only from an instance of the same version, as hand-overs only have to work between
  instances of the same version until 1.0: a restart under systemd from 0.8 into this release
  disconnects the clients.
- Stop looking up the groups of a client in the name service (NSS) on Linux before 4.13 and on
  Android, where its socket doesn't tell them. As on macOS and the BSDs, such a client has no
  groups: no `group` policy applies to it, and no connect rule that names a group matches it,
  `<deny>` rules included. GetConnectionCredentials leaves UnixGroupIDs out. #494

### 👷 CI
- Lint the tests and the build for macOS.

### ♻️ Changed
- Raise the limit of open file descriptors through zoter on Linux.
- Poll for the hang-up of a client through libc.
- Make the listener's system calls through zocket and libc.
- Ask libc for the IDs of the user and group of the process.
- Share the helpers of the tests that run at the limit of open FDs.
- Pass file descriptors through zocket.
- Turn connection::handshake::authenticate into Reader::authenticate.
- Turn policy::outranked into Rank::outranked_by.
- Turn policy::add_rule into RuleSet::add_rule.
- Move the binary's policy_of into the library, as Policy::of.
- Turn the binary's read_config into Args::read_config.
- Turn bus::listener::probe into Probe::of.
- Turn peers::outbox::with_recipient into a method of Recipient.
- Turn peers::handover::paused into Routing::all_paused.
- Build busd on zbus's core features, without its connections.
- Borrow the routing of the bus from a RefCell, not a lock.
- Keep the state of the bus in Rc and RefCell, not Arc and locks.
- Run the bus on a LocalRuntime, on the thread that drives it.
- Serve the clients on the bus's own I/O, not on zbus's connections.
- Add the records of the clients' connections for their hand-over.
- Add the bus's own reads, writes and handshake of its clients.
- Look up the credentials of each client once, from its socket.
- Add the sender field of the clients' messages without with_sender.
- Check the bodies of the clients' messages in the bus, not in zbus.
- Answer the calls to the bus without a connection of its own.
- Move the reload's closure to its thread and back, not an Arc.

### 📦 Dependencies
- Update criterion to v6.2.0 (#526).
- Update zbus to 6.7.0, which decodes percent escapes in addresses: in an address that busd is given
  to listen on, through `--address` or a `<listen>` element of its configuration, `%20` now stands
  for a space, and a `%` has to be written `%25`.
- Update zoter to 0.3.0.
- Update tracing-subscriber to v0.3.24 (#522).
- Update tracing to v0.1.45 (#521).
- Update zruntime to drop socket2.
- Replace rustix with zocket 0.2.1, a new dependency, and libc. #506
- Update rand to v0.10.5 (#505).
- Update serde to v1.0.230 (#504).
- Update serde_json to v1.0.157 (#501).
- Update clap to v4.6.10 (#496).
- Update anyhow to v1.0.105 (#491).

### 📝 Documentation
- Say in CONTRIBUTING.md that an AI agent reviews pull requests.
- Spell out the commit message guidelines in CONTRIBUTING.md.

### 🐛 Fixed
- Escape the paths of the sockets that build-pgo.sh trains busd on.
- Keep the runtime directory's path as it is in the default address.
- Fail the message whose file descriptors the kernel dropped.
- Receive the file descriptors of the clients close-on-exec.

### ⚡️ Performance
- Parse a message's header once while file descriptors wait for it.

### 🔒️ Security
- Don't deserialize the value of a Properties.Set call to the bus.

### ✅ Testing
- Build the tests' and benchmarks' socket addresses from their paths.
- Test that busd listens in a runtime directory with a `%` in its path.
- Make the system calls of the benchmarks through zocket and libc.
- Make the other system calls of the tests through libc and std.
- Pass file descriptors in the tests through zocket.
- Fold testing::connect_as into TestBus::connect_as.
- Build the helpers of the tests only with a testing feature.
- Skip the replies to earlier calls in the streams of the tests.

## 0.8.0 - 2026-11-20

### 💥 Breaking
- Need a socket unit and a file descriptor store under `Type=notify`.

### ♻️ Changed
- Listen on the first socket that systemd passes and ignore the rest.
- Hand the bus's own connection over rather than flush it.
- Set up logging in main rather than in run.
- Move the hand-over benchmark setup to benches/bus/handover.rs.
- Move the pairs self-test and statistics into their own files.
- Split Peers::forward into a Router with one method per step.
- Narrow the visibility of the fields of Routing, Facts and Handover.
- Add fdo::upgrade for the interfaces' weak reference to the peers.
- Send all name-owner signals from Peers::notify_name_changes.
- Add NameOwner::with_flags to build an owner from request flags.
- Make the NameRegistry methods and Peer::hello synchronous.
- Build NoReply errors with Message::error_for_serial.
- Add peer::Client for the state that Peer and Monitor share.
- Share the timeout handling of sends and flushes to a client.
- Extract bus::Listener for the socket that the bus listens on.
- Flatten Bus by removing bus::Inner.
- Make Peers a handle that holds its Arc.
- Move the bus's chore counters into a Chores handle.
- Move the hand-over state types to peers::handover.
- Add config::MessageMatch for what a rule says about a message.
- Convert the XML elements to config types in config::xml.
- Give config::Rule named fields.
- Split peers.rs into one module per responsibility.
- Move the larger unit tests into their own files.

### 📦 Dependencies
- Take zoter 0.2 and zbus 6.4 from crates.io.
- Take zruntime 0.2.4 from crates.io.
- Update the dependencies to their latest compatible releases.
- Update clap to v4.6.9 (#485).
- Update rand to v0.10.4 (#479).
- Drop unused `xdg-home` dep.

### 📝 Documentation
- Document peer::Monitor and Monitor::interested.
- Document the next_id and _self_conn fields of Bus.
- Better describe the project status.

### 🐛 Fixed
- Keep serving existing clients when accepting a connection fails. #477

### ⚙️ Other
- 💬 Name the process ID in the GetConnectionUnixProcessID error.

### ⚡️ Performance
- Release a leaving peer's names without scanning every name.

### ✅ Testing
- Use busd::testing in the tests.
- Add busd::testing with the helpers that the tests share.
- Pin the encoding of the hand-over state with a test.

## 0.7.0 - 2026-11-13

### ✨ Added
- Serve the org.freedesktop.DBus.Debug.Stats interface. #453
- Hand over to the next instance of busd through systemd's fdstore, under socket activation.
- Hand the bus over to its next instance.
- Tell systemd once the bus is ready.
- Listen on the socket of systemd's socket activation.
- Create a bus on a socket that listens already.

### ♻️ Changed
- Tell in peer::Stream which messages get their sender disconnected.
- Pass what the task that serves a peer keeps of it in one struct.
- Add a peer, and the bus itself, through one method.
- Create the bus on its listener in a method of its own.
- Put the public methods of Bus above its private helpers.

### 📦 Dependencies
- Update zbus to 6.3.0.
- Update zruntime to v0.2.3 (#474).
- Add zoter 0.1, for the hand-over through systemd's fdstore.

### 📝 Documentation
- Document the policies of the configuration.
- Document how busd restarts through the fd store of systemd.
- Say that the library is internal to busd. #440
- Say in the README how busd runs under systemd.
- Say what busd takes the net feature of rustix for.
- Say that zbus keeps the credentials of each client.
- Say in the README that busd is meant to serve as a system bus too.

### 🐛 Fixed
- Queue the owner that a name is taken over from.
- Notify new name owners when a peer becomes a monitor.
- Keep a peer in the queue of a name at most once.
- List the Monitoring interface in the `Interfaces` property. #452
- Color the logs only on a terminal.
- Raise the soft limit of open file descriptors to the hard one.
- Replace a socket file that no one listens on anymore.
- Answer a call that its callee can't take, for its fds, with an error.
- Pass the messages that go nowhere else on to the monitors.
- Answer a call to a name that no peer has with an error. #393
- Wait 10 s rather than 100 ms for a client to take a message.

### ⚙️ Other
- 🛂 Read the policy again on ReloadConfig.
- 🛂 Enforce the policy of the configuration, but not its deprecated at_console policies. #79
- 🛂 Keep the names that each peer owns or queues for.
- 🛂 Add the policy that the bus is to enforce.
- 🛂 Keep the policies and rules of the configuration that were dropped.
- 📈 Count the connections, match rules and names of the bus.
- 🚨 Fix the warnings of the documentation build.
- 🛂 Let only privileged peers become monitors. #449
- 🦺 Ignore an `<include>` of a file that is being read already. #195
- 🔊 Log info, warnings and errors by default.
- 🧵 Serve a monitor from the task that served its peer, on its stream.
- 🧵 Clean up after a peer that becomes a monitor as it becomes one.
- 🧵 Answer the calls to the bus in the order that they come in.
- 🚩 Ask rustix for its std feature, which busd relies on.

### ⚡️ Performance
- Look the owners of names up without cloning them.
- Add a script that builds busd with PGO. #200
- Look the peers up by hash rather than in a tree. #389
- Keep the peers, the monitors and the names behind one lock.
- Keep the outbox of a peer from one batch to the next. #390

### 🔥 Removed
- Ignore `<auth>`, `<allow_anonymous>` and non-unix `<listen>`.
- Drop the choice of authentication mechanism.
- Drop support for the TCP transport. #433

### 🔒️ Security
- Refuse the name of the bus itself in RequestName and ReleaseName. #450
- Disconnect a client that sends a message reserved for local use. #451
- Limit the objects that the bus keeps for each user. #394

### ✅ Testing
- Benchmark how the bus hands its clients over to its next instance.
- Check that a stalled handshake counts against the quota of its user.
- Check that the bus tells the credentials of a stalled client at once.
- Test that a message brings only the fds that its header declares.

## 0.6.1 - 2026-11-02

### 📝 Documentation
- Link to LICENSE-MIT from CONTRIBUTING.md. #414

### 🐛 Fixed
- Remove the socket file on SIGTERM too. #410
- Don't panic on an abstract UNIX socket address. #409

### ⚙️ Other
- 🔊 Log to stderr rather than stdout. #411
- 🚩 Enable the usage and the error context of clap. #412

## 0.6.0 - 2026-11-01

### 👷 CI
- Drop the tests on nightly Rust.
- Build the benchmarks in a container of Ubuntu 22.04.
- Build the benchmarks off the macro runner.
- Skip the benchmarks where they can't measure a change.
- Run the benchmarks on CodSpeed.
- Add a workflow to release with release-plz.
- Adopt shared commitlint config for `gimoji`.

### ♻️ Changed
- Make `tracing` an optional feature.
- Show changelog emojis on section headings only.
- Support skipping the changelog via a commit trailer.

### 📦 Dependencies
- Switch to zbus 6.2.1 & zruntime 0.2.2.
- Update rustix to v1.1.6 (#387).
- Use zruntime's Event instead of event-listener's.
- Drop the enumflags2 dependency.
- Bump the MSRV to 1.89.
- Update ntest to 0.10.0 (#354).
- Update rand to v0.10.3 (#353).
- Update quick-xml to 0.42.0 (#350).
- Update futures-util to v0.3.34 (#348).
- Update clap to v4.6.3 (#344).
- Update fastrand to v2.5.0 (#343).
- Update serde to v1.0.229 (#342).
- Update anyhow to v1.0.104 (#341).
- Update actions/checkout action to v7.
- Update tracing-subscriber to v0.3.23 (#312).

### 📝 Documentation
- Give numbers on how busd performs in the README.
- Add AGENTS.md pointing to CONTRIBUTING.md.
- Document top-down module ordering convention.

### 🐛 Fixed
- Go by the defaults if there's no session configuration.
- Listen in the directory for temporary files without a runtime dir.
- Name the socket that the bus fails to listen on.
- Disconnect clients that don't take a message within 100 ms.
- Don't abort matching a broadcast against a destination rule.
- Deliver signals sent to a well-known name to its owner.
- Don't abort on a broadcast signal to a monitor with rules.
- Use zbus Builder::build_message_stream to avoid dropping Hello.

### ⚙️ Other
- 🦺 Disconnect a client that sends a message with an invalid body. #385
- 👽️ Port to the zbus 6 API.
- 🚨 Fix clippy::useless_borrows_in_formatting.
- 🧵 Don't hold the peers lock during connection setup.
- 🤖 Custom regex for minor version bump.

### ⚡️ Performance
- Set the sender of a client's message without building it anew.
- Forward the messages of each peer in batches.
- Send a message to all of its recipients at once.
- Port from Tokio to zruntime.
- Filter logs with `Targets` instead of `EnvFilter`.

### 🔥 Removed
- Drop the console-subscriber feature.

### 🔒️ Security
- Deliver only the replies that answer a pending call. #386
- Disconnect clients that send messages with too many fds.
- Don't let match rules match messages sent to others.

### ✅ Testing
- Compare busd with other brokers, on the workloads of dbus-bench.
- Benchmark how the bus routes the traffic of its clients.
- Time the stalled subscribers' disconnections during the flood.
- Resolve a TCP port conflict between 2 tests.
- Fix loop condition in a test.
- Increase test timeouts from 15 to 30 seconds.

## 0.5.0 - 2026-01-13

### Added
- 👷 Drop Windows jobs from CI.
- ✨ Implement unix:dir and unix:tmpdir for `--address`.
- 👷 Suggest to copy the git hooks.

### Changed
- 🎨 A minor readability improvement.
- 🚚 Update Github org name.
- 🎨 Fix Cargo.toml formatting.
- ♻️ Extract `Rule` and `Policy` into their own files.
- 🔧 Support `--config`, `--session` (default), and `--system`.
- 🔧 Read XML file(s) into consumer-ready `Config`. #78
- ♻️ Extract `unix_addr()` out of `unix_stream()`.
- 🔧 Change the default address to listen upon.

### Dependencies
- ⬆️ Update quick-xml to 0.39.0 (#288).
- ⬆️ Update tokio to v1.49.0 (#287).
- ⬆️ Update clap to v4.5.54 (#286).
- ⬆️ Update rustix to v1.1.3 (#285).
- ⬆️ Update tracing to v0.1.44 (#284).
- ⬆️ Update ntest to v0.9.5 (#283).
- ⬆️ Update tracing-subscriber to v0.3.22 (#281).
- ⬆️ Update actions/checkout action to v6.
- ⬆️ Update console-subscriber to 0.5.0 (#273).
- ➖ Drop now redundant `nix` dep.
- ➕ Use `rustix` instead of `nix`.
- ⬆️  Update zbus to 5.13.1.
- ⬆️ Update enumflags2 to v0.7.12 (#232).
- ⬆️ Update nix to 0.30.0 (#225).
- ➕ Add the "quick-xml" crate.
- ⬆️ Update fastrand to v2.3.0 (#180).
- ➕ Add "fastrand" crate.
- ➖ Drop hex dependency.
- ➖ rand now a dev-dependency.

### Documentation
- 📝 Link to gimoji's web interface.
- 📝 Remove Windows support claim from the README.
- 📝 Sync with zbus' CONTRIBUTING.md.

### Fixed
- 🐛 Add previous `guid` to new `address`.
- 🐛 Expose the socket address clients can use.

### Other
- 🤖 Automate releasing with release-plz.
- 🚨 Make latest clippy happy.
- 🔊 Make errors and warnings a little bit more descriptive.
- 🚩 Drop `fs` feature of tokio.
- 🚩 Drop default-features of futures-util crate.
- 🚩 Drop uneeded clap default features.

### Performance
- ⚡️ More binary optimizations for release builds (#228).
- ⚡️ Drop docs generation in fdo interfaces.
- ⚡️ Trade compile-time for binary size reduction in release mode.

### Removed
- 🔥 Remove a useless conversion.
- 🔥 Drop support for Windows.

### Security
- 🔒️ Add comprehensive security policy. #147
