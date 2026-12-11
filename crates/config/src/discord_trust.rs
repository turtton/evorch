//! Who may be notified, read and replied to, decided from the owner's rules only
//! (ADR 0047 §4). These are pure functions of a binding and a message's structured
//! author data; display names, message text, mentioned roles, server ownership and
//! `Administrator` are not inputs, so they cannot influence the result.

use std::collections::{BTreeMap, BTreeSet};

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
        (!self.roles.is_empty() || self.quarantine_role_id.is_some())
            && self
                .users
                .get(author)
                .is_none_or(|rule| rule.visibility != DiscordVisibility::Blocked)
    }

    /// Judge an author by `blocked` > `ignore` > normal over every applicable rule, and
    /// take standing and description from the user's rule, then the roles', then default.
    ///
    /// Every member holds `@everyone` (the role whose ID is the guild's) although Discord
    /// does not list it among a member's roles, so a resolved member is judged by that
    /// rule too, whatever the member answer contained.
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
                    .filter(|(id, _)| held.contains(id) || **id == self.guild_id)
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
        // The role the owner chose for the agent to give and take away is an `ignore` rule of this
        // binding whether or not the owner wrote a rule for it; roles that could not be resolved
        // might include it. A `blocked` rule for the same role still wins (the maximum), and the
        // chosen role says nothing of standing or note.
        let strongest = match (&self.quarantine_role_id, roles) {
            (Some(chosen), RoleResolution::Resolved(held)) if held.contains(chosen) => {
                strongest.max(DiscordVisibility::Ignore)
            }
            (Some(_), RoleResolution::Unresolved) => strongest.max(DiscordVisibility::Ignore),
            _ => strongest,
        };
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

/// The roles of one guild in the order Discord ranks them (ADR 0049 §2). Only the guild's
/// own role list and the member's role IDs are inputs: names, the order the REST answer
/// came in, a self description and mentioned roles are not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuildRoleOrder {
    guild: DiscordId,
    positions: BTreeMap<DiscordId, u64>,
}

/// The highest role of a member, the one role that may be shown for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopRole {
    /// The highest of the roles the member holds.
    Role(DiscordId),
    /// The member holds no role but `@everyone`, the lowest of all.
    Everyone,
    /// Not decided: the member or the guild's roles could not be resolved, or the member
    /// holds a role the guild's list does not contain. Nothing is guessed.
    Unknown,
}

impl GuildRoleOrder {
    /// `roles` are the guild's roles with Discord's `position`. `@everyone` (the role whose
    /// ID is the guild's) may be listed and its position is ignored: it is the lowest.
    /// `None` when a role is listed twice, because then the list cannot be trusted.
    pub fn new(
        guild: DiscordId,
        roles: impl IntoIterator<Item = (DiscordId, u64)>,
    ) -> Option<Self> {
        let mut positions = BTreeMap::new();
        for (id, position) in roles {
            if id == guild {
                continue;
            }
            if positions.insert(id, position).is_some() {
                return None;
            }
        }
        Some(Self { guild, positions })
    }

    pub fn guild(&self) -> &DiscordId {
        &self.guild
    }

    /// The highest of `held` (the member's role IDs). A higher `position` wins; the same
    /// position is ordered by Discord's ID rule, where the older (smaller) snowflake ranks
    /// higher. `@everyone` is below every other role whatever its position.
    pub fn top_role(&self, held: &[DiscordId]) -> TopRole {
        let mut top: Option<(&DiscordId, u64)> = None;
        for id in held.iter().filter(|id| **id != self.guild) {
            let Some(position) = self.positions.get(id).copied() else {
                return TopRole::Unknown;
            };
            let outranks = top.is_none_or(|(best, best_position)| {
                position > best_position
                    || position == best_position && snowflake(id) < snowflake(best)
            });
            if outranks {
                top = Some((id, position));
            }
        }
        match top {
            Some((id, _)) => TopRole::Role(id.clone()),
            None => TopRole::Everyone,
        }
    }
}

/// Valid by construction: `DiscordId` only holds a non-zero decimal that fits a `u64`.
fn snowflake(id: &DiscordId) -> u64 {
    id.as_str().parse().unwrap_or(u64::MAX)
}

/// An author judged for visibility over every role they hold, and presented by the one
/// highest role. Visibility never depends on the ranking; the ranking only picks whose
/// standing and note describe the author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedDecision {
    pub decision: TrustDecision,
    /// [`TopRole::Unknown`] whenever the author is hidden: a hidden author has nothing to show.
    pub top_role: TopRole,
}

impl DiscordBinding {
    /// [`DiscordBinding::judge_author`] for visibility, and the owner's presentation rule
    /// for what describes the author: the user's own rule first, then the rule of the one
    /// highest role (not of a lower role that has a rule), then the general default. A
    /// member that cannot be resolved, or has no known top role, is described by the
    /// user's rule alone.
    pub fn judge_author_ranked(
        &self,
        author: &DiscordId,
        roles: RoleResolution<'_>,
        order: Option<&GuildRoleOrder>,
    ) -> RankedDecision {
        let judged = self.judge_author(author, roles);
        if !judged.visibility.can_read() {
            return RankedDecision {
                decision: judged,
                top_role: TopRole::Unknown,
            };
        }
        let top_role = match (roles, order) {
            (RoleResolution::Resolved(held), Some(order)) if order.guild() == &self.guild_id => {
                order.top_role(held)
            }
            _ => TopRole::Unknown,
        };
        let user = self.users.get(author);
        let top_rule = match &top_role {
            TopRole::Role(id) => self.roles.get(id),
            TopRole::Everyone => self.roles.get(&self.guild_id),
            TopRole::Unknown => None,
        };
        let standing = user
            .and_then(|rule| rule.standing)
            .or_else(|| top_rule.and_then(|rule| rule.standing))
            .unwrap_or(DiscordStanding::General);
        let description = user
            .and_then(|rule| rule.note.clone())
            .or_else(|| top_rule.and_then(|rule| rule.note.clone()));
        RankedDecision {
            decision: TrustDecision {
                visibility: judged.visibility,
                standing,
                description,
            },
            top_role,
        }
    }
}

/// One person a public thread comes from: who started it, and the author of the message it
/// was started from, when there is one in the parent. `roles` is `None` when the member could
/// not be resolved (not a member any more, or Discord would not say).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginAuthor {
    pub author: DiscordId,
    pub kind: crate::discord_contract::AuthorKind,
    pub roles: Option<Vec<DiscordId>>,
}

/// Where a public thread comes from (ADR 0049 §3). The two may be different people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadOrigin {
    pub creator: OriginAuthor,
    pub starter: Option<OriginAuthor>,
}

/// How far a thread may be shown, judged from everyone it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadJudgement {
    /// The least visible of the origins: one blocked origin hides the thread, one ignored
    /// origin keeps it from being notified or counted but leaves it readable.
    pub visibility: Visibility,
    /// The creator's one highest role; [`TopRole::Unknown`] unless the thread may be shown.
    pub creator_top_role: TopRole,
}

impl DiscordBinding {
    /// The visibility of a thread from its origins, by `blocked > ignore > normal` over every
    /// rule of every origin. An origin that is not a human, or is the bot itself, hides the
    /// thread: its posts are not there for the agent either.
    pub fn judge_thread(
        &self,
        origin: &ThreadOrigin,
        order: Option<&GuildRoleOrder>,
    ) -> ThreadJudgement {
        let hidden = ThreadJudgement {
            visibility: Visibility::Hidden,
            creator_top_role: TopRole::Unknown,
        };
        if !self.enabled {
            return hidden;
        }
        let mut visibility = Visibility::Normal;
        let mut creator_top_role = TopRole::Unknown;
        for (index, person) in std::iter::once(&origin.creator)
            .chain(origin.starter.iter())
            .enumerate()
        {
            if person.kind != crate::discord_contract::AuthorKind::Human
                || person.author == self.bot_user_id
            {
                return hidden;
            }
            let resolution = match &person.roles {
                Some(roles) => RoleResolution::Resolved(roles),
                None => RoleResolution::Unresolved,
            };
            let ranked = self.judge_author_ranked(&person.author, resolution, order);
            visibility = visibility.min(ranked.decision.visibility);
            if index == 0 {
                creator_top_role = ranked.top_role;
            }
        }
        if visibility == Visibility::Hidden {
            return hidden;
        }
        ThreadJudgement {
            visibility,
            creator_top_role,
        }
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
            discover_public_threads: false,
            thread_auto_reply: false,
            lead_thread: None,
            quarantine_role_id: None,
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

    fn order(guild: &str, roles: &[(&str, u64)]) -> GuildRoleOrder {
        GuildRoleOrder::new(id(guild), roles.iter().map(|(role, pos)| (id(role), *pos)))
            .expect("a role list without duplicates")
    }

    fn ids(list: &[&str]) -> Vec<DiscordId> {
        list.iter().map(|role| id(role)).collect()
    }

    #[test]
    fn the_top_role_is_discords_highest_and_differs_per_guild() {
        // One user holds two roles in each of two guilds. Role IDs are unique across Discord,
        // so each guild has its own, and each ranks its own roles differently.
        let held_first = ids(&["10", "11"]);
        let held_second = ids(&["20", "21"]);
        let first = order("100", &[("10", 5), ("11", 2)]);
        let second = order("101", &[("20", 1), ("21", 7)]);
        assert_eq!(first.top_role(&held_first), TopRole::Role(id("10")));
        assert_eq!(second.top_role(&held_second), TopRole::Role(id("21")));
        // The member answer's own order is not a ranking.
        let reversed = ids(&["11", "10"]);
        assert_eq!(first.top_role(&reversed), TopRole::Role(id("10")));
        // A role of another guild cannot be placed by this guild's list.
        assert_eq!(first.top_role(&held_second), TopRole::Unknown);

        // A reordering of the guild's roles changes the answer at once.
        let moved = order("100", &[("10", 1), ("11", 2)]);
        assert_eq!(moved.top_role(&held_first), TopRole::Role(id("11")));

        // The owner's rule of each guild picks the standing of that guild's top role.
        let mut in_first = binding(
            [],
            [
                ("10", rule(Normal, Some(OWNER), Some("first"))),
                ("11", rule(Normal, Some(DiscordStanding::General), None)),
            ],
        );
        in_first.guild_id = id("100");
        let mut in_second = binding(
            [],
            [
                ("20", rule(Normal, Some(OWNER), Some("second"))),
                ("21", rule(Normal, Some(DiscordStanding::General), None)),
            ],
        );
        in_second.guild_id = id("101");
        let shown = in_first.judge_author_ranked(
            &id("5"),
            RoleResolution::Resolved(&held_first),
            Some(&first),
        );
        assert_eq!(shown.top_role, TopRole::Role(id("10")));
        assert_eq!(shown.decision.standing, OWNER);
        assert_eq!(shown.decision.description.as_deref(), Some("first"));
        let other = in_second.judge_author_ranked(
            &id("5"),
            RoleResolution::Resolved(&held_second),
            Some(&second),
        );
        assert_eq!(other.top_role, TopRole::Role(id("21")));
        assert_eq!(other.decision.standing, DiscordStanding::General);
        assert_eq!(other.decision.description, None);
    }

    #[test]
    fn the_same_position_goes_to_the_older_role_and_everyone_is_always_last() {
        let tied = order("100", &[("30", 4), ("20", 4), ("40", 4)]);
        for held in [["30", "20", "40"], ["40", "30", "20"], ["20", "40", "30"]] {
            assert_eq!(tied.top_role(&ids(&held)), TopRole::Role(id("20")));
        }
        // "Older" is the smaller number, not the shorter or lexicographically first text.
        let digits = order("100", &[("9", 4), ("10", 4), ("123456789012", 4)]);
        for held in [["9", "10", "123456789012"], ["123456789012", "10", "9"]] {
            assert_eq!(digits.top_role(&ids(&held)), TopRole::Role(id("9")));
        }
        // `@everyone` is the role whose ID is the guild's; even listed at a high position,
        // or named among the member's roles, it ranks below any other role.
        let with_everyone = order("100", &[("100", 99), ("10", 0)]);
        assert_eq!(
            with_everyone.top_role(&ids(&["100", "10"])),
            TopRole::Role(id("10"))
        );
        assert_eq!(with_everyone.top_role(&ids(&[])), TopRole::Everyone);
        assert_eq!(with_everyone.top_role(&ids(&["100"])), TopRole::Everyone);
    }

    #[test]
    fn a_role_that_cannot_be_placed_leaves_the_top_role_undecided() {
        let known = order("100", &[("10", 5)]);
        assert_eq!(known.top_role(&ids(&["10", "11"])), TopRole::Unknown);
        assert!(
            GuildRoleOrder::new(id("100"), [(id("10"), 1), (id("10"), 2)]).is_none(),
            "a role listed twice makes the whole list untrustworthy"
        );
        let bound = binding([], [("10", rule(Normal, Some(OWNER), Some("maintainer")))]);
        let held = ids(&["10"]);
        let unplaced = ids(&["10", "11"]);
        for (roles, order) in [
            (RoleResolution::Unresolved, Some(&known)),
            (RoleResolution::Resolved(&held), None),
            (RoleResolution::Resolved(&unplaced), Some(&known)),
        ] {
            let ranked = bound.judge_author_ranked(&id("5"), roles, order);
            assert_eq!(ranked.top_role, TopRole::Unknown);
            assert_eq!(ranked.decision.standing, DiscordStanding::General);
            assert_eq!(ranked.decision.description, None);
            assert_eq!(ranked.decision.visibility, Visibility::Normal);
        }
        // An order of another guild is not applied to this binding.
        let elsewhere = order("999", &[("10", 5)]);
        let foreign =
            bound.judge_author_ranked(&id("5"), RoleResolution::Resolved(&held), Some(&elsewhere));
        assert_eq!(foreign.top_role, TopRole::Unknown);
    }

    #[test]
    fn a_lower_role_still_blocks_and_the_owner_cannot_override_it() {
        let order = order("100", &[("10", 9), ("11", 1)]);
        let held = ids(&["10", "11"]);
        let resolved = RoleResolution::Resolved(&held);
        let judge = |binding: &DiscordBinding| {
            binding.judge_author_ranked(&id("5"), resolved, Some(&order))
        };

        // The top role is friendly and the user is the owner; the lower role is blocked.
        let blocked_below = binding(
            [("5", rule(Normal, Some(OWNER), Some("me")))],
            [
                ("10", rule(Normal, Some(OWNER), Some("maintainer"))),
                ("11", rule(Blocked, None, None)),
            ],
        );
        let hidden = judge(&blocked_below);
        assert_eq!(hidden.decision.visibility, Visibility::Hidden);
        assert_eq!(hidden.decision.standing, DiscordStanding::General);
        assert_eq!(hidden.decision.description, None);
        assert_eq!(hidden.top_role, TopRole::Unknown);

        // A lower ignore keeps the author readable and described by the top role.
        let ignored_below = binding(
            [],
            [
                ("10", rule(Normal, Some(OWNER), Some("maintainer"))),
                ("11", rule(Ignore, None, None)),
            ],
        );
        let quiet = judge(&ignored_below);
        assert_eq!(quiet.decision.visibility, Visibility::Quiet);
        assert_eq!(quiet.decision.standing, OWNER);
        assert_eq!(quiet.top_role, TopRole::Role(id("10")));

        // Only the top role's own rule describes the author: a lower role's standing is not
        // borrowed, and the user's rule comes before the top role's.
        let silent_top = binding(
            [],
            [
                ("10", rule(Normal, None, None)),
                ("11", rule(Normal, Some(OWNER), Some("below"))),
            ],
        );
        let silent = judge(&silent_top);
        assert_eq!(silent.decision.standing, DiscordStanding::General);
        assert_eq!(silent.decision.description, None);
        let user_first = binding(
            [(
                "5",
                rule(Normal, Some(DiscordStanding::General), Some("me")),
            )],
            [("10", rule(Normal, Some(OWNER), Some("maintainer")))],
        );
        let own = judge(&user_first);
        assert_eq!(own.decision.standing, DiscordStanding::General);
        assert_eq!(own.decision.description.as_deref(), Some("me"));
    }

    #[test]
    fn everyone_applies_to_every_resolved_member_though_discord_does_not_list_it() {
        // The binding's guild is 100, so role 100 is `@everyone`. The member answers below
        // never contain it.
        let judge = |roles: &[(&'static str, DiscordRule)], held: Option<&[&str]>| {
            let bound = binding(
                [("5", rule(Normal, Some(OWNER), Some("me")))],
                roles.to_vec(),
            );
            let held: Option<Vec<DiscordId>> = held.map(ids);
            let resolution = match &held {
                Some(held) => RoleResolution::Resolved(held),
                None => RoleResolution::Unresolved,
            };
            bound.judge_author(&id("5"), resolution)
        };
        let blocked = [("100", rule(Blocked, None, None))];
        let ignored = [("100", rule(Ignore, None, None))];
        for held in [Some(&[][..]), Some(&["10"][..]), None] {
            // Not even the owner's own standing for the user lifts a block on everyone.
            let hidden = judge(&blocked, held);
            assert_eq!(hidden.visibility, Visibility::Hidden, "{held:?}");
            assert_eq!(hidden.standing, DiscordStanding::General);
            assert_eq!(hidden.description, None);
            assert_eq!(
                judge(&ignored, held).visibility,
                Visibility::Quiet,
                "{held:?}"
            );
        }
        // A rule keyed by another guild's ID is not this guild's `@everyone`.
        let elsewhere = [("101", rule(Blocked, None, None))];
        assert_eq!(
            judge(&elsewhere, Some(&[][..])).visibility,
            Visibility::Normal
        );
        // The stronger of everyone's and a held role's rule wins either way round.
        let mixed = [
            ("100", rule(Normal, None, None)),
            ("10", rule(Blocked, None, None)),
        ];
        assert_eq!(
            judge(&mixed, Some(&["10"][..])).visibility,
            Visibility::Hidden
        );

        // The ranked judgement agrees on visibility, and describes a member who holds no
        // other role by the `@everyone` rule when the user has none of their own.
        let order = order("100", &[("10", 5)]);
        let ranked = |bound: &DiscordBinding, held: &[DiscordId]| {
            bound.judge_author_ranked(&id("6"), RoleResolution::Resolved(held), Some(&order))
        };
        let hidden = ranked(&binding([], blocked.clone()), &[]);
        assert_eq!(hidden.decision.visibility, Visibility::Hidden);
        assert_eq!(hidden.top_role, TopRole::Unknown);
        let described = ranked(
            &binding([], [("100", rule(Normal, Some(OWNER), Some("everyone")))]),
            &[],
        );
        assert_eq!(described.top_role, TopRole::Everyone);
        assert_eq!(described.decision.standing, OWNER);
        assert_eq!(described.decision.description.as_deref(), Some("everyone"));
    }

    fn human(author: &str, roles: Option<&[&str]>) -> OriginAuthor {
        OriginAuthor {
            author: id(author),
            kind: crate::discord_contract::AuthorKind::Human,
            roles: roles.map(ids),
        }
    }

    #[test]
    fn a_thread_is_as_visible_as_the_least_visible_person_it_comes_from() {
        let rules = binding(
            [
                ("6", rule(Ignore, None, None)),
                ("7", rule(Blocked, None, None)),
            ],
            [
                ("10", rule(Ignore, None, None)),
                ("11", rule(Blocked, None, None)),
            ],
        );
        let judged = |creator: OriginAuthor, starter: Option<OriginAuthor>| {
            rules
                .judge_thread(&ThreadOrigin { creator, starter }, None)
                .visibility
        };
        let normal = || human("5", Some(&[]));
        assert_eq!(judged(normal(), None), Visibility::Normal);
        assert_eq!(judged(normal(), Some(normal())), Visibility::Normal);
        // The creator and the author of the message the thread was started from differ: either one
        // alone lowers the thread, whichever it is, and blocked beats ignore across the two.
        assert_eq!(
            judged(normal(), Some(human("6", Some(&[])))),
            Visibility::Quiet
        );
        assert_eq!(
            judged(human("6", Some(&[])), Some(normal())),
            Visibility::Quiet
        );
        assert_eq!(
            judged(normal(), Some(human("7", Some(&[])))),
            Visibility::Hidden
        );
        assert_eq!(
            judged(human("7", Some(&[])), Some(normal())),
            Visibility::Hidden
        );
        assert_eq!(
            judged(human("6", Some(&[])), Some(human("7", Some(&[])))),
            Visibility::Hidden
        );
        assert_eq!(
            judged(normal(), Some(human("5", Some(&["10"])))),
            Visibility::Quiet,
            "a role of the starter counts"
        );
        assert_eq!(
            judged(human("5", Some(&["10", "11"])), None),
            Visibility::Hidden
        );
        // A role that cannot be resolved may carry a block: neither person may be unresolved.
        assert_eq!(judged(normal(), Some(human("5", None))), Visibility::Hidden);
        assert_eq!(judged(human("5", None), None), Visibility::Hidden);
    }

    #[test]
    fn a_thread_of_a_bot_the_bot_itself_or_a_disabled_binding_is_hidden() {
        let rules = binding([], []);
        let origin = |creator: OriginAuthor| ThreadOrigin {
            creator,
            starter: None,
        };
        let mut bot = human("5", Some(&[]));
        bot.kind = crate::discord_contract::AuthorKind::Bot;
        assert_eq!(
            rules.judge_thread(&origin(bot), None).visibility,
            Visibility::Hidden
        );
        assert_eq!(
            rules
                .judge_thread(&origin(human("300", Some(&[]))), None)
                .visibility,
            Visibility::Hidden
        );
        let mut webhook_starter = origin(human("5", Some(&[])));
        let mut starter = human("6", Some(&[]));
        starter.kind = crate::discord_contract::AuthorKind::Webhook;
        webhook_starter.starter = Some(starter);
        assert_eq!(
            rules.judge_thread(&webhook_starter, None).visibility,
            Visibility::Hidden
        );
        let mut off = binding([], []);
        off.enabled = false;
        assert_eq!(
            off.judge_thread(&origin(human("5", Some(&[]))), None)
                .visibility,
            Visibility::Hidden
        );
    }

    #[test]
    fn the_creators_top_role_is_the_creators_and_differs_per_guild() {
        // One person holds two roles in each of two guilds, with different role IDs in each.
        let creator = |held: &[&str]| ThreadOrigin {
            creator: human("5", Some(held)),
            starter: Some(human("6", Some(&["20"]))),
        };
        let guild_a = binding([], []);
        let order_a = order("100", &[("10", 3), ("11", 9)]);
        let found = guild_a.judge_thread(&creator(&["10", "11"]), Some(&order_a));
        assert_eq!(found.creator_top_role, TopRole::Role(id("11")));
        let mut guild_b = binding([], []);
        guild_b.guild_id = id("101");
        let order_b = order("101", &[("20", 9), ("21", 1)]);
        let found = guild_b.judge_thread(&creator(&["21"]), Some(&order_b));
        assert_eq!(
            found.creator_top_role,
            TopRole::Role(id("21")),
            "not the starter's"
        );
        let none = guild_b.judge_thread(&creator(&[]), Some(&order_b));
        assert_eq!(none.creator_top_role, TopRole::Everyone);
        let unranked = guild_b.judge_thread(&creator(&["21"]), None);
        assert_eq!(unranked.creator_top_role, TopRole::Unknown);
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

    // Given: a binding that chose a role for the agent to give and take away, with no rule of the
    //        owner for it
    // When: authors who hold it, do not hold it, or cannot be resolved are judged
    // Then: whoever holds it is quiet (readable, never notified) without any `roles.<id>` rule, an
    //       unresolved author might hold it, the owner's `blocked` for the same role still hides, and
    //       the chosen role says nothing of standing or note
    #[test]
    fn the_chosen_role_is_an_ignore_rule_of_its_binding_only() {
        let mut chosen = binding([], []);
        chosen.quarantine_role_id = Some(id("20"));
        let verdict = |binding: &DiscordBinding, held: &[&str]| {
            let held: Vec<DiscordId> = held.iter().map(|role| id(role)).collect();
            binding.judge_author(&id("5"), RoleResolution::Resolved(&held))
        };
        assert_eq!(verdict(&chosen, &["20"]).visibility, Visibility::Quiet);
        assert_eq!(
            verdict(&chosen, &["20", "30"]).visibility,
            Visibility::Quiet
        );
        assert_eq!(verdict(&chosen, &["30"]).visibility, Visibility::Normal);
        assert_eq!(verdict(&chosen, &[]).visibility, Visibility::Normal);
        assert_eq!(
            chosen
                .judge_author(&id("5"), RoleResolution::Unresolved)
                .visibility,
            Visibility::Quiet,
            "an author whose roles are unknown might hold it"
        );
        assert!(chosen.requires_role_resolution(&id("5")));
        // Another binding that does not choose it, or has no rule for it, is not affected.
        assert_eq!(
            verdict(&binding([], []), &["20"]).visibility,
            Visibility::Normal
        );
        assert!(!binding([], []).requires_role_resolution(&id("5")));
        // The owner's `blocked` for the same role wins, and standing and note are the owner's own.
        let mut both = binding([], [("20", rule(Blocked, None, None))]);
        both.quarantine_role_id = Some(id("20"));
        assert_eq!(verdict(&both, &["20"]).visibility, Visibility::Hidden);
        let mut noted = binding(
            [("5", rule(Normal, Some(OWNER), Some("the owner's friend")))],
            [(
                "20",
                rule(Ignore, Some(DiscordStanding::General), Some("on the role")),
            )],
        );
        noted.quarantine_role_id = Some(id("20"));
        let found = verdict(&noted, &["20"]);
        assert_eq!(found.visibility, Visibility::Quiet);
        assert_eq!(found.standing, OWNER);
        assert_eq!(found.description.as_deref(), Some("the owner's friend"));
        let plain = verdict(&chosen, &["20"]);
        assert_eq!(
            (plain.standing, plain.description),
            (DiscordStanding::General, None)
        );
    }

    #[test]
    fn choosing_replacing_or_dropping_the_role_changes_the_policy_and_nothing_else_does() {
        let plain = binding([], []);
        let mut chosen = plain.clone();
        chosen.quarantine_role_id = Some(id("20"));
        let mut replaced = plain.clone();
        replaced.quarantine_role_id = Some(id("21"));
        assert_ne!(plain.policy_fingerprint(), chosen.policy_fingerprint());
        assert_ne!(chosen.policy_fingerprint(), replaced.policy_fingerprint());
        assert_eq!(
            plain.connection_fingerprint(),
            chosen.connection_fingerprint()
        );
        assert!(chosen.rules_for_role(&id("20")));
        assert!(!chosen.rules_for_role(&id("21")));
        assert!(
            binding([], [("21", rule(Ignore, None, None))]).rules_for_role(&id("21")),
            "a rule of the owner counts as one"
        );
        // Only a rule that quiets somebody (or the chosen role) quiets the binding; a standing or a
        // note alone leaves visibility normal.
        assert!(chosen.quiets_role(&id("20")));
        assert!(!chosen.quiets_role(&id("21")));
        assert!(binding([], [("21", rule(Ignore, None, None))]).quiets_role(&id("21")));
        assert!(binding([], [("21", rule(Blocked, None, None))]).quiets_role(&id("21")));
        let normal = binding([], [("21", rule(Normal, Some(OWNER), Some("a note")))]);
        assert!(normal.rules_for_role(&id("21")));
        assert!(!normal.quiets_role(&id("21")));
    }
}
