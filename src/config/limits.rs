use crate::user::Resources;

/// The limits of the configuration, its `<limit>` elements, that the bus goes by.
///
/// As in dbus-broker, they limit how much the bus keeps for each user, rather than for each
/// connection. [`Limits::max_per_user`] multiplies each of the others by
/// [`Limits::max_connections_per_user`]. A user can have more connections than that, and each of
/// them can take up all that there is for the user. Without a `<limit>` for it, each limit is what
/// it is in dbus-broker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The number of connections that the maximum of a user is calculated from.
    pub max_connections_per_user: u64,
    /// The number of match rules per connection that the maximum of a user is calculated from.
    pub max_match_rules_per_connection: u64,
    /// The number of bytes per connection that the maximum of a user is calculated from.
    pub max_outgoing_bytes: u64,
    /// The number of file descriptors per connection that the maximum of a user is calculated
    /// from.
    pub max_outgoing_unix_fds: u64,
}

impl Limits {
    /// Set `limit` to `value`.
    pub(super) fn set(&mut self, limit: Limit, value: u64) {
        let limit = match limit {
            Limit::MaxConnectionsPerUser => &mut self.max_connections_per_user,
            Limit::MaxMatchRulesPerConnection => &mut self.max_match_rules_per_connection,
            Limit::MaxOutgoingBytes => &mut self.max_outgoing_bytes,
            Limit::MaxOutgoingUnixFds => &mut self.max_outgoing_unix_fds,
        };
        *limit = value;
    }

    /// How much the bus keeps for each user at most, if it can have `max_open_fds` file descriptors
    /// open.
    ///
    /// The quota of file descriptors is a quarter of those at most, whatever the limits.
    pub fn max_per_user(&self, max_open_fds: usize) -> Resources {
        let of_all_connections = |max: u64| {
            let max = max.saturating_mul(self.max_connections_per_user);

            usize::try_from(max).unwrap_or(usize::MAX)
        };

        Resources {
            num_bytes: of_all_connections(self.max_outgoing_bytes),
            num_fds: of_all_connections(self.max_outgoing_unix_fds).min(max_open_fds / 4),
            num_match_rules: of_all_connections(self.max_match_rules_per_connection),
            // No limit of the configuration is about these.
            ..Resources::MAX_PER_USER
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections_per_user: 64,
            max_match_rules_per_connection: 256,
            max_outgoing_bytes: 8 * 1024 * 1024,
            max_outgoing_unix_fds: 64,
        }
    }
}

/// The name of one of the [`Limits`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    MaxConnectionsPerUser,
    MaxMatchRulesPerConnection,
    MaxOutgoingBytes,
    MaxOutgoingUnixFds,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus without a configuration goes by the same maximum as one whose configuration sets no
    /// limits.
    #[test]
    fn default_maximum() {
        assert_eq!(
            Limits::default().max_per_user(usize::MAX),
            Resources::MAX_PER_USER
        );
    }

    /// The limits are for each of the connections that a user may have, and the maximum for all of
    /// them. The largest amount stands for a maximum that is larger still.
    #[test]
    fn maximum_of_all_connections() {
        let limits = Limits {
            max_connections_per_user: 10,
            max_match_rules_per_connection: 2,
            max_outgoing_bytes: u64::MAX / 2,
            max_outgoing_unix_fds: 3,
        };

        assert_eq!(
            limits.max_per_user(usize::MAX),
            Resources {
                num_bytes: usize::MAX,
                num_fds: 30,
                num_match_rules: 20,
                num_objects: Resources::MAX_PER_USER.num_objects,
            }
        );
    }

    /// The quota of file descriptors is a quarter of those that the bus can have open, at most.
    #[test]
    fn maximum_of_open_fds() {
        assert_eq!(
            Limits::default().max_per_user(4096),
            Resources {
                num_fds: 1024,
                ..Resources::MAX_PER_USER
            }
        );
    }
}
