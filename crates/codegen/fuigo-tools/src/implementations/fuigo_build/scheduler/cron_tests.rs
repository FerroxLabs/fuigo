use super::*;
use chrono::FixedOffset;
use chrono::offset::MappedLocalTime;

fn utc(value: &str) -> DateTime<Utc> {
    value.parse().unwrap()
}

#[test]
fn lists_ranges_steps_and_names_cross_month_end() {
    let cron = Cron::parse("5,15-25/5 9 * feb MON-FRI").unwrap();
    let next = cron.next_after(utc("2027-01-31T23:59:00Z"), &Utc);
    assert_eq!(next, Some(utc("2027-02-01T09:05:00Z")));
    assert_eq!(
        cron.next_after(next.unwrap(), &Utc),
        Some(utc("2027-02-01T09:15:00Z"))
    );
}

#[test]
fn rejects_bad_fields() {
    for invalid in [
        "* * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * * abc *",
        "* * * * 8",
        "*/0 * * * *",
        "5-3 * * * *",
        "*, * * * *",
    ] {
        assert!(Cron::parse(invalid).is_none(), "{invalid}");
    }
}

// One zone with deterministic spring-forward and fall-back transitions.
#[derive(Clone)]
struct TestZone;

impl TimeZone for TestZone {
    type Offset = FixedOffset;

    fn from_offset(_: &Self::Offset) -> Self {
        Self
    }

    fn offset_from_local_date(&self, date: &chrono::NaiveDate) -> MappedLocalTime<Self::Offset> {
        self.offset_from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
    }

    fn offset_from_local_datetime(
        &self,
        local: &chrono::NaiveDateTime,
    ) -> MappedLocalTime<Self::Offset> {
        let std = FixedOffset::west_opt(5 * 3600).unwrap();
        let dst = FixedOffset::west_opt(4 * 3600).unwrap();
        let (Some(a), Some(b)) = (
            std.from_local_datetime(local).single(),
            dst.from_local_datetime(local).single(),
        ) else {
            return MappedLocalTime::None;
        };
        match (
            self.offset_from_utc_datetime(&a.naive_utc()) == std,
            self.offset_from_utc_datetime(&b.naive_utc()) == dst,
        ) {
            (true, true) => MappedLocalTime::Ambiguous(dst, std),
            (true, false) => MappedLocalTime::Single(std),
            (false, true) => MappedLocalTime::Single(dst),
            (false, false) => MappedLocalTime::None,
        }
    }

    fn offset_from_utc_date(&self, date: &chrono::NaiveDate) -> Self::Offset {
        self.offset_from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
    }

    fn offset_from_utc_datetime(&self, time: &chrono::NaiveDateTime) -> Self::Offset {
        let spring = utc("2027-03-14T07:00:00Z").naive_utc();
        let fall = utc("2027-11-07T06:00:00Z").naive_utc();
        FixedOffset::west_opt(if (spring..fall).contains(time) { 4 } else { 5 } * 3600).unwrap()
    }
}

#[test]
fn skips_a_gap_and_fires_only_once_in_a_fold() {
    let spring = Cron::parse("30 2 * * *").unwrap();
    assert_eq!(
        spring.next_after(utc("2027-03-14T00:00:00Z"), &TestZone),
        Some(utc("2027-03-15T06:30:00Z"))
    );
    let fall = Cron::parse("30 1 * * *").unwrap();
    let first = fall
        .next_after(utc("2027-11-07T00:00:00Z"), &TestZone)
        .unwrap();
    assert_eq!(first, utc("2027-11-07T05:30:00Z"));
    assert_eq!(
        fall.next_after(first, &TestZone),
        Some(utc("2027-11-08T06:30:00Z"))
    );
}

#[test]
fn a_cron_that_can_never_match_is_refused_at_create() {
    use super::super::create::cron_trigger;
    for never in ["0 0 30 2 *", "0 0 31 4,6,9,11 *", "0 0 30-31 feb *"] {
        let error = cron_trigger(never.into())
            .err()
            .unwrap_or_else(|| panic!("{never}"));
        assert!(error.contains("never matches"), "{never}: {error}");
    }
    // A leap day, a day that some allowed month has, and a weekday alternative can all match.
    for valid in ["0 0 29 2 *", "0 0 31 2,3 *", "0 0 30 2 mon", "0 9 * * 1-5"] {
        assert!(cron_trigger(valid.into()).is_ok(), "{valid}");
    }
}

/// The reference the lookup must agree with: every minute in order, as the first lookup did.
fn minute_by_minute<T: TimeZone>(
    cron: &Cron,
    after: DateTime<Utc>,
    zone: &T,
) -> Option<DateTime<Utc>> {
    let start = after.timestamp().div_euclid(60) * 60;
    (1..=366 * 24 * 60).find_map(|offset| {
        let time = DateTime::from_timestamp(start + offset * 60, 0)?;
        let local = time.with_timezone(zone);
        let has = |field: usize, value| cron.0[field] & (1u64 << value) != 0;
        let dom = has(2, local.day());
        let dow = local.weekday().num_days_from_sunday();
        let dow = has(4, dow) || (dow == 0 && has(4, 7));
        let day = if cron.1 || cron.2 {
            dom && dow
        } else {
            dom || dow
        };
        (day && has(3, local.month())
            && has(1, local.hour())
            && has(0, local.minute())
            && zone
                .from_local_datetime(&local.naive_local())
                .earliest()
                .is_some_and(|first| first == local))
        .then_some(time)
    })
}

#[test]
fn the_skipping_lookup_agrees_with_a_minute_by_minute_scan() {
    let expressions = [
        "30 2 * * *",
        "30 1 * * *",
        "0 0 29 2 *",
        "*/7 */5 * * *",
        "15 3 1 * mon",
        "59 23 31 * *",
        "0 0 * * sun",
        "0,30 9-17 * mar,nov 1-5",
        "0 0 30 2 *",
    ];
    let starts = [
        "2027-03-13T22:17:00Z",
        "2027-03-14T06:59:30Z",
        "2027-11-07T04:45:00Z",
        "2027-11-07T05:59:00Z",
        "2027-02-27T23:59:00Z",
        "2027-12-31T23:00:00Z",
    ];
    for expression in expressions {
        let cron = Cron::parse(expression).unwrap();
        for start in starts {
            let start = utc(start);
            assert_eq!(
                cron.next_after(start, &TestZone),
                minute_by_minute(&cron, start, &TestZone),
                "{expression} after {start}"
            );
            assert_eq!(
                cron.next_after(start, &Utc),
                minute_by_minute(&cron, start, &Utc),
                "{expression} after {start} (UTC)"
            );
        }
    }
}
