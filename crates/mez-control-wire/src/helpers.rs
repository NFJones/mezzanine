//! Shared bounded JSON escaping and timestamp helpers.

/// Escapes a string for embedding in a JSON string literal.
///
/// Control characters beyond the standard escapes become spaces, matching the
/// retained control endpoint encoding byte-for-byte.
pub(crate) fn json_escape(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            ch if ch.is_control() => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Encodes one optional string as a JSON string or null literal.
pub(crate) fn optional_string_json(value: Option<&str>) -> String {
    value
        .map(|value| format!("\"{}\"", json_escape(value)))
        .unwrap_or_else(|| "null".to_string())
}

/// Converts whole Unix seconds into an RFC 3339 UTC timestamp at second precision.
pub(crate) fn unix_seconds_to_rfc3339(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = seconds % 86_400;
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Converts days since the Unix epoch into a proleptic Gregorian date.
pub(crate) fn civil_from_days(days_since_unix_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_unix_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escape_preserves_standard_escapes_and_drops_controls() {
        assert_eq!(json_escape("a\"b\\c\nd\te"), "a\\\"b\\\\c\\nd\\te");
        assert_eq!(json_escape("a\u{7}b"), "a b");
        assert_eq!(json_escape("kept unicode: é"), "kept unicode: é");
    }

    #[test]
    fn optional_string_json_emits_null_for_absent_values() {
        assert_eq!(optional_string_json(Some("$1")), "\"$1\"");
        assert_eq!(optional_string_json(None), "null");
    }

    #[test]
    fn unix_seconds_render_rfc3339_at_second_precision() {
        assert_eq!(unix_seconds_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_seconds_to_rfc3339(951_782_352), "2000-02-28T23:59:12Z");
        assert_eq!(
            unix_seconds_to_rfc3339(1_760_000_000),
            "2025-10-09T08:53:20Z"
        );
    }
}
