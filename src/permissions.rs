//! Command gating: administrators always pass, otherwise the member needs one of
//! the roles listed in `ALLOWED_ROLES`. An empty list means everyone may use it.

use std::collections::HashSet;
use std::sync::LazyLock;

use serenity::all::{Guild, Member, PartialMember, Permissions, RoleId, UserId};

static ALLOWED_ROLES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    std::env::var("ALLOWED_ROLES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .map(str::to_owned)
        .collect()
});

fn allowed(permissions: Option<Permissions>, roles: &[RoleId], is_admin: bool) -> bool {
    if is_admin || permissions.is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR)) {
        return true;
    }
    if ALLOWED_ROLES.is_empty() {
        return true;
    }
    roles
        .iter()
        .any(|role| ALLOWED_ROLES.contains(&role.get().to_string()))
}

pub fn allowed_member(member: Option<&Member>) -> bool {
    member.is_some_and(|member| allowed(member.permissions, &member.roles, false))
}

/// A request typed into the channel. Discord leaves `PartialMember::permissions`
/// empty for gateway messages, so the administrator flag is computed from the
/// cache by the caller and passed in.
pub fn allowed_requester(member: Option<&PartialMember>, is_admin: bool) -> bool {
    member.is_some_and(|member| allowed(member.permissions, &member.roles, is_admin))
}

/// Whether the requester may use playback controls when a DJ role is
/// configured. Administrators always pass; no configured role means everyone
/// does.
pub fn is_dj_requester(
    member: Option<&PartialMember>,
    dj_role: Option<RoleId>,
    is_admin: bool,
) -> bool {
    match dj_role {
        None => true,
        Some(role) => member.is_some_and(|member| {
            is_admin || member.roles.contains(&role) || has_admin(member.permissions)
        }),
    }
}

/// The same check for a full [`Member`], as slash commands carry one.
pub fn is_dj_member(member: Option<&Member>, dj_role: Option<RoleId>) -> bool {
    match dj_role {
        None => true,
        Some(role) => member.is_some_and(|member| {
            member.roles.contains(&role) || has_admin(member.permissions)
        }),
    }
}

/// Whether the author of a gateway message holds ADMINISTRATOR.
///
/// Discord leaves `PartialMember::permissions` empty on `MESSAGE_CREATE`, but
/// the member's role list is there, and the guild carries its roles. The member
/// cache is checked last: it is only populated for users the bot has seen, since
/// the bot does not request the privileged `GUILD_MEMBERS` intent.
pub fn is_request_admin(
    guild: &Guild,
    member: Option<&PartialMember>,
    user: UserId,
) -> bool {
    if guild.owner_id == user {
        return true;
    }
    let role_has_admin = |role: &RoleId| {
        guild
            .roles
            .get(role)
            .is_some_and(|role| role.permissions.contains(Permissions::ADMINISTRATOR))
    };
    if member.is_some_and(|member| {
        member.roles.iter().any(role_has_admin) || has_admin(member.permissions)
    }) {
        return true;
    }
    // @everyone is not listed in a member's roles.
    if guild
        .roles
        .get(&RoleId::new(guild.id.get()))
        .is_some_and(|role| role.permissions.contains(Permissions::ADMINISTRATOR))
    {
        return true;
    }
    guild
        .members
        .get(&user)
        .is_some_and(|member| guild.member_permissions(member).contains(Permissions::ADMINISTRATOR))
}

fn has_admin(permissions: Option<Permissions>) -> bool {
    permissions.is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
}
