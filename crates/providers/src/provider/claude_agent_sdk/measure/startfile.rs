//! The start file of a measurement: what the person writes, read the way the example reads it.
//! It is here (not in the example) so the reading, with its defaults, is under test.

use std::{
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

use super::{plan::Start, stop::QuotaWarningPolicy};

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartFile {
    pub question_id: String,
    pub store: PathBuf,
    pub expected_account: String,
    pub bundle: PathBuf,
    pub sheet_dir: PathBuf,
    pub window_secs: u64,
    pub window_began_unix_secs: u64,
    #[serde(default)]
    pub native: bool,
    #[serde(default)]
    pub repeat: bool,
    pub extra_usage_off_confirmed: bool,
    /// `"record"` records the ordinary window's `allowed_warning` and goes on (for one
    /// measurement the person chose it for); absent or `"stop"` ends the measurement at it, and
    /// any other word is refused when the file is read.
    #[serde(default)]
    pub quota_warning: QuotaWarningPolicy,
}

impl StartFile {
    /// Reads a start file.
    ///
    /// # Errors
    /// The text of the parse error: not JSON, a missing or unknown field, or a `quota_warning`
    /// that is neither `stop` nor `record`.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        serde_json::from_slice(bytes).map_err(|e| e.to_string())
    }

    /// The start this file asks for. The native comparison is never part of it: the program
    /// refuses a file that asks for it before it gets here.
    pub fn to_start(&self) -> Start {
        Start {
            question_id: self.question_id.clone(),
            store: self.store.clone(),
            expected_account: self.expected_account.clone(),
            sheet_dir: self.sheet_dir.clone(),
            began_at: UNIX_EPOCH + Duration::from_secs(self.window_began_unix_secs),
            window: Duration::from_secs(self.window_secs),
            native: false,
            repeat: self.repeat,
            extra_usage_off_confirmed: self.extra_usage_off_confirmed,
            quota_warning: self.quota_warning,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(extra: &str) -> Vec<u8> {
        format!(
            r#"{{"question_id":"question-0123456789abcdef","store":"/s/auth",
            "expected_account":"acct-0123456789abcdef0123456789abcdef","bundle":"/b",
            "sheet_dir":"/sheets","window_secs":1200,"window_began_unix_secs":1796747632,
            "extra_usage_off_confirmed":true{extra}}}"#
        )
        .into_bytes()
    }

    // Given: real start files, without the choice, with each of its words, and with others
    // Then: the choice is absent = stop (the default), `stop` = stop, `record` = record in the
    //       start the program makes; a word that is not one, a wrong case, an empty word and
    //       `null` refuse the file, and an unknown field still does
    #[test]
    fn the_start_file_selects_the_warning_policy_and_stops_by_default() {
        let policy =
            |extra: &str| StartFile::parse(&file(extra)).map(|f| f.to_start().quota_warning);
        assert_eq!(policy(""), Ok(QuotaWarningPolicy::Stop));
        assert_eq!(
            policy(r#","quota_warning":"stop""#),
            Ok(QuotaWarningPolicy::Stop)
        );
        assert_eq!(
            policy(r#","quota_warning":"record""#),
            Ok(QuotaWarningPolicy::Record)
        );
        for bad in [r#""Record""#, r#""""#, r#""warn""#, "null", "true"] {
            assert!(
                policy(&format!(r#","quota_warning":{bad}"#)).is_err(),
                "{bad}"
            );
        }
        assert!(policy(r#","quota_warnings":"record""#).is_err());
        // The rest of the file reaches the start as written, and the native comparison does not.
        let start = StartFile::parse(&file(r#","native":true,"repeat":true"#))
            .unwrap()
            .to_start();
        assert!(start.repeat && !start.native);
        assert_eq!(start.window, Duration::from_secs(1200));
    }
}
