pub use protocol::managed_usage::{
    ManagedUsageReport, ManagedUsageRow, UsageResetCredit, UsageResetCredits, UsageResetOption,
};

/// Parse an ISO-8601 time into Unix milliseconds.
pub fn parse_iso_time_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .or_else(|_| chrono::DateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .ok()
        .map(|time| time.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_iso_time_ms_honors_timezone_offsets_and_fractional_seconds() {
        assert_eq!(parse_iso_time_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso_time_ms("1970-01-01T02:00:00.123+02:00"),
            Some(123)
        );
        assert_eq!(parse_iso_time_ms("1969-12-31T19:00:00-0500"), Some(0));
    }

    #[test]
    fn parse_iso_time_ms_rejects_invalid_dates_and_malformed_text() {
        for value in [
            "",
            "2026-02-30T00:00:00Z",
            "2026-01-01T25:00:00Z",
            "2026-01-01T00:00:00+99:99",
            "not a date",
            "🙂",
        ] {
            assert_eq!(parse_iso_time_ms(value), None, "{value}");
        }
    }
}
