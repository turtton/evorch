//! What is checked before it goes into a request, and the one value parsed out of free text.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::{CheckpointId, CloudError, EnvironmentId, EnvironmentName};

const MAX_CHECKPOINT_ID: usize = 128;

/// The sprite name an environment id stands for. It becomes one path segment, so it has to
/// have the form of a name evorch can create.
pub(super) fn sprite_name(id: &EnvironmentId) -> Result<&str, CloudError> {
    EnvironmentName::new(id.as_str()).map_err(|_| CloudError::InvalidInput {
        what: "environment id",
    })?;
    Ok(id.as_str())
}

/// `[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}`, the documented form.
pub(super) fn checkpoint_id(id: &CheckpointId) -> Result<&str, CloudError> {
    let value = id.as_str();
    let rest = |byte: u8| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte);
    if !value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || value.len() > MAX_CHECKPOINT_ID
        || !value.bytes().all(rest)
    {
        return Err(CloudError::InvalidInput {
            what: "checkpoint id",
        });
    }
    Ok(value)
}

/// The id in the `info` line that ends a checkpoint: `^ {0,2}ID: (v[0-9]{1,10})$`. The
/// documentation does not fix the indent.
pub(super) fn checkpoint_of_info(data: &str) -> Option<CheckpointId> {
    let line = data
        .strip_prefix("  ")
        .or_else(|| data.strip_prefix(' '))
        .unwrap_or(data);
    let id = line.strip_prefix("ID: ")?;
    let number = id.strip_prefix('v')?;
    ((1..=10).contains(&number.len()) && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| CheckpointId::new(id))
}

/// `time` as RFC 3339 in UTC, to the second.
pub(super) fn rfc3339_utc(time: SystemTime) -> Result<String, CloudError> {
    const INVALID: CloudError = CloudError::InvalidInput {
        what: "usage start",
    };
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| INVALID)?
        .as_secs();
    let days = i64::try_from(seconds / 86_400).map_err(|_| INVALID)?;
    let (year, month, day) = civil_from_days(days);
    let of_day = seconds % 86_400;
    let (hour, minute, second) = (of_day / 3_600, of_day / 60 % 60, of_day % 60);
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

// Howard Hinnant's proleptic Gregorian conversion.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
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
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}
