//! The client's role, as every state handle sees it.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::protocol::Role;

/// Set once the server granted a role.
const GRANTED: u8 = 0b10;
/// Set for [`Role::Passive`].
const PASSIVE: u8 = 0b01;

/// The client's effective role: the one the server granted last, or before
/// any grant the one the client asked for.
///
/// The state handles read it to decide whether a write may change anything.
/// It keeps the last grant after a connection ends, so a passive client does
/// not write locally while it is away.
pub(crate) struct RoleCell(AtomicU8);

fn code(role: Role) -> u8 {
    match role {
        Role::Active => 0,
        Role::Passive => PASSIVE,
    }
}

impl RoleCell {
    /// An active role that no server granted yet.
    pub(crate) fn new() -> Self {
        Self(AtomicU8::new(0))
    }

    /// The effective role.
    pub(crate) fn get(&self) -> Role {
        match self.0.load(Ordering::Acquire) & PASSIVE {
            0 => Role::Active,
            _ => Role::Passive,
        }
    }

    /// Whether the effective role is [`Role::Passive`].
    #[inline]
    pub(crate) fn is_passive(&self) -> bool {
        self.0.load(Ordering::Acquire) & PASSIVE != 0
    }

    /// Records that the client asks for `role`. It becomes the effective
    /// role only while no server has granted one.
    pub(crate) fn ask(&self, role: Role) {
        let _ = self
            .0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current & GRANTED == 0).then_some(code(role))
            });
    }

    /// Records the role a server granted.
    pub(crate) fn grant(&self, role: Role) {
        self.0.store(GRANTED | code(role), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_asked_role_counts_until_a_server_grants_one() {
        let cell = RoleCell::new();
        assert_eq!(cell.get(), Role::Active);
        cell.ask(Role::Passive);
        assert_eq!(cell.get(), Role::Passive);
        assert!(cell.is_passive());
        cell.grant(Role::Active);
        assert_eq!(cell.get(), Role::Active);
        // After a grant, asking changes the effective role no more.
        cell.ask(Role::Passive);
        assert_eq!(cell.get(), Role::Active);
        cell.grant(Role::Passive);
        assert_eq!(cell.get(), Role::Passive);
    }
}
