//! Command gating: administrators always pass, otherwise the member needs one of
//! the roles listed in `ALLOWED_ROLES`. An empty list means everyone may use it.

use std::collections::HashSet;
use std::sync::LazyLock;

use serenity::all::{Member, PartialMember, Permissions, RoleId};

static ALLOWED_ROLES: LazyLock<HashSet<String>> = LazyLock::new(|| {
    std::env::var("ALLOWED_ROLES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .map(str::to_owned)
        .collect()
});

fn allowed(permissions: Option<Permissions>, roles: &[RoleId]) -> bool {
    if permissions.is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR)) {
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
    member.is_some_and(|member| allowed(member.permissions, &member.roles))
}

pub fn allowed_partial(member: Option<&PartialMember>) -> bool {
    member.is_some_and(|member| allowed(member.permissions, &member.roles))
}
