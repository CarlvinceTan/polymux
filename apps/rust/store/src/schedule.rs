// Port of the store's schedule validation: robfig/cron standard parsing and
// Next, Go's RFC3339 reading and writing, IANA zone checks and watch checks.
use jiff::Timestamp;
use jiff::civil;
use jiff::tz::TimeZone;

// A schedule the store rejects; the handler answers 400 schedule.
pub(crate) struct Schedule;

pub(crate) fn valid_zone(name: &str) -> bool {
    if matches!(name, "Local" | "UTC") {
        return true;
    }
    // Go's LoadLocation looks up the zoneinfo path, so it resolves case
    // variants only where the filesystem is case-insensitive (macOS).
    // jiff resolves them everywhere, so pin the exact name elsewhere.
    TimeZone::get(name)
        .is_ok_and(|zone| cfg!(target_os = "macos") || zone.iana_name() == Some(name))
}

/// Port of Go's nextRoutineFire: keeps local wall-clock time across DST for whole-day intervals.
pub(crate) fn next_routine_fire(due: i64, interval: i64, timezone: Option<&str>, now: i64) -> i64 {
    let elapsed = due + ((now - due) / interval + 1) * interval;
    let Some(zone_name) = timezone else {
        return elapsed;
    };
    if interval % 86_400 != 0 {
        return elapsed;
    }
    let Some(zone) = zone_for(Some(zone_name)) else {
        return elapsed;
    };
    let days = interval / 86_400;
    let Ok(ts) = Timestamp::from_second(due) else {
        return elapsed;
    };
    let mut local = ts.to_zoned_datetime(zone.clone());
    if local.timestamp().as_second() > now {
        return local.timestamp().as_second();
    }
    let steps = (now - due) / interval;
    if steps > 1 {
        let base_days = days_from_civil(
            i64::from(local.year()),
            i64::from(local.month()),
            i64::from(local.day()),
        ) + steps * days;
        let (y, m, d) = civil_from_days(base_days);
        if let (Ok(y), Ok(m), Ok(d)) = (i16::try_from(y), i8::try_from(m), i8::try_from(d))
            && let Some(jumped) =
                go_date(&zone, y, m, d, local.hour(), local.minute(), local.second())
        {
            local = jumped;
        }
    }
    while local.timestamp().as_second() <= now {
        let base_days = days_from_civil(
            i64::from(local.year()),
            i64::from(local.month()),
            i64::from(local.day()),
        ) + days;
        let (y, m, d) = civil_from_days(base_days);
        let (Ok(y), Ok(m), Ok(d)) = (i16::try_from(y), i8::try_from(m), i8::try_from(d)) else {
            return elapsed;
        };
        let Some(next) = go_date(&zone, y, m, d, local.hour(), local.minute(), local.second())
        else {
            return elapsed;
        };
        local = next;
    }
    local.timestamp().as_second()
}

fn zone_for(name: Option<&str>) -> Option<TimeZone> {
    match name {
        // Go's time.LoadLocation maps "", "UTC" and "Local" without a lookup.
        None | Some("") | Some("UTC") => Some(TimeZone::UTC),
        Some("Local") => Some(TimeZone::system()),
        Some(name) => TimeZone::get(name).ok(),
    }
}

// rfc3339 formats a unix instant the way time.Time.UTC().Format(RFC3339) does.
pub(crate) fn rfc3339(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    let second = unix.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        month,
        day,
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

// parse_rfc3339 reads exactly the layout time.RFC3339 accepts, to the second.
pub(crate) fn parse_rfc3339(text: &str) -> Option<i64> {
    let digits = |bytes: &[u8], at: usize, count: usize| -> Option<i64> {
        let part = bytes.get(at..at + count)?;
        part.iter().all(u8::is_ascii_digit).then(|| {
            String::from_utf8_lossy(part)
                .parse::<i64>()
                .expect("checked digits")
        })
    };
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = digits(bytes, 0, 4)?;
    let month = digits(bytes, 5, 2)?;
    let day = digits(bytes, 8, 2)?;
    let hour = digits(bytes, 11, 2)?;
    let minute = digits(bytes, 14, 2)?;
    let second = digits(bytes, 17, 2)?;
    let mut rest = &text[19..];
    if rest.starts_with('.') {
        let fraction = rest[1..]
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len() - 1);
        if fraction == 0 {
            return None;
        }
        rest = &rest[1 + fraction..];
    }
    let offset = match rest.as_bytes().first() {
        Some(b'Z') if rest.len() == 1 => 0,
        Some(sign @ (b'+' | b'-')) if rest.len() == 6 && bytes_at(rest, 3) == b':' => {
            let zone_hour = digits(rest.as_bytes(), 1, 2)?;
            let zone_minute = digits(rest.as_bytes(), 4, 2)?;
            let value = zone_hour * 3600 + zone_minute * 60;
            if *sign == b'-' { -value } else { value }
        }
        _ => return None,
    };
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
        || offset.unsigned_abs() >= 24 * 3600
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn bytes_at(text: &str, at: usize) -> u8 {
    text.as_bytes().get(at).copied().unwrap_or_default()
}

// cron_next mirrors store.cronTime: the earliest Next across at most eight
// five-field expressions, evaluated on the routine's zone wall calendar.
pub(crate) fn cron_next(crons: &[String], zone: Option<&str>, after: i64) -> Result<i64, Schedule> {
    if crons.is_empty() || crons.len() > 8 {
        return Err(Schedule);
    }
    let zone = zone_for(zone).ok_or(Schedule)?;
    let mut next: Option<i64> = None;
    for expression in crons {
        if expression.len() > 128 || expression.split_whitespace().count() != 5 {
            return Err(Schedule);
        }
        let spec = parse_spec(expression).ok_or(Schedule)?;
        let at = spec.next(&zone, after).ok_or(Schedule)?;
        next = Some(next.map_or(at, |found| found.min(at)));
    }
    next.ok_or(Schedule)
}

struct Spec {
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    week: Field,
}

struct Field {
    values: u64,
    star: bool,
}

impl Field {
    fn holds(&self, value: u32) -> bool {
        self.values >> value & 1 == 1
    }
}

impl Spec {
    // next ports SpecSchedule.Next (robfig v3.0.1) step for step: an absolute
    // walk in the zone's wall calendar that rechecks fields whenever a lower
    // field wraps, within five years. Go's quirks are kept on purpose: gap
    // wall-times are skipped by the walk, fold wall-times can match twice,
    // and AddDate carries the day of month across unmatched months.
    fn next(&self, zone: &TimeZone, after: i64) -> Option<i64> {
        // Go starts at the next whole second strictly after the given time.
        let mut t = Timestamp::from_second(after + 1)
            .ok()?
            .to_zoned_datetime(zone.clone());
        let mut added = false;
        let limit = i64::from(t.year()) + 5;
        'wrap: loop {
            if i64::from(t.year()) > limit {
                return None;
            }
            while !self.month.holds(field(t.month())) {
                if !added {
                    added = true;
                    t = go_date(zone, t.year(), t.month(), 1, 0, 0, 0)?;
                }
                t = add_months(zone, &t)?;
                if t.month() == 1 {
                    continue 'wrap;
                }
            }
            while !self.day_holds(&t) {
                if !added {
                    added = true;
                    t = go_date(zone, t.year(), t.month(), t.day(), 0, 0, 0)?;
                }
                t = add_days(zone, &t)?;
                // Notice if the hour is no longer midnight due to DST.
                let hour = i64::from(t.hour());
                if hour != 0 {
                    let shift = if hour > 12 { 24 - hour } else { -hour };
                    t = shift_by(zone, &t, shift * 3600)?;
                }
                if t.day() == 1 {
                    continue 'wrap;
                }
            }
            while !self.hour.holds(field(t.hour())) {
                if !added {
                    added = true;
                    t = go_date(zone, t.year(), t.month(), t.day(), t.hour(), 0, 0)?;
                }
                t = shift_by(zone, &t, 3600)?;
                if t.hour() == 0 {
                    continue 'wrap;
                }
            }
            while !self.minute.holds(field(t.minute())) {
                if !added {
                    added = true;
                    t = truncate(zone, &t, 60)?;
                }
                t = shift_by(zone, &t, 60)?;
                if t.minute() == 0 {
                    continue 'wrap;
                }
            }
            // The standard parser always pins seconds to zero.
            while t.second() != 0 {
                if !added {
                    added = true;
                    t = truncate(zone, &t, 1)?;
                }
                t = shift_by(zone, &t, 1)?;
                if t.second() == 0 {
                    continue 'wrap;
                }
            }
            return Some(t.timestamp().as_second());
        }
    }

    // day_holds mirrors cron.dayMatches: two restricted fields match either.
    fn day_holds(&self, t: &jiff::ZonedDateTime) -> bool {
        let by_day = self.day.holds(field(t.day()));
        let by_week = self.week.holds(weekday(
            i64::from(t.year()),
            i64::from(t.month()),
            i64::from(t.day()),
        ));
        if self.day.star || self.week.star {
            by_day && by_week
        } else {
            by_day || by_week
        }
    }
}

// go_date ports time.Date in a zone. Go resolves an ambiguous wall time by
// keeping the offset that yields the earlier instant: a skipped gap minute
// lands just past the transition, a repeated fold minute takes its first
// occurrence (verified against Go with America/New_York transitions).
fn go_date(
    zone: &TimeZone,
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
) -> Option<jiff::ZonedDateTime> {
    let clock = civil::DateTime::new(year, month, day, hour, minute, second, 0).ok()?;
    let at = zone.to_ambiguous_timestamp(clock).earlier().ok()?;
    Some(at.to_zoned_datetime(zone.clone()))
}

fn field(value: i8) -> u32 {
    u32::try_from(value).expect("wall-clock field")
}

// shift_by adds absolute seconds, like time.Time.Add.
fn shift_by(zone: &TimeZone, t: &jiff::ZonedDateTime, seconds: i64) -> Option<jiff::ZonedDateTime> {
    Some(
        Timestamp::from_second(t.timestamp().as_second() + seconds)
            .ok()?
            .to_zoned_datetime(zone.clone()),
    )
}

// truncate mirrors time.Time.Truncate for whole-second multiples.
fn truncate(zone: &TimeZone, t: &jiff::ZonedDateTime, seconds: i64) -> Option<jiff::ZonedDateTime> {
    let at = t.timestamp().as_second().div_euclid(seconds) * seconds;
    Some(
        Timestamp::from_second(at)
            .ok()?
            .to_zoned_datetime(zone.clone()),
    )
}

// add_days ports AddDate(0, 0, 1): the next wall day at the same clock time.
fn add_days(zone: &TimeZone, t: &jiff::ZonedDateTime) -> Option<jiff::ZonedDateTime> {
    let (year, month, day) = next_day(
        i64::from(t.year()),
        i64::from(t.month()),
        i64::from(t.day()),
    );
    go_date(
        zone,
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
        t.hour(),
        t.minute(),
        t.second(),
    )
}

// add_months ports AddDate(0, 1, 0), normalizing day overflow the way Go's
// Date does: Jan 31 becomes Mar 3 rather than clamping to Feb 28.
fn add_months(zone: &TimeZone, t: &jiff::ZonedDateTime) -> Option<jiff::ZonedDateTime> {
    let mut year = i64::from(t.year());
    let mut month = i64::from(t.month()) + 1;
    if month > 12 {
        month -= 12;
        year += 1;
    }
    let mut day = i64::from(t.day());
    while day > days_in_month(year, month) {
        day -= days_in_month(year, month);
        month += 1;
        if month > 12 {
            month -= 12;
            year += 1;
        }
    }
    go_date(
        zone,
        i16::try_from(year).ok()?,
        i8::try_from(month).ok()?,
        i8::try_from(day).ok()?,
        t.hour(),
        t.minute(),
        t.second(),
    )
}

fn parse_spec(expression: &str) -> Option<Spec> {
    let fields: Vec<_> = expression.split_whitespace().collect();
    let [minute, hour, day, month, week] = <[&str; 5]>::try_from(fields).ok()?;
    Some(Spec {
        minute: parse_field(minute, 0, 59, &[])?,
        hour: parse_field(hour, 0, 23, &[])?,
        day: parse_field(day, 1, 31, &[])?,
        month: parse_field(month, 1, 12, &MONTHS)?,
        week: parse_field(week, 0, 6, &WEEKS)?,
    })
}

const MONTHS: [(&str, i64); 12] = [
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

const WEEKS: [(&str, i64); 7] = [
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

// parse_field mirrors cron.getField: a comma list of ranges; empty items are skipped.
fn parse_field(text: &str, min: i64, max: i64, names: &[(&str, i64)]) -> Option<Field> {
    let (mut values, mut star) = (0u64, false);
    for item in text.split(',').filter(|item| !item.is_empty()) {
        let range = parse_range(item, min, max, names)?;
        values |= range.0;
        star |= range.1;
    }
    Some(Field { values, star })
}

// parse_range mirrors cron.getRange, including "N/step" meaning "N-max/step"
// and the star bit surviving only when the step is one.
fn parse_range(expr: &str, min: i64, max: i64, names: &[(&str, i64)]) -> Option<(u64, bool)> {
    let parts: Vec<_> = expr.split('/').collect();
    if parts.len() > 2 {
        return None;
    }
    let ends: Vec<_> = parts[0].split('-').collect();
    if ends.len() > 2 {
        return None;
    }
    let single = ends.len() == 1;
    let (start, mut end, mut star) = if ends[0] == "*" || ends[0] == "?" {
        (min, max, true)
    } else {
        let start = parse_or_name(ends[0], names)?;
        let end = match ends.len() {
            1 => start,
            2 => parse_or_name(ends[1], names)?,
            _ => return None,
        };
        (start, end, false)
    };
    let mut step = 1;
    if parts.len() == 2 {
        step = parts[1]
            .parse::<i64>()
            .ok()
            .filter(|step| *step >= 0)
            .filter(|step| *step != 0)?;
        if single {
            end = max;
        }
        if step > 1 {
            star = false;
        }
    }
    if start < min || end > max || start > end {
        return None;
    }
    let mut values = 0u64;
    let mut value = start;
    while value <= end {
        values |= 1 << value;
        value += step;
    }
    Some((values, star))
}

fn parse_or_name(text: &str, names: &[(&str, i64)]) -> Option<i64> {
    let lowered = text.to_ascii_lowercase();
    names
        .iter()
        .find(|(name, _)| *name == lowered)
        .map(|(_, value)| *value)
        .or_else(|| text.parse::<i64>().ok().filter(|value| *value >= 0))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        _ => 28,
    }
}

fn next_day(year: i64, month: i64, day: i64) -> (i64, i64, i64) {
    if day < days_in_month(year, month) {
        return (year, month, day + 1);
    }
    if month < 12 {
        return (year, month + 1, 1);
    }
    (year + 1, 1, 1)
}

// weekday gives Go's time.Weekday number, Sunday first.
fn weekday(year: i64, month: i64, day: i64) -> u32 {
    const OFFSET: [i64; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let shifted = if month < 3 { year - 1 } else { year };
    ((shifted + shifted / 4 - shifted / 100 + shifted / 400 + OFFSET[(month - 1) as usize] + day)
        % 7) as u32
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = (if shifted >= 0 { shifted } else { shifted - 399 }) / 400;
    let year_of_era = shifted - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

// valid_watch mirrors store.validateWatch: Go's url.Parse rules for the URL,
// then the JSON pointer bounds.
pub(crate) fn valid_watch(url: &str, pointers: &[String]) -> bool {
    url.len() <= 2048 && host_of(url).is_some_and(|host| !host.is_empty()) && {
        pointers.len() <= 8
            && pointers.iter().all(|pointer| {
                pointer.len() <= 256
                    && (pointer.is_empty() || pointer.starts_with('/'))
                    && !pointer.bytes().enumerate().any(|(at, byte)| {
                        byte == b'~'
                            && !matches!(pointer.as_bytes().get(at + 1), Some(b'0') | Some(b'1'))
                    })
            })
    }
}

// host_of ports the parts of Go's url.Parse that validateWatch relies on.
// Go only errors on control characters, malformed escapes, a space or a raw
// percent in the authority, a bad port, or a bracketed host that never ends.
fn host_of(url: &str) -> Option<String> {
    if url.bytes().any(|byte| byte < 0x20 || byte == 0x7f) || !escapes(url) {
        return None;
    }
    // validateWatch rejects any fragment before looking at the host.
    if url.contains('#') {
        return None;
    }
    let (scheme, rest) = url.split_once(':')?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let authority = match rest.find(['/', '?', '#']) {
        Some(at) => &rest[..at],
        None => rest,
    };
    // Go rejects the whole URL when the authority holds a user or a space.
    if authority.contains('@') || authority.contains(' ') {
        return None;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.rfind(']')?;
        let port = &rest[end + 1..];
        // Only a raw percent is refused inside brackets; colons belong there.
        if !optional_port(port) || rest[..end].contains('%') {
            return None;
        }
        &rest[..end]
    } else {
        // An unparsable port leaves its colon inside the host, which Go then
        // rejects along with any other raw colon, bracket, or percent.
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                (host, Some(port))
            }
            _ => (authority, None),
        };
        let _ = port;
        if host
            .bytes()
            .any(|byte| matches!(byte, b'%' | b'[' | b']' | b':' | b'\\'))
        {
            return None;
        }
        host
    };
    Some(host.to_owned())
}

// optional_port mirrors Go's validOptionalPort: "" or ":" then digits.
fn optional_port(port: &str) -> bool {
    port.is_empty()
        || (port.starts_with(':') && port[1..].bytes().all(|byte| byte.is_ascii_digit()))
}

// escapes mirrors Go's check that every "%" introduces a valid byte escape.
fn escapes(url: &str) -> bool {
    let bytes = url.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let Some(hex) = bytes.get(at + 1..at + 3) else {
                return false;
            };
            if hex.len() != 2 || !hex.iter().all(u8::is_ascii_hexdigit) {
                return false;
            }
            at += 3;
            continue;
        }
        at += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        parse_rfc3339(text).expect("instant")
    }

    fn cron(crons: &[&str], zone: Option<&str>, after: &str) -> Option<String> {
        let crons: Vec<String> = crons
            .iter()
            .map(|expression| (*expression).to_owned())
            .collect();
        cron_next(&crons, zone, at(after)).ok().map(rfc3339)
    }

    #[test]
    fn rfc3339_matches_go_layout() {
        assert_eq!(parse_rfc3339("2100-01-01T00:00:00Z"), Some(4_102_444_800));
        assert_eq!(rfc3339(4_102_444_800), "2100-01-01T00:00:00Z");
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            parse_rfc3339("2026-01-01T08:00:00+08:00"),
            Some(at("2026-01-01T00:00:00Z"))
        );
        assert_eq!(
            parse_rfc3339("2026-01-01T00:00:00.750Z"),
            Some(at("2026-01-01T00:00:00Z"))
        );
        assert_eq!(parse_rfc3339("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00"), None);
        assert_eq!(parse_rfc3339("2026-01-01t00:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-01-01 00:00:00Z"), None);
        assert_eq!(parse_rfc3339(""), None);
    }

    #[test]
    fn cron_follows_robfig_semantics() {
        // Every minute fires at the next whole minute, never mid-minute.
        assert_eq!(
            cron(&["* * * * *"], None, "1970-01-01T00:00:40Z"),
            Some("1970-01-01T00:01:00Z".into())
        );
        assert_eq!(
            cron(&["0 9 * * *"], None, "2026-05-04T09:00:30Z"),
            Some("2026-05-05T09:00:00Z".into())
        );
        // "N/step" runs to the field maximum, like robfig's special case.
        assert_eq!(
            cron(&["5/10 * * * *"], None, "2026-01-01T00:05:30Z"),
            Some("2026-01-01T00:15:00Z".into())
        );
        assert_eq!(
            cron(&["*/15 * * * *"], None, "2026-01-01T00:14:00Z"),
            Some("2026-01-01T00:15:00Z".into())
        );
        // Names and numbers agree; dow 7 is out of bounds in robfig v3.
        assert_eq!(
            cron(&["0 9 * * 1-5"], None, "2026-01-03T00:00:00Z"),
            cron(&["0 9 * * MON-FRI"], None, "2026-01-03T00:00:00Z")
        );
        assert_eq!(cron(&["0 9 * * 7"], None, "2026-01-01T00:00:00Z"), None);
        // Two restricted day fields match either, a starred one matches both.
        assert_eq!(
            cron(&["0 0 15 * 1"], None, "2026-01-01T00:00:01Z"),
            Some("2026-01-05T00:00:00Z".into())
        );
        assert_eq!(
            cron(&["0 0 15 * 0-6"], None, "2026-01-01T00:00:01Z"),
            Some("2026-01-02T00:00:00Z".into())
        );
        assert_eq!(cron(&["0 0 30 2 *"], None, "2026-01-01T00:00:00Z"), None);
        assert_eq!(cron(&["0 9 * *"], None, "2026-01-01T00:00:00Z"), None);
        assert_eq!(
            cron(&["0 9 * * *", "30 8 * * *"], None, "2026-05-04T00:00:00Z"),
            Some("2026-05-04T08:30:00Z".into())
        );
    }

    #[test]
    fn cron_respects_zones() {
        assert_eq!(
            cron(
                &["0 9 * * *"],
                Some("Asia/Singapore"),
                "2026-05-04T00:00:00Z"
            ),
            Some("2026-05-04T01:00:00Z".into())
        );
        // 2026-03-08 is spring forward in New York: 02:30 wall does not
        // exist, so Go's absolute walk skips that day entirely.
        assert_eq!(
            cron(
                &["30 2 * * *"],
                Some("America/New_York"),
                "2026-03-07T06:00:00Z"
            ),
            Some("2026-03-07T07:30:00Z".into())
        );
        assert_eq!(
            cron(
                &["30 2 * * *"],
                Some("America/New_York"),
                "2026-03-07T12:00:00Z"
            ),
            Some("2026-03-09T06:30:00Z".into())
        );
        assert_eq!(
            cron(
                &["0 9 * * *"],
                Some("America/New_York"),
                "2026-03-07T06:00:00Z"
            ),
            Some("2026-03-07T14:00:00Z".into())
        );
        // 2026-11-01 is fall back: 01:30 happens twice. Starting inside the
        // first occurrence, Go's walk returns the second one the same day.
        assert_eq!(
            cron(
                &["30 1 * * *"],
                Some("America/New_York"),
                "2026-11-01T05:30:00Z"
            ),
            Some("2026-11-01T06:30:00Z".into())
        );
        // Month arithmetic carries the day of month the way Go's AddDate
        // normalizes it, reaching the next Feb 29 rather than failing.
        assert_eq!(
            cron(&["0 0 29 2 *"], None, "2027-01-30T00:00:00Z"),
            Some("2028-02-29T00:00:00Z".into())
        );
        assert_eq!(cron(&["0 0 30 2 *"], None, "2027-01-30T00:00:00Z"), None);
        assert!(!valid_zone("Mars/Olympus"));
        assert!(valid_zone("Asia/Singapore"));
        assert!(valid_zone("UTC"));
    }

    #[test]
    fn zone_names_match_go_loadlocation() {
        // What `time.LoadLocation` accepts, probed on each platform. Case
        // variants resolve only where the filesystem does, so they are macOS's;
        // the bare `Singapore` link and `localtime` exist only in some tzdata
        // layouts, which is why the lists differ.
        for name in [
            "UTC",
            "Local",
            "Asia/Singapore",
            "US/Eastern",
            "Etc/UTC",
            "Etc/GMT+8",
            "Factory",
        ] {
            assert!(valid_zone(name), "{name}");
        }
        for name in ["local", "+08:00", "-0500", "+5", "GMT+8", "UTC+0000"] {
            assert!(!valid_zone(name), "{name}");
        }
        for name in ["Mars/Olympus", "America/New York", "America/New_York "] {
            assert!(!valid_zone(name), "{name}");
        }
        if cfg!(target_os = "macos") {
            for name in ["utc", "asia/singapore", "Singapore"] {
                assert!(valid_zone(name), "{name}");
            }
            // macOS keeps no zoneinfo file for these.
            assert!(!valid_zone("localtime"), "localtime");
            assert!(!valid_zone("localtime "));
        } else {
            // The zoneinfo tree is case-sensitive here, as Go's is.
            for name in ["utc", "asia/singapore"] {
                assert!(!valid_zone(name), "{name}");
            }
            // Debian ships a localtime entry and a bare Singapore link, and Go
            // follows them, as Rust does here. Go's zoneinfo.zip on Windows,
            // like jiff's bundled database, has the link but no localtime.
            assert_eq!(valid_zone("localtime"), cfg!(unix), "localtime");
            assert!(valid_zone("Singapore"), "Singapore");
        }
    }

    #[test]
    fn watches_mirror_go_validation() {
        let pointers = |items: &[&str]| -> Vec<String> {
            items.iter().map(|item| (*item).to_owned()).collect()
        };
        // Accepted and rejected exactly as Go's url.Parse plus validateWatch
        // answered on this machine (probed).
        for url in [
            "https://a.b/x",
            "http://a",
            "HTTPS://A.B",
            "http://a.b/x y",
            "http://a.b/x%20y",
            "http://héllo.b",
            "http://a:",
            "http://a.b:",
            "https://a.b:65536",
            "http://[::1]/",
            "http://[::1]:9/x",
            "https://a.b?q=1",
        ] {
            assert!(valid_watch(url, &[]), "{url}");
        }
        for url in [
            "ftp://a.b",
            "https://",
            "https://user@a.b",
            "http://a.b/x#frag",
            "https://a.b/%zz",
            "http://a b",
            "http://a.b:bad/x",
            "http://a:80:90",
            "http://[::1",
            "http://a%2eb",
            "http://a.b\t",
            "https://a.b?q=1#2",
            "https://:8080",
            "?x",
            "http:/a",
        ] {
            assert!(!valid_watch(url, &[]), "{url}");
        }
        assert!(valid_watch(
            "https://a.b/x",
            &pointers(&["", "/a/b", "/a~0b", "/a~1b"])
        ));
        assert!(!valid_watch("https://a.b", &pointers(&["a"])));
        assert!(!valid_watch("https://a.b", &pointers(&["~0"])));
        assert!(!valid_watch("https://a.b", &pointers(&["/~2"])));
        assert!(!valid_watch("https://a.b", &pointers(&["/~"])));
        assert!(!valid_watch(
            "https://a.b",
            &pointers(&["", "", "", "", "", "", "", "", ""])
        ));
    }
}
