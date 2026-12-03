//! Who may be notified, read and replied to, decided from the owner's rules only
//! (ADR 0047 §4). These are pure functions of a binding and a message's structured
//! author data; display names, message text, mentioned roles, server ownership and
//! `Administrator` are not inputs, so they cannot influence the result.

use std::collections::BTreeSet;

use crate::types::discord::{
    DiscordBinding, DiscordId, DiscordRule, DiscordStanding, DiscordVisibility,
};

/// What the host knows of the roles an author holds in the guild.
#[derive(Debug, Clone, Copy)]
pub enum RoleResolution<'a> {
    /// The member's role IDs, fetched for this author.
    Resolved(&'a [DiscordId]),
    /// The member could not be resolved (left, API failure, missing permission).
    Unresolved,
}

/// How far an author's messages may be shown. Ordered from least to most visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Visibility {
    /// Not notified, not readable, no reply target. Indistinguishable from absent.
    Hidden,
    /// Readable through `discord_read`, but never notified or counted.
    Quiet,
    /// Notified and readable.
    Normal,
}

impl Visibility {
    pub fn can_read(self) -> bool {
        self != Self::Hidden
    }

    pub fn can_notify(self) -> bool {
        self == Self::Normal
    }
}

/// The judgement on one author at one moment. Judge again at each use; a past result
/// is never a permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustDecision {
    pub visibility: Visibility,
    pub standing: DiscordStanding,
    pub description: Option<String>,
}

impl TrustDecision {
    fn hidden() -> Self {
        Self {
            visibility: Visibility::Hidden,
            standing: DiscordStanding::General,
            description: None,
        }
    }
}

impl DiscordBinding {
    /// Whether the author's roles are needed to judge them. A user already blocked by
    /// name is final, and without role rules the roles say nothing.
    pub fn requires_role_resolution(&self, author: &DiscordId) -> bool {
        !self.roles.is_empty()
            && self
                .users
                .get(author)
                .is_none_or(|rule| rule.visibility != DiscordVisibility::Blocked)
    }

    /// Judge an author by `blocked` > `ignore` > normal over every applicable rule, and
    /// take standing and description from the user's rule, then the roles', then default.
    ///
    /// When the roles are unresolved, any role rule might apply: a possible `blocked`
    /// hides the author entirely; a possible `ignore` removes the notice but keeps the
    /// message readable; standing and description then come from the user's rule alone.
    pub fn judge_author(&self, author: &DiscordId, roles: RoleResolution<'_>) -> TrustDecision {
        let user = self.users.get(author);
        let role_rules: Vec<&DiscordRule> = match roles {
            RoleResolution::Resolved(held) => {
                let held: BTreeSet<&DiscordId> = held.iter().collect();
                self.roles
                    .iter()
                    .filter(|(id, _)| held.contains(id))
                    .map(|(_, rule)| rule)
                    .collect()
            }
            RoleResolution::Unresolved => self.roles.values().collect(),
        };
        let certain = user.map_or(DiscordVisibility::Normal, |rule| rule.visibility);
        let strongest = role_rules
            .iter()
            .map(|rule| rule.visibility)
            .fold(certain, DiscordVisibility::max);
        let visibility = match strongest {
            DiscordVisibility::Blocked => return TrustDecision::hidden(),
            DiscordVisibility::Ignore => Visibility::Quiet,
            DiscordVisibility::Normal => Visibility::Normal,
        };
        let resolved_role_rules: &[&DiscordRule] = match roles {
            RoleResolution::Resolved(_) => &role_rules,
            RoleResolution::Unresolved => &[],
        };
        TrustDecision {
            visibility,
            standing: standing_of(user, resolved_role_rules),
            description: description_of(user, resolved_role_rules),
        }
    }
}

/// The user's own opinion wins. Several roles that disagree never promote the author.
fn standing_of(user: Option<&DiscordRule>, roles: &[&DiscordRule]) -> DiscordStanding {
    if let Some(standing) = user.and_then(|rule| rule.standing) {
        return standing;
    }
    let mut opinions = roles.iter().filter_map(|rule| rule.standing);
    match opinions.next() {
        Some(first) if opinions.all(|other| other == first) => first,
        _ => DiscordStanding::General,
    }
}

fn description_of(user: Option<&DiscordRule>, roles: &[&DiscordRule]) -> Option<String> {
    if let Some(note) = user.and_then(|rule| rule.note.as_ref()) {
        return Some(note.clone());
    }
    let notes: BTreeSet<&String> = roles.iter().filter_map(|rule| rule.note.as_ref()).collect();
    match notes.len() {
        1 => notes.into_iter().next().cloned(),
        _ => None,
    }
}

/// Structured mention data of one message, as Discord reports it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MessageMentions {
    pub users: Vec<DiscordId>,
    pub roles: Vec<DiscordId>,
    pub everyone: bool,
}

impl MessageMentions {
    /// A direct mention is the bot's own user ID among the mentioned users. Role
    /// mentions, `@everyone` / `@here` and replying to the bot's message are not.
    pub fn directly_mentions(&self, bot: &DiscordId) -> bool {
        self.users.contains(bot)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::discord::{DiscordCredentialKind, DiscordCredentialRef};

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).expect("snowflake")
    }

    fn rule(
        visibility: DiscordVisibility,
        standing: Option<DiscordStanding>,
        note: Option<&str>,
    ) -> DiscordRule {
        DiscordRule {
            visibility,
            standing,
            note: note.map(str::to_owned),
        }
    }

    fn binding(
        users: impl IntoIterator<Item = (&'static str, DiscordRule)>,
        roles: impl IntoIterator<Item = (&'static str, DiscordRule)>,
    ) -> DiscordBinding {
        let map = |rules: Vec<(&'static str, DiscordRule)>| -> BTreeMap<DiscordId, DiscordRule> {
            rules
                .into_iter()
                .map(|(key, rule)| (id(key), rule))
                .collect()
        };
        DiscordBinding {
            enabled: true,
            project_root: "/work/project".into(),
            guild_id: id("100"),
            channel_id: id("200"),
            bot_user_id: id("300"),
            intake_thread: "thread-1".into(),
            credential: DiscordCredentialRef {
                kind: DiscordCredentialKind::Keyring,
                service: "evorch".into(),
                account: "discord".into(),
            },
            content_disclosure_confirmed: true,
            auto_reply: false,
            users: map(users.into_iter().collect()),
            roles: map(roles.into_iter().collect()),
        }
    }

    const OWNER: DiscordStanding = DiscordStanding::Owner;
    use DiscordVisibility::{Blocked, Ignore, Normal};

    #[test]
    fn rules_combine_by_blocked_then_ignore_then_normal() {
        struct Case {
            name: &'static str,
            user: Option<DiscordRule>,
            roles: Vec<(&'static str, DiscordRule)>,
            held: Option<Vec<&'static str>>,
            expect: Visibility,
        }
        let owner_user = || Some(rule(Normal, Some(OWNER), None));
        let cases = [
            Case {
                name: "no rules",
                user: None,
                roles: vec![],
                held: Some(vec![]),
                expect: Visibility::Normal,
            },
            Case {
                name: "individual owner and role blocked: blocked wins",
                user: owner_user(),
                roles: vec![("10", rule(Blocked, None, None))],
                held: Some(vec!["10"]),
                expect: Visibility::Hidden,
            },
            Case {
                name: "individual owner and role ignore: ignore wins, still readable",
                user: owner_user(),
                roles: vec![("10", rule(Ignore, None, None))],
                held: Some(vec!["10"]),
                expect: Visibility::Quiet,
            },
            Case {
                name: "role not held does not apply",
                user: owner_user(),
                roles: vec![("10", rule(Blocked, None, None))],
                held: Some(vec!["11"]),
                expect: Visibility::Normal,
            },
            Case {
                name: "user ignore and role blocked",
                user: Some(rule(Ignore, None, None)),
                roles: vec![("10", rule(Blocked, None, None))],
                held: Some(vec!["10"]),
                expect: Visibility::Hidden,
            },
            Case {
                name: "user blocked with a friendly role",
                user: Some(rule(Blocked, None, None)),
                roles: vec![("10", rule(Normal, Some(OWNER), None))],
                held: Some(vec!["10"]),
                expect: Visibility::Hidden,
            },
            Case {
                name: "unresolved roles with a blocked role rule: closed",
                user: owner_user(),
                roles: vec![("10", rule(Blocked, None, None))],
                held: None,
                expect: Visibility::Hidden,
            },
            Case {
                name: "unresolved roles with only an ignore rule: quiet but readable",
                user: owner_user(),
                roles: vec![("10", rule(Ignore, None, None))],
                held: None,
                expect: Visibility::Quiet,
            },
            Case {
                name: "unresolved roles with only normal role rules",
                user: None,
                roles: vec![("10", rule(Normal, Some(OWNER), None))],
                held: None,
                expect: Visibility::Normal,
            },
            Case {
                name: "unresolved roles, ignore and blocked rules: blocked possible",
                user: None,
                roles: vec![
                    ("10", rule(Ignore, None, None)),
                    ("11", rule(Blocked, None, None)),
                ],
                held: None,
                expect: Visibility::Hidden,
            },
        ];
        for case in cases {
            let users = case.user.map(|rule| ("5", rule));
            let binding = binding(users, case.roles);
            let held: Option<Vec<DiscordId>> =
                case.held.map(|held| held.into_iter().map(id).collect());
            let roles = match &held {
                Some(held) => RoleResolution::Resolved(held),
                None => RoleResolution::Unresolved,
            };
            let decision = binding.judge_author(&id("5"), roles);
            assert_eq!(decision.visibility, case.expect, "{}", case.name);
        }
    }

    #[test]
    fn hidden_authors_carry_no_standing_or_description() {
        let binding = binding([("5", rule(Blocked, Some(OWNER), Some("friend")))], []);
        let decision = binding.judge_author(&id("5"), RoleResolution::Resolved(&[]));
        assert_eq!(decision.standing, DiscordStanding::General);
        assert_eq!(decision.description, None);
    }

    #[test]
    fn standing_prefers_user_then_roles_and_never_promotes_on_conflict() {
        let held = [id("10"), id("11")];
        let resolved = RoleResolution::Resolved(&held);
        let judge = |binding: &DiscordBinding| binding.judge_author(&id("5"), resolved);

        let both_owner = binding(
            [],
            [
                ("10", rule(Normal, Some(OWNER), None)),
                ("11", rule(Normal, Some(OWNER), None)),
            ],
        );
        assert_eq!(judge(&both_owner).standing, OWNER);

        let conflicting = binding(
            [],
            [
                ("10", rule(Normal, Some(OWNER), None)),
                ("11", rule(Normal, Some(DiscordStanding::General), None)),
            ],
        );
        assert_eq!(judge(&conflicting).standing, DiscordStanding::General);

        let user_wins = binding(
            [("5", rule(Normal, Some(DiscordStanding::General), None))],
            [("10", rule(Normal, Some(OWNER), None))],
        );
        assert_eq!(judge(&user_wins).standing, DiscordStanding::General);

        let silent_user = binding(
            [("5", rule(Normal, None, None))],
            [("10", rule(Normal, Some(OWNER), None))],
        );
        assert_eq!(judge(&silent_user).standing, OWNER);

        let unresolved = silent_user.judge_author(&id("5"), RoleResolution::Unresolved);
        assert_eq!(unresolved.standing, DiscordStanding::General);
    }

    #[test]
    fn descriptions_follow_the_same_order_and_drop_on_conflict() {
        let held = [id("10"), id("11")];
        let resolved = RoleResolution::Resolved(&held);
        let agreeing = binding(
            [],
            [
                ("10", rule(Normal, None, Some("maintainer"))),
                ("11", rule(Normal, None, Some("maintainer"))),
            ],
        );
        assert_eq!(
            agreeing
                .judge_author(&id("5"), resolved)
                .description
                .as_deref(),
            Some("maintainer")
        );
        let conflicting = binding(
            [],
            [
                ("10", rule(Normal, None, Some("a"))),
                ("11", rule(Normal, None, Some("b"))),
            ],
        );
        assert_eq!(
            conflicting.judge_author(&id("5"), resolved).description,
            None
        );
        let user = binding(
            [("5", rule(Normal, None, Some("me")))],
            [("10", rule(Normal, None, Some("role")))],
        );
        assert_eq!(
            user.judge_author(&id("5"), resolved).description.as_deref(),
            Some("me")
        );
    }

    #[test]
    fn role_resolution_is_requested_only_when_it_can_matter() {
        let none = binding([], []);
        assert!(!none.requires_role_resolution(&id("5")));
        let with_roles = binding([], [("10", rule(Ignore, None, None))]);
        assert!(with_roles.requires_role_resolution(&id("5")));
        let blocked_by_name = binding(
            [("5", rule(Blocked, None, None))],
            [("10", rule(Ignore, None, None))],
        );
        assert!(!blocked_by_name.requires_role_resolution(&id("5")));
        assert!(blocked_by_name.requires_role_resolution(&id("6")));
    }

    #[test]
    fn only_a_structured_user_mention_of_the_bot_is_direct() {
        let bot = id("300");
        let mention = |users: &[&str], roles: &[&str], everyone| MessageMentions {
            users: users.iter().map(|user| id(user)).collect(),
            roles: roles.iter().map(|role| id(role)).collect(),
            everyone,
        };
        assert!(mention(&["1", "300"], &[], false).directly_mentions(&bot));
        assert!(!mention(&["1"], &["300"], false).directly_mentions(&bot));
        assert!(!mention(&[], &[], true).directly_mentions(&bot));
        assert!(!MessageMentions::default().directly_mentions(&bot));
    }
}
