//! Authenticated dashboard tier.
//!
//! Ordered so `session.role >= required` is the gate predicate; inserting
//! a new tier later means slotting it in at the right ordinal.

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum Role {
    Viewer,
    Mod,
    Owner,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Mod => "mod",
            Role::Owner => "owner",
        }
    }
}
