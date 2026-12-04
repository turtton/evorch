use reminder_schedule::{
    Aggregate, End, MAX_OCCURRENCES, ParseError, Pattern, Schedule, ScheduleError, ZoneOrigin,
};

const MIN: i64 = 60_000_000_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

/// 2026-03-02T00:00:00Z, a Monday.
const MON_2026_03_02: i64 = 1_772_409_600 * 1_000_000_000;

fn pattern(text: &str) -> Pattern {
    Pattern::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn weekly(text: &str, zone: &str, end: End) -> Schedule {
    Schedule::resolve(pattern(text), Some(zone), None, end).unwrap()
}

fn utc_ns(date: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(date)
        .unwrap()
        .timestamp_nanos_opt()
        .unwrap()
}

// Given: the accepted spellings of one weekday rule
// When: each is parsed
// Then: they are equal and print as the same normalized text
#[test]
fn cron_and_weekday_forms_normalize_to_one_value() {
    let expected = pattern("Mon-Fri 09:00");
    assert_eq!(pattern("0 9 * * 1-5"), expected);
    assert_eq!(pattern("0 9 * * MON-FRI"), expected);
    assert_eq!(pattern("0 9 * * mon,tue,wed,thu,fri"), expected);
    assert_eq!(pattern("Mon,Tue,Wed,Thu,Fri 9:00"), expected);
    assert_eq!(pattern("Fri,Mon-Thu,Tue 09:00"), expected);
    assert_eq!(expected.to_string(), "Mon-Fri 09:00");
    assert_eq!(pattern("0 9 * * *"), pattern("daily 09:00"));
    assert_eq!(pattern("0 9 * * *").to_string(), "daily 09:00");
    assert_eq!(pattern("30 18 * * 0").to_string(), "Sun 18:30");
    assert_eq!(pattern("Mon, Wed 09:00").to_string(), "Mon,Wed 09:00");
    assert_eq!(
        pattern("Sat,Sun,Mon 09:00").to_string(),
        "Mon,Sat,Sun 09:00"
    );
}

// Given: every normalized form the library prints
// When: it is parsed again
// Then: the value is unchanged, so a saved pattern re-reads exactly
#[test]
fn normalized_text_round_trips() {
    for text in [
        "every 1h",
        "every 90m",
        "every 3h",
        "every 2d",
        "daily 00:00",
        "Mon,Wed 09:00",
        "Mon-Fri 23:59",
        "Mon,Thu-Sat 08:05",
        "Sat,Sun 12:00",
    ] {
        let parsed = pattern(text);
        assert_eq!(pattern(&parsed.to_string()), parsed, "{text}");
    }
    assert_eq!(pattern("every 60m").to_string(), "every 1h");
    assert_eq!(pattern("every 24h").to_string(), "every 1d");
    assert_eq!(pattern("EVERY 3H").to_string(), "every 3h");
}

// Given: weekday ranges at the Sunday end of the week
// When: parsed in names and numbers
// Then: Sunday is the start (0) or the end (7) of a range, and a wrap-around is refused
#[test]
fn sunday_ranges_follow_cron_numbers_and_wraps_are_rejected() {
    assert_eq!(pattern("Sun-Tue 09:00").to_string(), "Mon,Tue,Sun 09:00");
    assert_eq!(pattern("0 9 * * 0-2"), pattern("Sun-Tue 09:00"));
    assert_eq!(pattern("Fri-Sun 09:00").to_string(), "Fri-Sun 09:00");
    assert_eq!(pattern("0 9 * * 5-7"), pattern("Fri-Sun 09:00"));
    assert_eq!(pattern("0 9 * * 7"), pattern("Sun 09:00"));
    assert_eq!(pattern("0 9 * * 0,7"), pattern("Sun 09:00"));
    assert_eq!(pattern("Sun-Sun 09:00"), pattern("Sun 09:00"));
    assert_eq!(pattern("0 9 * * 0-7"), pattern("daily 09:00"));
    assert_eq!(pattern("Mon-Sun 09:00"), pattern("daily 09:00"));
    for wrap in ["Sat-Mon 09:00", "0 9 * * 6-1", "0 9 * * 7-1"] {
        assert!(
            matches!(Pattern::parse(wrap), Err(ParseError::WrappingRange(_))),
            "{wrap}"
        );
    }
}

// Given: the cron subset's boundaries and everything outside it
// When: parsed
// Then: out-of-subset input fails with a message that names a usable form
#[test]
fn unsupported_input_is_rejected_with_a_correctable_message() {
    let hint = |text: &str| Pattern::parse(text).unwrap_err().to_string();
    for text in [
        "*/3 * * * *",
        "0 */3 * * *",
        "0,30 9 * * 1",
        "0-5 9 * * 1",
        "* 9 * * 1",
        "0 * * * 1",
        "0 9 1 * *",
        "0 9 * 6 *",
        "0 9 * * 1-5 2026",
        "0 0 9 * * 1-5",
        "@daily",
        "@hourly",
        "60 9 * * *",
        "0 24 * * *",
        "0 9 * * 8",
        "0 9 * * */2",
        "0 9 * * MON-FRI/2",
        "0 9 * * ?",
    ] {
        let message = hint(text);
        assert!(
            matches!(
                Pattern::parse(text),
                Err(ParseError::Cron(_) | ParseError::Weekday(_))
            ),
            "{text}: {message}"
        );
        assert!(
            message.contains("0 9 * * 1-5") || message.contains("weekday"),
            "{text}"
        );
    }
    assert!(hint("*/3 * * * *").contains("minute"));
    // `*/3` is not an alias of `every 3h`.
    assert!(Pattern::parse("*/3 * * * *").is_err());
    for text in [
        "",
        "   ",
        "every",
        "every h",
        "every 3",
        "every 0h",
        "every 59m",
        "every 30m",
        "every -3h",
        "every 3 h",
        "every 3w",
        "every 99999999999999999999d",
        "every 4294967295d",
        "Mon-Fri",
        "Mon-Fri 9",
        "Mon-Fri 24:00",
        "Mon-Fri 09:60",
        "Mon-Fri 09:5",
        "Mon-Fri 009:00",
        "Funday 09:00",
        "1-5 09:00",
        "Mon-Fri 09:00 extra",
        "tomorrow at nine",
    ] {
        assert!(Pattern::parse(text).is_err(), "{text:?}");
    }
    assert!(matches!(
        Pattern::parse("every 59m"),
        Err(ParseError::IntervalTooShort)
    ));
    assert!(Pattern::parse("every 60m").is_ok());
}

// Given: zone names given or missing at registration
// When: the zone is resolved
// Then: an explicit zone wins, a bad explicit zone never falls back, and a missing
//       or unknown host zone is UTC with its origin recorded
#[test]
fn zone_resolution_records_its_origin() {
    let p = pattern("Mon 09:00");
    let end = End::Count(2);
    let zone = |explicit, host| {
        Schedule::resolve(p, explicit, host, end)
            .map(|s| s.zone().map(|z| (z.name(), z.origin)).unwrap())
    };
    assert_eq!(
        zone(Some("America/New_York"), Some("Asia/Tokyo")),
        Ok(("America/New_York", ZoneOrigin::Explicit))
    );
    assert_eq!(
        zone(None, Some("Asia/Tokyo")),
        Ok(("Asia/Tokyo", ZoneOrigin::Host))
    );
    assert_eq!(zone(None, None), Ok(("UTC", ZoneOrigin::UtcFallback)));
    assert_eq!(
        zone(None, Some("Not/AZone")),
        Ok(("UTC", ZoneOrigin::UtcFallback))
    );
    assert_eq!(
        zone(Some("Not/AZone"), Some("Asia/Tokyo")),
        Err(ScheduleError::InvalidZone("Not/AZone".into()))
    );
    let interval = pattern("every 3h");
    assert_eq!(
        Schedule::resolve(interval, Some("Asia/Tokyo"), None, end),
        Err(ScheduleError::ZoneNotApplicable)
    );
    assert!(
        Schedule::resolve(interval, None, Some("Asia/Tokyo"), end)
            .unwrap()
            .zone()
            .is_none()
    );
}

// Given: interval series
// When: registered, and later occurrences are enumerated from a late delivery
// Then: the first is registration time plus the interval and the cadence stays on the
//       scheduled times
#[test]
fn intervals_are_elapsed_time_from_the_scheduled_time() {
    let s = Schedule::resolve(pattern("every 3h"), None, None, End::Count(6)).unwrap();
    let plan = s.plan(1_000).unwrap();
    assert_eq!(plan.first_due_ns, 1_000 + 3 * HOUR);
    assert_eq!((plan.occurrences, plan.last_due_ns), (6, 1_000 + 18 * HOUR));
    let day = Schedule::resolve(pattern("every 1d"), None, None, End::Count(2)).unwrap();
    assert_eq!(day.plan(0).unwrap().first_due_ns, DAY);
    // Delivered 40 minutes late: the next scheduled time is still on the original grid.
    let first = plan.first_due_ns;
    let late = s.aggregate(1, first, first + 40 * MIN).unwrap();
    assert_eq!(late.end_index, 1);
    assert_eq!(late.next.unwrap().due_ns, first + 3 * HOUR);
}

// Given: a series whose rule yields 0, 30, 31 occurrences or a last one at 180 days
// When: planned
// Then: it is accepted at the limits and refused (never cut short) beyond them
#[test]
fn registration_limits_reject_instead_of_truncating() {
    let hourly = |end| Schedule::resolve(pattern("every 1h"), None, None, end).unwrap();
    assert_eq!(hourly(End::Count(30)).plan(0).unwrap().occurrences, 30);
    assert_eq!(
        hourly(End::Count(31)).plan(0),
        Err(ScheduleError::TooManyOccurrences)
    );
    assert_eq!(
        hourly(End::Count(0)).plan(0),
        Err(ScheduleError::NoOccurrence)
    );
    // `until` includes its boundary.
    assert_eq!(
        hourly(End::UntilNs(30 * HOUR)).plan(0).unwrap().occurrences,
        30
    );
    assert_eq!(
        hourly(End::UntilNs(31 * HOUR - 1))
            .plan(0)
            .unwrap()
            .occurrences,
        30
    );
    assert_eq!(
        hourly(End::UntilNs(31 * HOUR)).plan(0),
        Err(ScheduleError::TooManyOccurrences)
    );
    assert_eq!(
        hourly(End::UntilNs(HOUR - 1)).plan(0),
        Err(ScheduleError::NoOccurrence)
    );
    assert_eq!(hourly(End::UntilNs(HOUR)).plan(0).unwrap().occurrences, 1);

    let every = |text, end| Schedule::resolve(pattern(text), None, None, end).unwrap();
    // 30 days x 6 lands on day 180 exactly; a seventh would be beyond.
    assert_eq!(
        every("every 30d", End::Count(6))
            .plan(0)
            .unwrap()
            .last_due_ns,
        180 * DAY
    );
    assert_eq!(
        every("every 30d", End::Count(7)).plan(0),
        Err(ScheduleError::BeyondHorizon)
    );
    assert_eq!(
        every("every 30d", End::UntilNs(180 * DAY))
            .plan(0)
            .unwrap()
            .occurrences,
        6
    );
    // An `until` past the span is fine only while no occurrence falls beyond day 180.
    assert_eq!(
        every("every 30d", End::UntilNs(210 * DAY)).plan(0),
        Err(ScheduleError::BeyondHorizon)
    );
    assert_eq!(
        every("every 181d", End::Count(1)).plan(0),
        Err(ScheduleError::BeyondHorizon)
    );
    assert_eq!(
        every("every 180d", End::Count(1))
            .plan(0)
            .unwrap()
            .last_due_ns,
        180 * DAY
    );
    assert_eq!(
        every("every 3h", End::Count(1)).plan(i64::MAX - HOUR),
        Err(ScheduleError::Overflow)
    );
    assert_eq!(
        weekly("Mon 09:00", "UTC", End::Count(1)).plan(i64::MAX - MIN),
        Err(ScheduleError::Overflow)
    );
    assert_eq!(MAX_OCCURRENCES, 30);
}

// Given: a weekday rule at the 5-minute lead boundary
// When: registered 5 minutes before, and 5 minutes - 1ns before, the slot
// Then: the slot is used at the boundary and skipped to the next day just inside it
#[test]
fn weekday_first_occurrence_is_at_least_five_minutes_ahead() {
    let s = weekly("daily 09:00", "UTC", End::Count(3));
    let slot = MON_2026_03_02 + 9 * HOUR;
    assert_eq!(s.plan(slot - 5 * MIN).unwrap().first_due_ns, slot);
    assert_eq!(s.plan(slot - 5 * MIN + 1).unwrap().first_due_ns, slot + DAY);
    assert_eq!(s.plan(slot - 6 * MIN).unwrap().first_due_ns, slot);
    assert_eq!(s.plan(slot).unwrap().first_due_ns, slot + DAY);
    let plan = s.plan(slot - HOUR).unwrap();
    assert_eq!(
        (plan.first_due_ns, plan.last_due_ns),
        (slot, slot + 2 * DAY)
    );
}

// Given: a Mon-Fri 09:00 rule in Tokyo
// When: planned from a Friday afternoon
// Then: occurrences are the next weekdays at 09:00 local, skipping the weekend
#[test]
fn weekday_sets_skip_other_days_and_use_the_zone() {
    let s = weekly("Mon-Fri 09:00", "Asia/Tokyo", End::Count(3));
    // Friday 2026-03-06 12:00 Tokyo.
    let now = utc_ns("2026-03-06T12:00:00+09:00");
    let plan = s.plan(now).unwrap();
    assert_eq!(plan.first_due_ns, utc_ns("2026-03-09T09:00:00+09:00"));
    assert_eq!(plan.last_due_ns, utc_ns("2026-03-11T09:00:00+09:00"));
    // In New York it is still Thursday evening, so the first slot is that Friday morning.
    let ny = weekly("Mon-Fri 09:00", "America/New_York", End::Count(1));
    assert_eq!(
        ny.plan(now).unwrap().first_due_ns,
        utc_ns("2026-03-06T09:00:00-05:00")
    );
    // Local midnight crossing: UTC is still the previous day.
    let early = weekly("Mon 00:30", "Asia/Tokyo", End::Count(1));
    assert_eq!(
        early
            .plan(utc_ns("2026-03-01T00:00:00Z"))
            .unwrap()
            .first_due_ns,
        utc_ns("2026-03-02T00:30:00+09:00")
    );
}

// Given: a 02:30 daily rule across the US spring-forward gap and the autumn fold
// When: occurrences are enumerated
// Then: the missing local time is skipped without using up a count, and the repeated
//       one is delivered once, at the earlier instant
#[test]
fn dst_gap_is_skipped_and_fold_counts_once() {
    let ny = "America/New_York";
    let spring = weekly("daily 02:30", ny, End::Count(3));
    // 2026-03-08 02:30 does not exist in New York.
    let plan = spring.plan(utc_ns("2026-03-07T00:00:00Z")).unwrap();
    assert_eq!(plan.first_due_ns, utc_ns("2026-03-07T02:30:00-05:00"));
    assert_eq!(plan.occurrences, 3);
    assert_eq!(plan.last_due_ns, utc_ns("2026-03-10T02:30:00-04:00"));
    let second = spring
        .aggregate(1, plan.first_due_ns, plan.first_due_ns)
        .unwrap()
        .next
        .unwrap();
    assert_eq!(second.due_ns, utc_ns("2026-03-09T02:30:00-04:00"));

    let autumn = weekly("daily 01:30", ny, End::Count(3));
    // 2026-11-01 01:30 happens twice (EDT then EST); only the first counts.
    let plan = autumn.plan(utc_ns("2026-10-31T12:00:00Z")).unwrap();
    assert_eq!(plan.first_due_ns, utc_ns("2026-11-01T01:30:00-04:00"));
    assert_eq!(plan.last_due_ns, utc_ns("2026-11-03T01:30:00-05:00"));
    let after_fold = autumn
        .aggregate(1, plan.first_due_ns, plan.first_due_ns)
        .unwrap()
        .next
        .unwrap();
    assert_eq!(after_fold.due_ns, utc_ns("2026-11-02T01:30:00-05:00"));
}

// Given: a five-occurrence hourly series started at 09:00
// When: delivered on time, late at 12:40, late at 14:00, and with a clock that moved back
// Then: one delivery consumes every elapsed occurrence, ends the series after the last,
//       and always consumes at least the occurrence it started at
#[test]
fn aggregation_consumes_every_elapsed_occurrence_once() {
    let s = Schedule::resolve(pattern("every 1h"), None, None, End::Count(5)).unwrap();
    let nine = 9 * HOUR;
    let at = |h: i64| 9 * HOUR + h * HOUR;
    assert_eq!(
        s.aggregate(1, nine, nine).unwrap(),
        Aggregate {
            end_index: 1,
            last_due_ns: nine,
            next: Some(reminder_schedule::Occurrence {
                index: 2,
                due_ns: at(1)
            })
        }
    );
    let late = s.aggregate(1, nine, 12 * HOUR + 40 * MIN).unwrap();
    assert_eq!((late.end_index, late.last_due_ns), (4, at(3)));
    assert_eq!(late.next.unwrap().due_ns, at(4));
    assert_eq!(late.next.unwrap().index, 5);
    let finished = s.aggregate(1, nine, 14 * HOUR).unwrap();
    assert_eq!((finished.end_index, finished.last_due_ns), (5, at(4)));
    assert!(finished.next.is_none());
    // Resuming mid-series starts from its own number, and the end is final.
    let tail = s.aggregate(5, at(4), 100 * HOUR).unwrap();
    assert_eq!((tail.end_index, tail.next), (5, None));
    // Clock earlier than the promoted occurrence: still consumes exactly that one.
    let rewound = s.aggregate(2, at(1), 3 * HOUR).unwrap();
    assert_eq!((rewound.end_index, rewound.last_due_ns), (2, at(1)));
    assert_eq!(rewound.next.unwrap().index, 3);
    // An occurrence outside the schedule is refused.
    assert!(s.aggregate(6, at(5), at(5)).is_err());
    assert!(s.aggregate(0, nine, nine).is_err());
}

// Given: an `until` series
// When: aggregated at, just before and after the boundary
// Then: the occurrence exactly at `until` is delivered and nothing is made after it
#[test]
fn until_boundary_is_inclusive_when_aggregating() {
    let until = 5 * HOUR;
    let s = Schedule::resolve(pattern("every 1h"), None, None, End::UntilNs(until)).unwrap();
    let a = s.aggregate(1, HOUR, 10 * HOUR).unwrap();
    assert_eq!((a.end_index, a.last_due_ns, a.next), (5, until, None));
    let b = s.aggregate(1, HOUR, until - 1).unwrap();
    assert_eq!(b.end_index, 4);
    assert_eq!(b.next.unwrap().due_ns, until);
}

// Given: a saved schedule
// When: encoded and decoded, or the text is damaged
// Then: a valid value round-trips with its origin; anything else is an error (no cron text)
#[test]
fn schedule_encoding_round_trips_and_rejects_damage() {
    for s in [
        weekly("Mon-Fri 09:00", "Asia/Tokyo", End::Count(10)),
        Schedule::resolve(pattern("every 3h"), None, None, End::UntilNs(42)).unwrap(),
        Schedule::resolve(pattern("daily 09:00"), None, None, End::Count(1)).unwrap(),
    ] {
        let text = s.encode();
        assert!(!text.contains('*'), "{text}");
        assert_eq!(Schedule::decode(&text).unwrap(), s);
    }
    for bad in [
        "",
        "null",
        "{}",
        r#"{"pattern":"every 3h","zone":null,"zone_origin":null,"end":{"count":0.5}}"#,
        r#"{"pattern":"Mon 09:00","zone":null,"zone_origin":null,"end":{"count":1}}"#,
        r#"{"pattern":"Mon 09:00","zone":"UTC","zone_origin":null,"end":{"count":1}}"#,
        r#"{"pattern":"Mon 09:00","zone":"Nope/Zone","zone_origin":"host","end":{"count":1}}"#,
        r#"{"pattern":"every 3h","zone":"UTC","zone_origin":"host","end":{"count":1}}"#,
    ] {
        assert!(Schedule::decode(bad).is_err(), "{bad}");
    }
}
