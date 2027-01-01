use std::fmt;
use std::str::FromStr;

use serde::Serialize;
use time::{Duration, OffsetDateTime};

/// How long the data of a Project the user unlinked waits. It is longer than the worktree default
/// because nobody confirms `pv unlink`, and linking the Project again takes the data back.
pub const UNLINKED_CLEANUP_DELAY: Duration = Duration::minutes(30);

/// How long PV leaves an object alone after a deletion failed. Whatever blocked it usually still does
/// a moment later, and every other job waits while PV finds out.
const FAILED_CLEANUP_PAUSE: Duration = Duration::minutes(5);

/// How long an ordinary Project's folder stays missing before PV unlinks the Project. It is the
/// longest wait because PV only guesses that the user is done with the Project.
pub(crate) const MISSING_PROJECT_PERIOD: Duration = Duration::hours(2);

/// How long a worktree's checkout stays missing before the worktree counts as removed.
pub(crate) const MISSING_WORKTREE_PERIOD: Duration = Duration::minutes(15);

const MINUTES_PER_HOUR: u32 = 60;
const MINUTES_PER_DAY: u32 = 24 * MINUTES_PER_HOUR;

/// Why PV no longer needs an allocation object.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupReason {
    /// Git removed the worktree of a discovered Project, or its checkout stayed missing too long.
    WorktreeRemoved,
    /// The user unlinked the Project.
    Unlinked,
}

impl CleanupReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorktreeRemoved => "worktree_removed",
            Self::Unlinked => "unlinked",
        }
    }
}

/// How long a removed worktree's data waits before PV deletes it. `Never` also stops PV from
/// deleting an unlinked Project's data on its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CleanupDelay {
    Minutes(u32),
    Never,
}

impl Default for CleanupDelay {
    fn default() -> Self {
        Self::Minutes(5)
    }
}

impl fmt::Display for CleanupDelay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Never => formatter.write_str("never"),
            Self::Minutes(0) => formatter.write_str("0"),
            Self::Minutes(minutes) if minutes.is_multiple_of(MINUTES_PER_DAY) => {
                write!(formatter, "{}d", minutes / MINUTES_PER_DAY)
            }
            Self::Minutes(minutes) if minutes.is_multiple_of(MINUTES_PER_HOUR) => {
                write!(formatter, "{}h", minutes / MINUTES_PER_HOUR)
            }
            Self::Minutes(minutes) => write!(formatter, "{minutes}m"),
        }
    }
}

impl FromStr for CleanupDelay {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        const EXPECTED: &str =
            "expected minutes, hours or days such as 30m, 12h or 7d, 0 to delete at once, or never";

        match value {
            "never" => return Ok(Self::Never),
            "0" => return Ok(Self::Minutes(0)),
            _ => {}
        }
        let (count, unit) = [('m', 1), ('h', MINUTES_PER_HOUR), ('d', MINUTES_PER_DAY)]
            .into_iter()
            .find_map(|(suffix, unit)| Some((value.strip_suffix(suffix)?, unit)))
            .ok_or(EXPECTED)?;
        count
            .parse::<u32>()
            .ok()
            .and_then(|count| count.checked_mul(unit))
            .map(Self::Minutes)
            .ok_or(EXPECTED)
    }
}

/// An allocation object that no linked Project owns and PV still has to delete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCleanupRecord {
    pub resource_name: String,
    pub track: String,
    pub generated_name: String,
    /// The slug of the Project that owned it.
    pub project_slug: String,
    /// The Git worktree and source slug of a discovered Project that can still take the object back.
    /// Nothing can once its deletion began.
    pub worktree: Option<(String, String)>,
    pub reason: CleanupReason,
    pub queued_at: OffsetDateTime,
    /// Counts manual requests so an older attempt can't put a newer request on hold.
    pub(crate) request_version: i64,
    /// Why the last attempt didn't delete it, if one failed.
    pub last_error: Option<String>,
    /// When PV last tried and failed. `pv cleanup:run` clears it.
    pub last_failed_at: Option<OffsetDateTime>,
}

impl PendingCleanupRecord {
    /// Whether `pv cleanup:run` asked for this object, even with automatic deletion off.
    pub fn requested(&self) -> bool {
        self.request_version > 0
    }

    /// When PV deletes the object, or `None` while it waits for `pv cleanup:run`. The period is
    /// applied here, not when the object is queued, so changing it covers objects already waiting.
    pub fn due_at(&self, delay: CleanupDelay) -> Option<OffsetDateTime> {
        if self.requested() {
            return Some(self.queued_at);
        }
        let CleanupDelay::Minutes(minutes) = delay else {
            return None;
        };
        let period = match self.reason {
            CleanupReason::WorktreeRemoved => Duration::minutes(minutes.into()),
            CleanupReason::Unlinked => UNLINKED_CLEANUP_DELAY,
        };
        // A date past the calendar's end never comes.
        self.queued_at.checked_add(period)
    }

    pub fn is_due(&self, delay: CleanupDelay, now: OffsetDateTime) -> bool {
        self.due_at(delay).is_some_and(|due_at| due_at <= now)
    }

    /// Whether a deletion failed so recently that trying again would only hold up other jobs. A
    /// failure in the future doesn't count: the clock went back, and could be hours behind it.
    pub fn failed_recently(&self, now: OffsetDateTime) -> bool {
        self.last_failed_at
            .is_some_and(|at| (Duration::ZERO..FAILED_CLEANUP_PAUSE).contains(&(now - at)))
    }
}
