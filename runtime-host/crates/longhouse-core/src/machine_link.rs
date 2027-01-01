//! Whether a machine is there: the one rule every surface reads.
//!
//! A machine holds one connection to the Runtime Host, and that connection is
//! the only evidence of reachability. Open is online. Down is "reconnecting"
//! for `LINK_GRACE_SECONDS`, then offline. Nothing here looks at how old a
//! report is: on 2026-12-31 a laptop's status uploads timed out behind a backup
//! and a host restart took 74 s to reconnect from, and both read as "Machine
//! offline" over a turn that never stopped.
//!
//! catalogd keeps one row per machine (`machine_presence`), written when the
//! connection opens, when it closes and when the host starts.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value};

/// How long a dropped connection may take to come back before the machine is
/// offline and its work may move elsewhere. The slowest reconnect measured
/// after a host restart was 74 s (five 10 s hello timeouts on a congested
/// uplink, 2026-12-31).
pub const LINK_GRACE_SECONDS: i64 = 120;

pub const ONLINE: &str = "online";
pub const RECONNECTING: &str = "reconnecting";
pub const OFFLINE: &str = "offline";
pub const UNKNOWN: &str = "unknown";

/// The last time the machine was gone past the grace. What was seen before it
/// needs a fresh report. Kept through later short drops: a blip after a long
/// outage must not bring back claims the outage ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outage {
    /// When the grace ran out.
    pub lapsed_at: DateTime<Utc>,
    /// When the machine came back.
    pub ended_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MachineLink {
    pub state: &'static str,
    /// When the connection last opened or closed.
    pub changed_at: Option<DateTime<Utc>>,
    pub outage: Option<Outage>,
}

impl MachineLink {
    pub const NEVER_SEEN: Self = Self {
        state: UNKNOWN,
        changed_at: None,
        outage: None,
    };

    pub fn new(connected: bool, changed_at: DateTime<Utc>, now: DateTime<Utc>) -> Self {
        let state = if connected {
            ONLINE
        } else if now < changed_at + Duration::seconds(LINK_GRACE_SECONDS) {
            RECONNECTING
        } else {
            OFFLINE
        };
        Self {
            state,
            changed_at: Some(changed_at),
            outage: None,
        }
    }

    /// Reads the `machine_link` fact catalogd puts on a session or a machine.
    pub fn from_fact(fact: Option<&Map<String, Value>>, now: DateTime<Utc>) -> Self {
        let time = |key: &str| {
            fact?
                .get(key)?
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc))
        };
        let connected = fact.and_then(|f| f.get("connected")?.as_bool());
        let (Some(connected), Some(changed_at)) = (connected, time("changed_at")) else {
            return Self::NEVER_SEEN;
        };
        let seconds = fact.and_then(|f| f.get("outage_seconds")?.as_i64());
        let outage = time("outage_ended_at")
            .zip(seconds.filter(|s| *s >= LINK_GRACE_SECONDS))
            .map(|(ended_at, seconds)| Outage {
                lapsed_at: ended_at - Duration::seconds(seconds - LINK_GRACE_SECONDS),
                ended_at,
            });
        Self {
            outage,
            ..Self::new(connected, changed_at, now)
        }
    }

    /// When a machine that is not connected becomes, or became, offline.
    pub fn offline_at(&self) -> Option<DateTime<Utc>> {
        self.changed_at
            .filter(|_| matches!(self.state, RECONNECTING | OFFLINE))
            .map(|at| at + Duration::seconds(LINK_GRACE_SECONDS))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_dropped_connection_reconnects_for_the_grace_then_is_offline() {
        let dropped = at("2026-12-31T23:10:53Z");
        let state = |now: &str| MachineLink::new(false, dropped, at(now)).state;
        assert_eq!(state("2026-12-31T23:10:53Z"), RECONNECTING);
        // The incident: 74 seconds to come back.
        assert_eq!(state("2026-12-31T23:12:07Z"), RECONNECTING);
        assert_eq!(state("2026-12-31T23:12:52Z"), RECONNECTING);
        assert_eq!(state("2026-12-31T23:12:53Z"), OFFLINE);
    }

    #[test]
    fn an_open_connection_is_online_however_long_ago_it_opened() {
        let link = MachineLink::new(true, at("2026-12-01T00:00:00Z"), at("2026-12-31T00:00:00Z"));
        assert_eq!(link.state, ONLINE);
        assert_eq!(link.offline_at(), None);
    }

    #[test]
    fn only_an_outage_past_the_grace_lapses_earlier_evidence() {
        let now = at("2026-12-31T12:30:00Z");
        let read = |seconds: i64| {
            let fact = json!({"connected": true, "changed_at": "2026-12-31T12:20:00+00:00",
                "outage_ended_at": "2026-12-31T12:10:00+00:00", "outage_seconds": seconds});
            MachineLink::from_fact(fact.as_object(), now).outage
        };
        assert_eq!(read(119), None);
        assert_eq!(
            read(600),
            Some(Outage {
                lapsed_at: at("2026-12-31T12:02:00Z"),
                ended_at: at("2026-12-31T12:10:00Z"),
            })
        );
    }

    #[test]
    fn a_missing_or_damaged_fact_is_unknown_never_offline() {
        let now = at("2026-12-31T12:30:00Z");
        for fact in [
            json!({}),
            json!({"connected": false}),
            json!({"connected": true, "changed_at": "x"}),
        ] {
            assert_eq!(
                MachineLink::from_fact(fact.as_object(), now),
                MachineLink::NEVER_SEEN
            );
        }
        assert_eq!(MachineLink::from_fact(None, now), MachineLink::NEVER_SEEN);
    }
}
