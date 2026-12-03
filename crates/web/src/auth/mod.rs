//! Web auth: OAuth + session + CSRF + role-gate plumbing.
//!
//! Module map:
//! - [`session`]: in-memory session table (TTL + sliding refresh)
//! - [`csrf`]: hex-encoded double-submit token helpers
//! - [`role_check`]: hidden_admins → broadcaster → Twitch moderated channels (user token)
//! - [`routes`]: login / callback / logout handlers + middleware

pub mod csrf;
pub mod role;
pub mod role_check;
pub mod session;

pub(crate) mod routes;

pub use role::Role;
pub use routes::{
    CSRF_COOKIE, OAuthCtx, SID_COOKIE, auth_router, require_mod, require_owner, require_role,
    viewer_method_guard,
};
