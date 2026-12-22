//! Wall-clock timestamps for the machine-facing contract.
//!
//! Internal persisted reconciler state may keep unix seconds; public DTOs,
//! events and audit records use [`Timestamp`], serialized as an RFC 3339 UTC
//! string (JSON Schema `format: date-time`).

use chrono::{DateTime, TimeZone, Utc};

/// RFC 3339 UTC timestamp used by every public DTO and event.
pub type Timestamp = DateTime<Utc>;

/// The current wall-clock time in UTC.
pub fn now() -> Timestamp {
    Utc::now()
}

/// Converts unix epoch seconds into a UTC timestamp.
pub fn from_unix_secs(secs: u64) -> Timestamp {
    let secs = i64::try_from(secs).unwrap_or(i64::MAX);
    Utc.timestamp_opt(secs, 0)
        .single()
        .unwrap_or(chrono::DateTime::<Utc>::UNIX_EPOCH)
}

/// Converts an optional unix epoch timestamp at the persistence boundary.
pub fn from_unix_secs_opt(secs: Option<u64>) -> Option<Timestamp> {
    secs.map(from_unix_secs)
}

/// Converts a timestamp back to whole unix seconds for internal state.
pub fn to_unix_secs(timestamp: Timestamp) -> u64 {
    u64::try_from(timestamp.timestamp()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_seconds_convert_to_rfc3339_utc() {
        let timestamp = from_unix_secs(1_700_000_000);
        assert_eq!(to_unix_secs(timestamp), 1_700_000_000);
        let json = serde_json::to_string(&timestamp).unwrap();
        assert!(json.starts_with("\"2023-11-14T22:13:20"), "got: {json}");
        assert!(json.ends_with("Z\""), "got: {json}");
    }

    #[test]
    fn optional_conversion_preserves_absence() {
        assert_eq!(from_unix_secs_opt(None), None);
        assert_eq!(from_unix_secs_opt(Some(0)), Some(from_unix_secs(0)));
    }

    #[test]
    fn now_is_after_the_epoch() {
        assert!(now().timestamp() > 0);
    }
}
