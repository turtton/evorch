//! One notice names a whole question group by its first member. The group's questions are
//! resolved only for presentation, never copied into the outbox.
use super::waiting::readable;
use super::*;
use crate::repo::user_questions;
use std::{borrow::Cow, collections::HashMap};

/// Longest raw title the summary form keeps.
const SUMMARY_TITLE_BYTES: usize = 256;
const SUMMARY_TRUNCATED: &str = "bodies and options omitted; read lane_questions";

/// How much of a group a lead is shown with its notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tier {
    Full,
    Summary,
    ReferenceOnly,
}

#[derive(Serialize)]
struct Presentation<'a> {
    question_group: Group<'a>,
}

#[derive(Serialize)]
struct Group<'a> {
    group_id: &'a str,
    title: Cow<'a, str>,
    management_revision: u64,
    routing_revision: u64,
    questions: Vec<Member<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<&'static str>,
}

#[derive(Serialize)]
struct Member<'a> {
    question_id: &'a str,
    heading: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    blocking: Option<bool>,
}

fn summary_title(title: &str) -> Cow<'_, str> {
    if title.len() <= SUMMARY_TITLE_BYTES {
        return Cow::Borrowed(title);
    }
    let mut end = SUMMARY_TITLE_BYTES;
    while !title.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{}…", &title[..end]))
}

/// The presentation line of a whole group (one JSON object on one line).
fn line(
    members: &[UserQuestion],
    full: bool,
    management_revision: u64,
    routing_revision: u64,
) -> Result<String, StorageError> {
    let Some(first) = members.first() else {
        return Err(conflict("invalid_claim_members"));
    };
    json(&Presentation {
        question_group: Group {
            group_id: &first.group_id,
            title: if full {
                Cow::Borrowed(first.group_title.as_str())
            } else {
                summary_title(&first.group_title)
            },
            management_revision,
            routing_revision,
            questions: members
                .iter()
                .map(|question| Member {
                    question_id: &question.id,
                    heading: &question.heading,
                    body: full.then_some(question.body.as_str()),
                    options: full.then_some(question.options.as_slice()),
                    blocking: full.then_some(question.blocking),
                })
                .collect(),
            truncated: (!full).then_some(SUMMARY_TRUNCATED),
        },
    })
}

/// Decided from the immutable content alone: the revisions are measured at their widest,
/// so a restamp can never move a group to another tier.
pub(super) fn presentation_tier(members: &[UserQuestion]) -> Tier {
    let fits = |full| {
        line(members, full, u64::MAX, u64::MAX)
            .is_ok_and(|line| line.len() <= LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES)
    };
    if fits(true) {
        Tier::Full
    } else if fits(false) {
        Tier::Summary
    } else {
        Tier::ReferenceOnly
    }
}

/// The group a question notice for `destination` stands for, or `None` when the notice is
/// delivered by its reference line alone: it is not the group's first member, the group no
/// longer waits for this lead as a whole, or it cannot be read or does not fit. A database
/// failure propagates.
fn render(
    conn: &Connection,
    destination: &str,
    notice: &LaneNotification,
) -> Result<Option<String>, StorageError> {
    let LaneNotificationKind::Question {
        question_id,
        routing_revision,
    } = &notice.kind
    else {
        return Ok(None);
    };
    if notice.destination_thread_id != destination {
        return Ok(None);
    }
    let unreadable = || {
        tracing::warn!(
            lane_id = %notice.lane_id,
            notification_id = %notice.notification_id,
            question_id = %question_id,
            "lane question group cannot be read; delivered by reference only"
        );
        Ok(None)
    };
    let Some(current) = readable(crate::repo::lanes::get(conn, &notice.lane_id))? else {
        return unreadable();
    };
    if !current.is_some_and(|current| {
        current.policy.is_managed()
            && current.lead_thread_id.as_deref() == Some(destination)
            && current.management_revision == notice.management_revision
    }) {
        return Ok(None);
    }
    let Some(anchor) = user_questions::get(conn, question_id)? else {
        return unreadable();
    };
    let Some(members) = readable(user_questions::group_members(conn, &anchor.group_id))? else {
        return unreadable();
    };
    let Some(members) = members.filter(|members| {
        members
            .first()
            .is_some_and(|first| first.id == *question_id)
    }) else {
        return Ok(None);
    };
    for member in &members {
        if member.answer.is_some() || member.cancelled {
            return Ok(None);
        }
        let Some(route) = readable(routing(conn, &member.id))? else {
            return unreadable();
        };
        if !route.is_some_and(|route| {
            route.lane_id == notice.lane_id
                && matches!(&route.responder, QuestionResponder::Lead { thread_id } if thread_id == destination)
                && route.routing_revision == *routing_revision
                && route.management_revision == notice.management_revision
        }) {
            return Ok(None);
        }
    }
    let full = match presentation_tier(&members) {
        Tier::Full => true,
        Tier::Summary => false,
        Tier::ReferenceOnly => {
            tracing::warn!(
                lane_id = %notice.lane_id,
                notification_id = %notice.notification_id,
                question_id = %question_id,
                "lane question group does not fit its presentation budget; delivered by reference only"
            );
            return Ok(None);
        }
    };
    line(
        &members,
        full,
        notice.management_revision,
        *routing_revision,
    )
    .map(Some)
}

/// Bytes the group line and its newline take in the delivered message: exactly what
/// [`render`] returns, so a group shown by reference reserves nothing.
pub(super) fn presentation_reservation(
    conn: &Connection,
    destination: &str,
    notice: &LaneNotification,
) -> Result<usize, StorageError> {
    Ok(render(conn, destination, notice)?.map_or(0, |line| line.len() + 1))
}

pub(crate) fn unreceived_question_groups(
    conn: &Connection,
    claim: &LaneDeliveryClaim,
    now_ns: i64,
) -> Result<HashMap<String, String>, StorageError> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    check_claim(&tx, claim, now_ns)?;
    let received = receipt_ids(&tx, claim)?;
    let mut groups = HashMap::new();
    for notice in &claim.notifications {
        if !received.contains(&notice.notification_id)
            && let Some(line) = render(&tx, &claim.destination_thread_id, notice)?
        {
            groups.insert(notice.notification_id.clone(), line);
        }
    }
    tx.commit()?;
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group at every creation limit, filled with `fill`.
    fn group(fill: char, heading_bytes: usize) -> Vec<UserQuestion> {
        let text = |bytes: usize| String::from(fill).repeat(bytes / fill.len_utf8());
        UserQuestion::new_group(
            "u",
            "run",
            "run",
            "lane",
            &text(2048),
            0,
            (0..5)
                .map(|_| event_bus::QuestionPrompt {
                    heading: text(heading_bytes),
                    body: text(2048),
                    options: vec![text(256); 3],
                    blocking: false,
                })
                .collect(),
        )
    }

    #[test]
    fn the_summary_of_the_most_escaped_group_fits() {
        // A control character escapes to six bytes.
        let group = group('\u{1}', 128);
        assert_eq!(presentation_tier(&group), Tier::Summary);
        let summary = line(&group, false, u64::MAX, u64::MAX).unwrap();
        assert!(summary.len() <= LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES);
    }

    #[test]
    fn a_summary_over_the_limit_is_reference_only() {
        assert_eq!(presentation_tier(&group('a', 3000)), Tier::ReferenceOnly);
    }

    #[test]
    fn the_tier_does_not_depend_on_the_revisions() {
        // The largest body for which the group is still shown in full at the widest
        // revisions: one more byte drops it, whatever the current revisions are.
        let mut group = group('a', 1);
        for member in &mut group {
            member.body = "a".into();
            member.options.clear();
        }
        let length =
            |group: &[UserQuestion], revision| line(group, true, revision, revision).unwrap().len();
        let slack = LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES - length(&group, u64::MAX);
        group[0].body = "a".repeat(slack + 1);
        assert_eq!(
            length(&group, u64::MAX),
            LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES
        );
        assert_eq!(presentation_tier(&group), Tier::Full);
        group[0].body.push('a');
        assert!(length(&group, 1) < LANE_QUESTION_GROUP_PRESENTATION_MAX_BYTES);
        assert_eq!(presentation_tier(&group), Tier::Summary);
    }
}
