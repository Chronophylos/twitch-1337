//! User-facing error messages for form re-renders.
//!
//! Handlers that preserve the user's draft on validation failure thread
//! these strings into the template `error` field instead of duplicating
//! per-variant match arms at every call site.

use twitch_1337_core::ai::memory::store::WriteError;
use twitch_1337_core::ping::PingError;

use crate::error::WebError;

/// Maps a domain error to the short message shown in form error banners.
pub trait UserFacing {
    fn user_message(&self) -> String;
}

impl UserFacing for WriteError {
    fn user_message(&self) -> String {
        match self {
            WriteError::Full { limit, actual } => {
                format!("Size in bytes: {actual}. The limit is {limit}.")
            }
            WriteError::ScratchFull => "Scratch is full.".to_owned(),
            WriteError::InvalidSlug => "Enter a valid slug.".to_owned(),
            WriteError::ReservedSlug => "This slug is reserved. Choose another.".to_owned(),
            WriteError::NotOwner => "This scratch file belongs to someone else.".to_owned(),
            WriteError::InvalidField { field } => {
                format!("{field} must fit on one line and contain no control characters.")
            }
            // `Io` should bubble via [`write_error_for_form`], not display.
            WriteError::Io(_) => "Could not save the file.".to_owned(),
        }
    }
}

impl UserFacing for PingError {
    fn user_message(&self) -> String {
        match self {
            PingError::NotFound { name } => format!("The ping “{name}” doesn’t exist."),
            PingError::AlreadyExists { name } => format!("The ping “{name}” already exists."),
            PingError::ReservedCommand { name } => format!("“{name}” is a built-in command."),
            PingError::EmptyName => "Enter a ping name.".to_owned(),
            PingError::InvalidName => {
                "Use only letters, digits, hyphens and underscores in the ping name.".to_owned()
            }
            PingError::ControlChars => {
                "Remove line breaks and other control characters from the template.".to_owned()
            }
            PingError::InvalidMember { .. } => {
                "Use 1–25 lowercase letters, digits or underscores for the username.".to_owned()
            }
            PingError::AlreadyMember { user, .. } => format!("{user} is already a member."),
            PingError::NotMember { user, .. } => format!("{user} is not a member."),
            // Internal failures bubble via [`ping_error_for_form`], not display.
            PingError::Persist(_) => "Could not save the ping changes.".to_owned(),
        }
    }
}

/// `WriteError::Io` bubbles to `WebError::Internal`; other variants become
/// an inline form message.
pub fn write_error_for_form(err: WriteError) -> Result<String, WebError> {
    match err {
        WriteError::Io(e) => Err(WebError::Internal(e)),
        e => Ok(e.user_message()),
    }
}

/// `PingError::Persist` bubbles to `WebError::Internal`; other variants
/// become an inline form message.
pub fn ping_error_for_form(err: PingError) -> Result<String, WebError> {
    match err {
        PingError::Persist(_) => Err(WebError::Internal(eyre::Report::new(err))),
        e => Ok(e.user_message()),
    }
}
