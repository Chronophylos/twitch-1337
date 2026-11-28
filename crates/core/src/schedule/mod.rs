//! Schedule data model and runtime state.
//!
//! `Schedule` rows live in `settings.ron`; `ScheduleRuntime` lives in a
//! sibling `schedule_runtime.ron` (runtime state only, not config).
//! Runtime counters are keyed by schedule name and pruned when a schedule is
//! deleted, so a rename starts from zero.
//!
//! Intervals are counted from Berlin midnight on the wall clock. The 24 h
//! interval cap and the "at least one slot inside the active window" check
//! run on save only, so an older file still loads.

mod interval_serde;
mod model;
mod runtime;
mod trigger;
mod weekday;

pub use model::Schedule;
pub use runtime::{ScheduleRuntime, ScheduleRuntimeStore};
pub use trigger::{MAX_INTERVAL, Trigger};
pub use weekday::{WeekdaySet, parse_weekday, weekday_abbr};
