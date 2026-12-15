//! Vocabulary for workspace TTLs and scheduled commands: durations (`90s`,
//! `30m`, `2h`, `1d`, `1h30m`) and times of day (`HH:MM`). No clock access.

/// Shortest TTL or schedule interval.
pub const MIN_SECS: u64 = 60;
/// Longest (a year).
pub const MAX_SECS: u64 = 366 * 86_400;

/// `1d2h3m4s` style; a bare number is seconds.
pub fn parse_duration(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let bad = || format!("{s:?} is not a duration (examples: 90s, 30m, 2h, 1d, 1h30m)");
    if t.is_empty() {
        return Err(bad());
    }
    let (mut total, mut num, mut any) = (0u64, String::new(), false);
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
            continue;
        }
        let mult = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => return Err(bad()),
        };
        let n: u64 = num.parse().map_err(|_| bad())?;
        total = total.saturating_add(n.saturating_mul(mult));
        num.clear();
        any = true;
    }
    if !num.is_empty() {
        if any {
            return Err(bad());
        }
        total = num.parse().map_err(|_| bad())?;
    }
    Ok(total)
}

/// A duration inside `[MIN_SECS, MAX_SECS]`.
pub fn parse_span(s: &str) -> Result<u64, String> {
    let n = parse_duration(s)?;
    if !(MIN_SECS..=MAX_SECS).contains(&n) {
        return Err(format!("{s:?} is out of range: at least 1m and at most 366d"));
    }
    Ok(n)
}

/// `HH:MM` (24 h) → (hour, minute).
pub fn parse_hhmm(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("{s:?} is not a time of day (HH:MM, 24 h)");
    let (h, m) = s.split_once(':').ok_or_else(bad)?;
    let (h, m): (u32, u32) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
    if h > 23 || m > 59 || s.len() > 5 {
        return Err(bad());
    }
    Ok((h, m))
}

/// `1h30m`-style text of a number of seconds.
pub fn human(secs: u64) -> String {
    if secs == 0 {
        return "0s".into();
    }
    let (d, h, m, s) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60, secs % 60);
    [(d, "d"), (h, "h"), (m, "m"), (s, "s")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n}{u}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), 90);
        assert_eq!(parse_duration("1h30m").unwrap(), 5400);
        assert_eq!(parse_duration("2d").unwrap(), 172_800);
        assert_eq!(parse_duration("45").unwrap(), 45);
        for bad in ["", "m", "1x", "5m3", "-1h", "1.5h", "h1"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
        assert!(parse_span("30s").is_err());
        assert!(parse_span("400d").is_err());
        assert_eq!(parse_span("1m").unwrap(), 60);
    }

    #[test]
    fn times_and_text() {
        assert_eq!(parse_hhmm("03:05").unwrap(), (3, 5));
        assert_eq!(parse_hhmm("23:59").unwrap(), (23, 59));
        for bad in ["24:00", "9", "12:60", "a:b", "012:00"] {
            assert!(parse_hhmm(bad).is_err(), "{bad:?}");
        }
        assert_eq!(human(5400), "1h30m");
        assert_eq!(human(90_061), "1d1h1m1s");
    }
}
