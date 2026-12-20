use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};

pub(super) struct Cron([u64; 5], bool, bool);

const MONTHS: &[&str] = &[
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: &[&str] = &["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Cron {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let fields: Vec<_> = text.split_whitespace().take(6).collect();
        let [minute, hour, dom, month, dow] = fields.as_slice() else {
            return None;
        };
        Some(Self(
            [
                field(minute, 0, 59, &[])?,
                field(hour, 0, 23, &[])?,
                field(dom, 1, 31, &[])?,
                field(month, 1, 12, MONTHS)?,
                field(dow, 0, 7, DAYS)?,
            ],
            dom.starts_with('*'),
            dow.starts_with('*'),
        ))
    }

    /// Whether some calendar date has an allowed day in an allowed month (29 February counts). With both day fields
    /// restricted either one is enough, and every weekday occurs in every month.
    pub(super) fn can_ever_match(&self) -> bool {
        if !(self.1 || self.2) {
            return true;
        }
        (1..=12u32).any(|month| {
            let days = match month {
                2 => 29,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            self.0[3] & (1u64 << month) != 0 && (1..=days).any(|day| self.0[2] & (1u64 << day) != 0)
        })
    }

    /// The first matching minute after `after`, looking at most a year ahead. Minutes of an hour that cannot match
    /// are skipped together, so a lookup checks about one time per hour; a wall-clock hour only changes on an hour
    /// boundary, so no matching minute is skipped.
    pub(super) fn next_after<T: TimeZone>(
        &self,
        after: DateTime<Utc>,
        zone: &T,
    ) -> Option<DateTime<Utc>> {
        if !self.can_ever_match() {
            return None;
        }
        let start = after.timestamp().div_euclid(60) * 60;
        let mut offset = 1;
        while offset <= 366 * 24 * 60 {
            let time = DateTime::from_timestamp(start + offset * 60, 0)?;
            let local = time.with_timezone(zone);
            offset += 1;
            let has = |field: usize, value| self.0[field] & (1u64 << value) != 0;
            let dom = has(2, local.day());
            let dow = local.weekday().num_days_from_sunday();
            let dow = has(4, dow) || (dow == 0 && has(4, 7));
            let day = if self.1 || self.2 {
                dom && dow
            } else {
                dom || dow
            };
            if !(day && has(3, local.month()) && has(1, local.hour())) {
                offset += 59 - i64::from(local.minute());
                continue;
            }
            if day
                && has(3, local.month())
                && has(1, local.hour())
                && has(0, local.minute())
                && zone
                    .from_local_datetime(&local.naive_local())
                    .earliest()
                    .is_some_and(|first| first == local)
            {
                return Some(time);
            }
        }
        None
    }
}

fn field(text: &str, min: u32, max: u32, names: &[&str]) -> Option<u64> {
    let parse = |value: &str| {
        value
            .parse::<u32>()
            .ok()
            .or_else(|| {
                names
                    .iter()
                    .position(|name| name.eq_ignore_ascii_case(value))
                    .map(|i| min + i as u32)
            })
            .filter(|value| (min..=max).contains(value))
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>().ok().filter(|n| *n > 0)?),
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((lo, hi)) = range.split_once('-') {
            (parse(lo)?, parse(hi)?)
        } else {
            let n = parse(range)?;
            (n, if part.contains('/') { max } else { n })
        };
        if lo > hi {
            return None;
        }
        for n in (lo..=hi).step_by(step) {
            bits |= 1 << n;
        }
    }
    Some(bits)
}

#[cfg(test)]
#[path = "cron_tests.rs"]
mod tests;
