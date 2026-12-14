//! Why the runtime parked an approval instead of denying it (#2770, review of
//! #2838). Read from the `reason` of a `tool/approval_extended` notice.

use mur_agent_runtime::hitl::batch::{EXTENDED_REASON_BACKGROUND, EXTENDED_REASON_TIMEOUT};

/// Three states, not a bool: a runtime that sends no `reason` (older than
/// #2838) or one this client does not know must read as neither a timeout
/// nor a move to the background — claiming either could be wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkReason {
    /// Nobody answered within `hitl.timeout_secs`.
    Timeout,
    /// The turn was moved to the background (#2712).
    Background,
    /// No `reason`, or one this client does not recognise.
    Unknown,
}

impl ParkReason {
    pub fn from_wire(reason: Option<&str>) -> Self {
        match reason {
            Some(EXTENDED_REASON_TIMEOUT) => Self::Timeout,
            Some(EXTENDED_REASON_BACKGROUND) => Self::Background,
            _ => Self::Unknown,
        }
    }
}
