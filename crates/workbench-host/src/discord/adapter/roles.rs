//! What the adapter needs to judge, and to make, one change of a member's one chosen role (ADR 0049
//! §4): the guild's roles with their rank and permissions, the bot and the target as members, the
//! single `PUT`/`DELETE` of that role, and a look at the member afterwards.
//!
//! Nothing here chooses a role or a person: the caller names both from what the owner configured and
//! what the agent read. The judgement is Discord's own rules for who may change whom (the bot needs
//! `MANAGE_ROLES`, the role and the person must rank strictly below the bot's highest role), plus the
//! owner's boundary on whom: a human member who is not the guild owner and does not hold
//! `Administrator` through any role other than the chosen one. The permissions of the chosen role
//! itself, and the channel overwrites, are never an input.

use std::cmp::Reverse;

use config::DiscordId;
use reqwest::Method;
use serde::Deserialize;

use super::{
    DiscordAdapter, PERMISSION_ADMINISTRATOR, POST_ANSWER_BYTES, RawGuild, id, parse,
    permission_bits,
};
use crate::discord::rest::RestError;

const PERMISSION_MANAGE_ROLES: u64 = 1 << 28;
const ROLES_BYTES: usize = 1024 * 1024;
const MAX_ROLES: usize = 250;

/// What became of one role request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleWriteOutcome {
    /// Discord accepted the request.
    Done,
    /// Discord did not act: a limit, a refusal, a failed connection, a gate that said no.
    NotDone(RestError),
    /// Discord may have acted. Nothing is sent again until the owner looks.
    OutcomeUnknown(RestError),
}

/// What the judgement of one change came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleCheck {
    /// The change may be made. `holds`: the member holds the role now.
    Allowed {
        holds: bool,
    },
    Refused,
}

#[derive(Deserialize)]
struct RawRoleInfo {
    id: String,
    position: u64,
    permissions: String,
    #[serde(default)]
    managed: bool,
}

struct RoleInfo {
    id: DiscordId,
    position: u64,
    permissions: u64,
    managed: bool,
}

/// How high a role ranks: a higher `position`, and for the same position the older (smaller)
/// snowflake. `None` is `@everyone`, below every other role.
type Rank = Option<(u64, Reverse<u64>)>;

fn rank_of(role: &RoleInfo) -> Rank {
    Some((
        role.position,
        Reverse(role.id.as_str().parse().unwrap_or(u64::MAX)),
    ))
}

/// What a member's roles come to: the permissions they add up to (`@everyone` included) and the
/// highest rank among them. A role the guild does not list says nothing certain: the answer is
/// then no answer.
fn standing_of(
    everyone: u64,
    roles: &[RoleInfo],
    held: &[DiscordId],
    except: Option<&DiscordId>,
) -> Result<(u64, Rank), RestError> {
    let mut bits = everyone;
    let mut top: Rank = None;
    for role in held.iter().filter(|role| Some(*role) != except) {
        let info = roles
            .iter()
            .find(|info| &info.id == role)
            .ok_or(RestError::Malformed)?;
        bits |= info.permissions;
        top = top.max(rank_of(info));
    }
    Ok((bits, top))
}

/// Whether `bot` may change `role` of `target`, and whether `target` holds it. `held_*` are the
/// members' role IDs. The chosen role does not count towards whether the target is an administrator
/// or how high they rank: a person made an administrator by it alone can still lose it.
#[allow(clippy::too_many_arguments)]
fn judge(
    guild: &DiscordId,
    owner: &DiscordId,
    roles: &[RoleInfo],
    bot: &DiscordId,
    bot_roles: &[DiscordId],
    target: &DiscordId,
    target_is_bot: bool,
    target_roles: &[DiscordId],
    role: &DiscordId,
) -> Result<RoleCheck, RestError> {
    let everyone = roles
        .iter()
        .find(|info| &info.id == guild)
        .ok_or(RestError::Malformed)?
        .permissions;
    // The chosen role must be an ordinary role of the guild.
    let Some(chosen) = roles
        .iter()
        .find(|info| &info.id == role && &info.id != guild)
    else {
        return Ok(RoleCheck::Refused);
    };
    if chosen.managed || target == bot || target == owner || target_is_bot {
        return Ok(RoleCheck::Refused);
    }
    let (bot_bits, bot_top) = standing_of(everyone, roles, bot_roles, None)?;
    let may_manage =
        owner == bot || bot_bits & (PERMISSION_ADMINISTRATOR | PERMISSION_MANAGE_ROLES) != 0;
    if !may_manage || rank_of(chosen) >= bot_top {
        return Ok(RoleCheck::Refused);
    }
    let (target_bits, target_top) = standing_of(everyone, roles, target_roles, Some(role))?;
    if target_bits & PERMISSION_ADMINISTRATOR != 0 || target_top >= bot_top {
        return Ok(RoleCheck::Refused);
    }
    Ok(RoleCheck::Allowed {
        holds: target_roles.contains(role),
    })
}

impl DiscordAdapter {
    async fn guild_view(&self) -> Result<(DiscordId, Vec<RoleInfo>), RestError> {
        let guild: RawGuild = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /guilds/{guild}".into(),
                    Method::GET,
                    format!("/guilds/{}", self.guild),
                    super::PAGE_BYTES,
                ))
                .await?,
        )?;
        let listed: Vec<RawRoleInfo> = parse(
            &self
                .rest
                .execute(self.call(
                    "GET /guilds/{guild}/roles".into(),
                    Method::GET,
                    format!("/guilds/{}/roles", self.guild),
                    ROLES_BYTES,
                ))
                .await?,
        )?;
        if listed.len() > MAX_ROLES {
            return Err(RestError::Malformed);
        }
        let roles = listed
            .into_iter()
            .map(|raw| {
                Ok(RoleInfo {
                    id: id(&raw.id)?,
                    position: raw.position,
                    permissions: permission_bits(&raw.permissions)?,
                    managed: raw.managed,
                })
            })
            .collect::<Result<Vec<_>, RestError>>()?;
        Ok((id(&guild.owner_id)?, roles))
    }

    /// Whether the bot may change `role` of `target` now, and whether `target` holds it, from the
    /// guild's roles and the two members as Discord shows them. Anything that cannot be established
    /// is an error or a refusal, never a yes.
    ///
    /// # Errors
    /// [`RestError`] of a request that could not be answered, [`RestError::Malformed`] for answers
    /// that do not fit together (a role the guild does not list).
    pub async fn role_write_check(
        &self,
        target: &DiscordId,
        role: &DiscordId,
    ) -> Result<RoleCheck, RestError> {
        let (owner, roles) = self.guild_view().await?;
        let Some(bot) = self.member_facts(&self.bot).await? else {
            return Ok(RoleCheck::Refused);
        };
        // Whether the person is held back by a change of ours is no part of what Discord shows, and
        // the look right after a reservation must see them as they are.
        let Some(member) = self.member_facts_unheld(target).await? else {
            return Ok(RoleCheck::Refused);
        };
        judge(
            &self.guild,
            &owner,
            &roles,
            &self.bot,
            &bot.roles,
            target,
            member.bot,
            &member.roles,
            role,
        )
    }

    /// Whether `member` holds `role` now: the look that confirms a change. `None` when Discord
    /// does not know the member.
    ///
    /// # Errors
    /// As [`DiscordAdapter::member_facts`].
    pub async fn member_holds_role(
        &self,
        member: &DiscordId,
        role: &DiscordId,
    ) -> Result<Option<bool>, RestError> {
        Ok(self
            .member_facts_unheld(member)
            .await?
            .map(|facts| facts.roles.contains(role)))
    }

    /// Give `member` the one role `role` (`assigned`), or take it away: a single request that
    /// touches no other role of the member, never retried. The caller has already reserved the
    /// attempt in its ledger, so that a crash after this call starts still counts as an attempt of
    /// unknown outcome. `gate` is asked after the credential check and right before the request
    /// leaves; a refusal is an unsent [`RoleWriteOutcome::NotDone`].
    pub async fn set_member_role_gated(
        &self,
        member: &DiscordId,
        role: &DiscordId,
        assigned: bool,
        gate: &(dyn Fn() -> bool + Send + Sync),
    ) -> RoleWriteOutcome {
        let (method, route) = if assigned {
            (Method::PUT, "PUT /guilds/{guild}/members/{id}/roles/{role}")
        } else {
            (
                Method::DELETE,
                "DELETE /guilds/{guild}/members/{id}/roles/{role}",
            )
        };
        let mut call = self.call(
            route.into(),
            method,
            format!("/guilds/{}/members/{member}/roles/{role}", self.guild),
            POST_ANSWER_BYTES,
        );
        call.success_body_optional = true;
        match self.rest.execute_gated(call, Some(gate)).await {
            Ok(_) => RoleWriteOutcome::Done,
            Err(error) if error.may_have_been_applied() => RoleWriteOutcome::OutcomeUnknown(error),
            Err(error) => RoleWriteOutcome::NotDone(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).unwrap()
    }

    fn role(role: &str, position: u64, permissions: u64) -> RoleInfo {
        RoleInfo {
            id: id(role),
            position,
            permissions,
            managed: false,
        }
    }

    const MANAGE: u64 = PERMISSION_MANAGE_ROLES;

    /// The guild `100` (owner `1`): `@everyone`, the chosen role `20` at 2, a moderator role `30` at
    /// 5, an administrator role `40` at 3, and the bot's role `50` at 9 with `MANAGE_ROLES`.
    fn guild() -> Vec<RoleInfo> {
        vec![
            role("100", 0, 0),
            role("20", 2, PERMISSION_ADMINISTRATOR),
            role("30", 5, 0),
            role("40", 3, PERMISSION_ADMINISTRATOR),
            role("50", 9, MANAGE),
        ]
    }

    fn check(target_roles: &[&str], target_is_bot: bool, target: &str) -> RoleCheck {
        let roles: Vec<DiscordId> = target_roles.iter().map(|r| id(r)).collect();
        judge(
            &id("100"),
            &id("1"),
            &guild(),
            &id("300"),
            &[id("50")],
            &id(target),
            target_is_bot,
            &roles,
            &id("20"),
        )
        .unwrap()
    }

    #[test]
    fn an_ordinary_member_may_be_given_or_released_of_the_chosen_role() {
        assert_eq!(check(&[], false, "5"), RoleCheck::Allowed { holds: false });
        assert_eq!(
            check(&["30"], false, "5"),
            RoleCheck::Allowed { holds: false }
        );
        assert_eq!(
            check(&["20", "30"], false, "5"),
            RoleCheck::Allowed { holds: true }
        );
    }

    #[test]
    fn a_person_who_is_an_administrator_by_the_chosen_role_alone_can_still_lose_it() {
        // The chosen role carries `Administrator`; without it the member is nobody special.
        assert_eq!(
            check(&["20"], false, "5"),
            RoleCheck::Allowed { holds: true }
        );
    }

    #[test]
    fn who_may_not_be_changed() {
        // Another role makes them an administrator, the guild owner, the bot itself, another bot.
        assert_eq!(check(&["40"], false, "5"), RoleCheck::Refused);
        assert_eq!(check(&[], false, "1"), RoleCheck::Refused);
        assert_eq!(check(&[], false, "300"), RoleCheck::Refused);
        assert_eq!(check(&[], true, "6"), RoleCheck::Refused);
        // As high as the bot, or higher.
        assert_eq!(check(&["50"], false, "5"), RoleCheck::Refused);
    }

    #[test]
    fn the_role_and_the_bot_have_to_fit_together() {
        let go = |bot_roles: &[&str], role_id: &str, roles: Vec<RoleInfo>| {
            let held: Vec<DiscordId> = bot_roles.iter().map(|r| id(r)).collect();
            judge(
                &id("100"),
                &id("1"),
                &roles,
                &id("300"),
                &held,
                &id("5"),
                false,
                &[],
                &id(role_id),
            )
            .unwrap()
        };
        // No `MANAGE_ROLES`: the bot's role is not allowed to manage.
        let mut weak = guild();
        weak[4].permissions = 0;
        assert_eq!(go(&["50"], "20", weak), RoleCheck::Refused);
        // The role is as high as, or higher than, the bot's highest.
        assert_eq!(
            go(&["30"], "20", {
                let mut roles = guild();
                roles[2].permissions = MANAGE;
                roles
            }),
            RoleCheck::Allowed { holds: false }
        );
        assert_eq!(
            go(&["20"], "30", {
                let mut roles = guild();
                roles[1].permissions = MANAGE;
                roles
            }),
            RoleCheck::Refused
        );
        // `@everyone`, a managed role and a role the guild does not have.
        assert_eq!(go(&["50"], "100", guild()), RoleCheck::Refused);
        assert_eq!(go(&["50"], "99", guild()), RoleCheck::Refused);
        let mut managed = guild();
        managed[1].managed = true;
        assert_eq!(go(&["50"], "20", managed), RoleCheck::Refused);
        // A bot with no role is not above anything.
        assert_eq!(go(&[], "20", guild()), RoleCheck::Refused);
    }

    #[test]
    fn the_same_position_is_ordered_by_the_older_role_and_a_tie_is_not_below() {
        let mut roles = guild();
        // The bot's role 50 and the chosen role 20 stand at the same position: the older (20) is higher.
        roles[1].position = 9;
        let verdict = judge(
            &id("100"),
            &id("1"),
            &roles,
            &id("300"),
            &[id("50")],
            &id("5"),
            false,
            &[],
            &id("20"),
        )
        .unwrap();
        assert_eq!(verdict, RoleCheck::Refused);
    }

    #[test]
    fn a_role_the_guild_does_not_list_is_no_answer() {
        let held = [id("77")];
        assert!(matches!(
            judge(
                &id("100"),
                &id("1"),
                &guild(),
                &id("300"),
                &[id("50")],
                &id("5"),
                false,
                &held,
                &id("20"),
            ),
            Err(RestError::Malformed)
        ));
    }
}
