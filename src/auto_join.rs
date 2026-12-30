//! Auto-join: accept invites from allowlisted users and join the rooms inside
//! opted-in spaces.
//!
//! Off unless configured. `MATRIX_AUTO_JOIN_INVITERS` lists who may pull this
//! account into a room (`@user:server` or `@*:server`, as for the channel);
//! direct-message invites are never accepted. `MATRIX_AUTO_JOIN_SPACES` lists
//! the spaces whose rooms it joins. With neither set, `auto_join` refuses to
//! run. `MATRIX_AUTO_JOIN` runs it in the background on an interval.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use matrix_sdk::ruma::{api::error::ErrorKind, OwnedRoomId, RoomId};
use serde::Serialize;
use tokio::task::JoinHandle;

use crate::{matrix::MatrixManager, watch::SenderAllowlist};

/// Background interval for `MATRIX_AUTO_JOIN=true`.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);
/// Shortest background interval; lower values are raised to this.
const MIN_INTERVAL: Duration = Duration::from_secs(30);
/// Longest wait after repeated rate limiting.
const MAX_BACKOFF: Duration = Duration::from_secs(600);
/// Most rooms one run joins; the rest wait for the next run.
pub const MAX_JOINS_PER_RUN: usize = 10;
/// Most `/hierarchy` pages fetched for one space.
pub const MAX_HIERARCHY_PAGES: usize = 5;

pub const NOT_CONFIGURED: &str = "auto-join is off: set MATRIX_AUTO_JOIN_INVITERS (users allowed \
    to invite this account, @user:server or @*:server) and/or MATRIX_AUTO_JOIN_SPACES (room ids \
    of spaces whose rooms to join)";

#[derive(Debug, Clone)]
pub struct AutoJoinConfig {
    pub inviters: SenderAllowlist,
    pub spaces: Vec<OwnedRoomId>,
}

impl AutoJoinConfig {
    /// Parse the two comma-separated lists. Fails when both are empty.
    pub fn parse(inviters: &str, spaces: &str) -> Result<Self, String> {
        let inviters = SenderAllowlist::parse(inviters)?;
        let spaces = spaces
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| RoomId::parse(s).map_err(|e| format!("invalid space id '{s}': {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        if inviters.is_empty() && spaces.is_empty() {
            return Err(NOT_CONFIGURED.to_string());
        }
        Ok(Self { inviters, spaces })
    }

    /// Accept an invite only from an allowlisted user, and never a DM.
    pub fn accepts_invite(&self, inviter: &str, is_direct: bool) -> bool {
        !is_direct && self.inviters.allows(inviter)
    }
}

/// Auto-join settings plus the rooms that failed to join, which later runs
/// skip instead of retrying.
pub struct AutoJoin {
    pub config: AutoJoinConfig,
    failed: StdMutex<HashSet<OwnedRoomId>>,
}

impl AutoJoin {
    /// `None` when unconfigured, or when the lists don't parse (logged).
    pub fn from_env() -> Option<Self> {
        let inviters = std::env::var("MATRIX_AUTO_JOIN_INVITERS").unwrap_or_default();
        let spaces = std::env::var("MATRIX_AUTO_JOIN_SPACES").unwrap_or_default();
        if inviters.trim().is_empty() && spaces.trim().is_empty() {
            return None;
        }
        match AutoJoinConfig::parse(&inviters, &spaces) {
            Ok(config) => Some(Self {
                config,
                failed: StdMutex::default(),
            }),
            Err(e) => {
                tracing::error!("auto-join stays off: {e}");
                None
            }
        }
    }

    pub fn has_failed(&self, room_id: &RoomId) -> bool {
        self.failed.lock().expect("poisoned").contains(room_id)
    }

    /// Add one join attempt to `report`. Rate limiting stops the run and is
    /// not remembered as a failure; other errors are.
    pub fn record(
        &self,
        report: &mut AutoJoinReport,
        room_id: &RoomId,
        result: Result<(), matrix_sdk::Error>,
    ) {
        match result {
            Ok(()) => report.joined.push(room_id.to_string()),
            Err(e) if matches!(e.client_api_error_kind(), Some(ErrorKind::LimitExceeded(_))) => {
                report.rate_limited = true;
            }
            Err(e) => {
                self.failed
                    .lock()
                    .expect("poisoned")
                    .insert(room_id.to_owned());
                report.failed.push(FailedJoin {
                    room_id: room_id.to_string(),
                    error: e.to_string(),
                });
            }
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct AutoJoinReport {
    pub joined: Vec<String>,
    pub failed: Vec<FailedJoin>,
    /// The server rate-limited us; the run stopped early.
    pub rate_limited: bool,
}

#[derive(Debug, Serialize)]
pub struct FailedJoin {
    pub room_id: String,
    pub error: String,
}

impl AutoJoinReport {
    /// Whether this run should stop joining.
    pub fn done(&self) -> bool {
        self.rate_limited || self.joined.len() >= MAX_JOINS_PER_RUN
    }
}

/// Parse `MATRIX_AUTO_JOIN`: "true"/"1" means every 60 seconds, a number
/// sets the interval in seconds (at least 30).
fn parse_interval(raw: &str) -> Result<Option<Duration>, String> {
    let secs = match raw.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "no" | "off" => return Ok(None),
        "1" | "true" | "yes" | "on" => return Ok(Some(DEFAULT_INTERVAL)),
        other => other
            .parse::<u64>()
            .map_err(|_| format!("expected true or a number of seconds, got '{other}'"))?,
    };
    Ok(Some(Duration::from_secs(secs).max(MIN_INTERVAL)))
}

/// The background interval from `MATRIX_AUTO_JOIN`, if it is on.
pub fn interval_from_env() -> Option<Duration> {
    let raw = std::env::var("MATRIX_AUTO_JOIN").ok()?;
    parse_interval(&raw).unwrap_or_else(|e| {
        tracing::error!("MATRIX_AUTO_JOIN: {e}; background auto-join stays off");
        None
    })
}

/// Run auto-join every `interval`. When the keyword watcher is running, its
/// sync keeps room state current, so runs don't sync on their own.
pub fn spawn(
    manager: Arc<MatrixManager>,
    interval: Duration,
    watcher_syncs: bool,
) -> Option<JoinHandle<()>> {
    if !manager.auto_join_configured() {
        tracing::error!("MATRIX_AUTO_JOIN is set but {NOT_CONFIGURED}");
        return None;
    }
    tracing::info!("auto-join enabled, every {}s", interval.as_secs());
    Some(tokio::spawn(async move {
        let mut wait = interval;
        loop {
            match manager.auto_join(!watcher_syncs).await {
                Ok(report) => {
                    if !report.joined.is_empty() || !report.failed.is_empty() {
                        tracing::info!(joined = ?report.joined, failed = report.failed.len(), "auto-join");
                    }
                    wait = if report.rate_limited {
                        tracing::warn!("auto-join rate limited; backing off");
                        (wait * 2).min(MAX_BACKOFF)
                    } else {
                        interval
                    };
                }
                // Not logged in yet, or the server is briefly unreachable.
                Err(e) => tracing::debug!("auto-join skipped: {e:#}"),
            }
            tokio::time::sleep(wait).await;
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_parsing() {
        assert_eq!(parse_interval("").unwrap(), None);
        assert_eq!(parse_interval("off").unwrap(), None);
        assert_eq!(parse_interval("0").unwrap(), None);
        assert_eq!(parse_interval("true").unwrap(), Some(DEFAULT_INTERVAL));
        assert_eq!(parse_interval(" 1 ").unwrap(), Some(DEFAULT_INTERVAL));
        assert_eq!(
            parse_interval("120").unwrap(),
            Some(Duration::from_secs(120))
        );
        // Raised to the minimum.
        assert_eq!(parse_interval("5").unwrap(), Some(MIN_INTERVAL));
        assert!(parse_interval("soon").is_err());
        assert!(parse_interval("-3").is_err());
    }

    #[test]
    fn config_needs_a_list() {
        assert!(AutoJoinConfig::parse("", "").is_err());
        assert!(AutoJoinConfig::parse(" , ", "").is_err());
        assert!(AutoJoinConfig::parse("alice", "").is_err());
        assert!(AutoJoinConfig::parse("", "not-a-room").is_err());
        let spaces_only = AutoJoinConfig::parse("", "!space:example.org").unwrap();
        assert_eq!(spaces_only.spaces.len(), 1);
        assert!(!spaces_only.accepts_invite("@alice:example.org", false));
    }

    #[test]
    fn invite_filter() {
        let config = AutoJoinConfig::parse("@alice:example.org, @*:trusted.org", "").unwrap();
        assert!(config.accepts_invite("@alice:example.org", false));
        assert!(config.accepts_invite("@bob:trusted.org", false));
        assert!(!config.accepts_invite("@mallory:example.org", false));
        assert!(!config.accepts_invite("@alice:evil.org", false));
        // DMs are left for a person, even from allowlisted users.
        assert!(!config.accepts_invite("@alice:example.org", true));
    }
}
