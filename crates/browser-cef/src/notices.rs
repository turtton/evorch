//! What the offline policy refused and which dialogs an artifact page opened,
//! reported once each to whoever operates the page.

use crate::artifact::NetLog;
use crate::browser::Status;
use url::Url;

fn notice_origin(url: &str) -> String {
    Url::parse(url)
        .ok()
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
        .unwrap_or_else(|| "unknown origin".to_owned())
}

/// How much of the page's refusal and dialog logs has been reported already.
#[derive(Default)]
pub(crate) struct NoticeCursor {
    requests: usize,
    navigations: usize,
    popups: usize,
    dialogs: usize,
}

impl NoticeCursor {
    /// What the offline policy refused since the last call.
    pub(crate) fn take_blocked(&mut self, log: &NetLog, status: &Status) -> Vec<String> {
        let requests = log.blocked.lock().unwrap_or_else(|e| e.into_inner());
        let mut blocked = Vec::new();
        for (label, entries, seen) in [
            ("request", &requests[..], &mut self.requests),
            (
                "navigation",
                &status.blocked_navigations[..],
                &mut self.navigations,
            ),
            ("popup", &status.blocked_popups[..], &mut self.popups),
        ] {
            blocked.extend(
                entries
                    .iter()
                    .skip(*seen)
                    .map(|url| format!("{label} {} (artifacts are offline)", notice_origin(url))),
            );
            *seen = entries.len();
        }
        blocked
    }

    /// Dialogs the page opened since the last call.
    pub(crate) fn take_dialogs(&mut self, status: &Status) -> Vec<String> {
        let dialogs = status.suppressed_dialogs[self.dialogs..].to_vec();
        self.dialogs = status.suppressed_dialogs.len();
        dialogs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_notices_show_only_the_origin_for_each_source() {
        let log = NetLog::default();
        log.blocked
            .lock()
            .unwrap()
            .push("https://request.example:8443/private/path?token=secret#fragment".to_owned());
        let status = Status {
            blocked_navigations: vec![
                "http://navigation.example/private/path?token=secret#fragment".to_owned(),
            ],
            blocked_popups: vec![
                "https://popup.example:9443/private/path?token=secret#fragment".to_owned(),
            ],
            ..Status::default()
        };

        let notices = NoticeCursor::default().take_blocked(&log, &status);

        assert_eq!(
            notices,
            [
                "request https://request.example:8443 (artifacts are offline)",
                "navigation http://navigation.example (artifacts are offline)",
                "popup https://popup.example:9443 (artifacts are offline)",
            ]
        );
    }

    #[test]
    fn blocked_notices_hide_values_that_are_not_urls() {
        let log = NetLog::default();
        log.blocked
            .lock()
            .unwrap()
            .push("malformed request?token=secret#fragment".to_owned());
        let status = Status {
            blocked_navigations: vec!["malformed navigation?token=secret#fragment".to_owned()],
            blocked_popups: vec!["malformed popup?token=secret#fragment".to_owned()],
            ..Status::default()
        };

        let notices = NoticeCursor::default().take_blocked(&log, &status);

        assert_eq!(
            notices,
            [
                "request unknown origin (artifacts are offline)",
                "navigation unknown origin (artifacts are offline)",
                "popup unknown origin (artifacts are offline)",
            ]
        );
    }
}
