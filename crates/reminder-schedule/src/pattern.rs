use crate::MIN_INTERVAL_MINUTES;
use chrono::Weekday;
use std::fmt;

const DAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// A set of weekdays, Monday first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weekdays(u8);

impl Weekdays {
    pub const ALL: Self = Self(0b111_1111);

    pub(crate) fn contains(self, day: Weekday) -> bool {
        self.0 & (1 << day.num_days_from_monday()) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Bit `n` is set for the weekday `n` days after Monday.
    pub const fn bits(self) -> u8 {
        self.0
    }

    fn with(self, index: u8) -> Self {
        Self(self.0 | (1 << index))
    }
}

impl fmt::Display for Weekdays {
    /// Normalized: `daily`, or runs of three or more days as `Mon-Fri`, others by name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::ALL {
            return f.write_str("daily");
        }
        let mut parts = Vec::new();
        let mut day = 0u8;
        while day < 7 {
            if self.0 & (1 << day) == 0 {
                day += 1;
                continue;
            }
            let mut end = day;
            while end + 1 < 7 && self.0 & (1 << (end + 1)) != 0 {
                end += 1;
            }
            if end - day >= 2 {
                parts.push(format!(
                    "{}-{}",
                    DAY_NAMES[usize::from(day)],
                    DAY_NAMES[usize::from(end)]
                ));
            } else {
                parts.extend((day..=end).map(|d| DAY_NAMES[usize::from(d)].to_owned()));
            }
            day = end + 1;
        }
        f.write_str(&parts.join(","))
    }
}

/// A normalized recurrence rule, before a zone and an end are attached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pattern {
    /// Elapsed time between occurrences; `every 1d` is 24 hours.
    Interval { minutes: u32 },
    /// Wall-clock `hour:minute` on each listed weekday.
    Weekly {
        days: Weekdays,
        hour: u8,
        minute: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error(
        "the repeat rule is empty. Examples: `every 3h`, `Mon-Fri 09:00`, `daily 09:00`, `0 9 * * 1-5`"
    )]
    Empty,
    #[error(
        "unrecognized repeat rule `{0}`. Examples: `every 3h`, `Mon,Wed 09:00`, `Mon-Fri 09:00`, `daily 09:00`, `0 9 * * 1-5`"
    )]
    Unrecognized(String),
    #[error("an interval is a positive whole number plus m, h or d, for example `every 3h`")]
    Interval,
    #[error("the shortest interval is {MIN_INTERVAL_MINUTES} minutes (`every 1h`)")]
    IntervalTooShort,
    #[error("the interval is too large")]
    IntervalTooLarge,
    #[error("`{0}` is not a weekday. Use Mon, Tue, Wed, Thu, Fri, Sat or Sun, e.g. `Mon-Fri`")]
    Weekday(String),
    #[error(
        "the weekday range `{0}` wraps around the end of the week. List its days instead, e.g. `Sat,Sun,Mon`"
    )]
    WrappingRange(String),
    #[error("`{0}` is not a time. Use 24-hour HH:MM, e.g. `09:00`")]
    Time(String),
    #[error(
        "unsupported cron rule: {0}. The cron form is `minute hour * * weekdays` with a fixed minute and hour, e.g. `0 9 * * 1-5`"
    )]
    Cron(&'static str),
}

fn cron(reason: &'static str) -> ParseError {
    ParseError::Cron(reason)
}

impl Pattern {
    /// Parse one of the accepted forms: `every N(m|h|d)`, weekdays plus `HH:MM`, or the
    /// five-field cron subset `M H * * weekdays`.
    ///
    /// # Errors
    /// A [`ParseError`] whose message names a correct example.
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        let tokens: Vec<&str> = input.split_whitespace().collect();
        let Some(first) = tokens.first() else {
            return Err(ParseError::Empty);
        };
        if first.eq_ignore_ascii_case("every") {
            return match tokens.as_slice() {
                [_, spec] => parse_interval(spec),
                _ => Err(ParseError::Interval),
            };
        }
        if first.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return parse_weekly(&tokens, input);
        }
        parse_cron(&tokens)
    }
}

fn parse_interval(spec: &str) -> Result<Pattern, ParseError> {
    let unit_at = spec
        .find(|c: char| !c.is_ascii_digit())
        .ok_or(ParseError::Interval)?;
    let (digits, unit) = spec.split_at(unit_at);
    let unit_minutes: u64 = match unit.to_ascii_lowercase().as_str() {
        "m" => 1,
        "h" => 60,
        "d" => 24 * 60,
        _ => return Err(ParseError::Interval),
    };
    if digits.is_empty() {
        return Err(ParseError::Interval);
    }
    let count: u64 = digits.parse().map_err(|_| ParseError::IntervalTooLarge)?;
    let minutes = count
        .checked_mul(unit_minutes)
        .and_then(|m| u32::try_from(m).ok())
        .ok_or(ParseError::IntervalTooLarge)?;
    if minutes < MIN_INTERVAL_MINUTES {
        return Err(ParseError::IntervalTooShort);
    }
    Ok(Pattern::Interval { minutes })
}

fn parse_weekly(tokens: &[&str], input: &str) -> Result<Pattern, ParseError> {
    let Some((time, days)) = tokens.split_last() else {
        return Err(ParseError::Empty);
    };
    if days.is_empty() {
        return Err(ParseError::Unrecognized(input.trim().to_owned()));
    }
    let days = days.concat();
    let days = if days.eq_ignore_ascii_case("daily") {
        Weekdays::ALL
    } else {
        parse_days(&days, false)?
    };
    let (hour, minute) = parse_time(time)?;
    Ok(Pattern::Weekly { days, hour, minute })
}

fn parse_time(text: &str) -> Result<(u8, u8), ParseError> {
    let bad = || ParseError::Time(text.to_owned());
    let (hour, minute) = text.split_once(':').ok_or_else(bad)?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(hour) || !digits(minute) || hour.len() > 2 || minute.len() != 2 {
        return Err(bad());
    }
    let (hour, minute): (u8, u8) = (
        hour.parse().map_err(|_| bad())?,
        minute.parse().map_err(|_| bad())?,
    );
    if hour > 23 || minute > 59 {
        return Err(bad());
    }
    Ok((hour, minute))
}

fn parse_cron(tokens: &[&str]) -> Result<Pattern, ParseError> {
    if tokens.len() == 1 && tokens[0].starts_with('@') {
        return Err(cron("`@` shortcuts are not supported"));
    }
    let [minute, hour, day, month, weekdays] = tokens else {
        return Err(cron("it needs exactly five fields (no seconds field)"));
    };
    let fixed = |field: &str, max: u8, what: &'static str| -> Result<u8, ParseError> {
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
            return Err(cron(what));
        }
        field
            .parse::<u8>()
            .ok()
            .filter(|v| *v <= max)
            .ok_or(cron(what))
    };
    let minute = fixed(minute, 59, "the minute must be one number from 0 to 59")?;
    let hour = fixed(hour, 23, "the hour must be one number from 0 to 23")?;
    if *day != "*" || *month != "*" {
        return Err(cron("the day-of-month and month fields must be `*`"));
    }
    let days = if *weekdays == "*" {
        Weekdays::ALL
    } else {
        parse_days(weekdays, true)?
    };
    Ok(Pattern::Weekly { days, hour, minute })
}

/// `Mon`, `Mon-Fri`, comma lists of both; with `numeric`, also `0..=7` (0 and 7 are Sunday).
///
/// In a range the first end counts Sunday as 0 and the last end as 7, so `Sun-Tue` and
/// `Fri-Sun` both work while `Sat-Mon` (wrapping) is rejected.
fn parse_days(list: &str, numeric: bool) -> Result<Weekdays, ParseError> {
    let mut set = Weekdays(0);
    for item in list.split(',') {
        let (first, last) = match item.split_once('-') {
            None => {
                let day = day_value(item, numeric)?;
                (day.as_start, day.as_start)
            }
            Some((a, b)) => {
                let (start, end) = (day_value(a, numeric)?, day_value(b, numeric)?);
                if start.sunday_name && end.sunday_name {
                    (0, 0)
                } else {
                    (start.as_start, end.as_end)
                }
            }
        };
        if first > last {
            return Err(ParseError::WrappingRange(item.to_owned()));
        }
        for value in first..=last {
            set = set.with(match value % 7 {
                0 => 6,
                n => n - 1,
            });
        }
    }
    Ok(set)
}

/// One day with the number it has as the first and as the last end of a range.
struct DayValue {
    as_start: u8,
    as_end: u8,
    sunday_name: bool,
}

fn day_value(text: &str, numeric: bool) -> Result<DayValue, ParseError> {
    let bad = || ParseError::Weekday(text.to_owned());
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        let value: u8 = text.parse().ok().filter(|v| *v <= 7).ok_or_else(bad)?;
        return if numeric {
            Ok(DayValue {
                as_start: value,
                as_end: value,
                sunday_name: false,
            })
        } else {
            Err(bad())
        };
    }
    let index = DAY_NAMES
        .iter()
        .position(|name| name.eq_ignore_ascii_case(text))
        .ok_or_else(bad)?;
    if index == 6 {
        return Ok(DayValue {
            as_start: 0,
            as_end: 7,
            sunday_name: true,
        });
    }
    let value = u8::try_from(index + 1).map_err(|_| bad())?;
    Ok(DayValue {
        as_start: value,
        as_end: value,
        sunday_name: false,
    })
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interval { minutes } if minutes % (24 * 60) == 0 => {
                write!(f, "every {}d", minutes / (24 * 60))
            }
            Self::Interval { minutes } if minutes % 60 == 0 => write!(f, "every {}h", minutes / 60),
            Self::Interval { minutes } => write!(f, "every {minutes}m"),
            Self::Weekly { days, hour, minute } => write!(f, "{days} {hour:02}:{minute:02}"),
        }
    }
}
