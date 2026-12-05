//! Calendar arithmetic of the local-day labels (`YYYY-MM-DD`) the usage ledger uses, shared by
//! the host that reads the ledger and by the answers that describe a list of days by week and
//! by month: both sides derive the same weeks from the same labels.

/// A day as a number counted from 1970-01-01, for the calendar arithmetic of a range; none for
/// a label that is not a date.
pub fn day_number(label: &str) -> Option<i64> {
    let mut parts = label.splitn(3, '-');
    let year = parts.next()?.parse::<i64>().ok()?;
    let month = parts.next()?.parse::<u32>().ok()?;
    let day = parts.next()?.parse::<u32>().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

/// The label of a day counted from 1970-01-01.
pub fn day_label(days: i64) -> String {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The Monday of the week of a day number (1970-01-01 was a Thursday).
fn monday_of(number: i64) -> i64 {
    number - (number + 3).rem_euclid(7)
}

/// The weeks (by their Monday) and the months (by their 1st) that `days` fall in, each
/// ascending and without repeats; none when a label is not a date. A client lists the rows of a
/// week or month table in this order.
pub fn span_starts<'a>(
    days: impl IntoIterator<Item = &'a str>,
) -> Option<(Vec<String>, Vec<String>)> {
    let mut weeks = std::collections::BTreeSet::new();
    let mut months = std::collections::BTreeSet::new();
    for day in days {
        let number = day_number(day)?;
        weeks.insert(day_label(monday_of(number)));
        months.insert(format!("{}-01", day.get(..7)?));
    }
    Some((weeks.into_iter().collect(), months.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_week_starts_on_monday_and_a_month_on_the_first() {
        let (weeks, months) =
            span_starts(["2026-01-11", "2026-01-12", "2026-01-06", "2026-02-01"]).expect("dates");
        // The 11th is a Sunday, the 12th a Monday, the 1st of February a Sunday.
        assert_eq!(weeks, ["2026-01-05", "2026-01-12", "2026-01-26"]);
        assert_eq!(months, ["2026-01-01", "2026-02-01"]);
        assert_eq!(span_starts(["2026-01-0x"]), None);
        assert_eq!(span_starts([]), Some((Vec::new(), Vec::new())));
    }

    #[test]
    fn day_numbers_round_trip() {
        for label in ["1970-01-01", "2000-02-29", "2026-12-31", "1991-03-01"] {
            assert_eq!(day_label(day_number(label).unwrap()), label);
        }
    }
}
