//! Versioned JSON messages, one each way.
//!
//! ```text
//! request : {"v":1,"op":"open","rows":R,"cols":C}   + SCM_RIGHTS [reply_sock]
//! reply   : {"v":1,"ok":true,"pts":"/dev/pts/7"}     + SCM_RIGHTS [master, slave]
//!           {"v":1,"ok":false,"error":"limit"|"bad_request"|"io"}
//! ```
//!
//! Requests are parsed strictly: an unknown field (say, one naming a path) or
//! an unknown `op` is a `bad_request`, never ignored.

use serde::{Deserialize, Serialize};

/// The only wire version this crate speaks.
pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Open,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub v: u32,
    pub op: Op,
    pub rows: u16,
    pub cols: u16,
}

impl Request {
    pub fn open(rows: u16, cols: u16) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            op: Op::Open,
            rows,
            cols,
        }
    }

    /// Parse and validate. `None` means the broker answers `bad_request`.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let req: Self = serde_json::from_slice(bytes).ok()?;
        let valid = req.v == PROTOCOL_VERSION && req.rows > 0 && req.cols > 0;
        valid.then_some(req)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("request serializes")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The broker already has `DEFAULT_MAX_OPEN` live pairs out.
    Limit,
    /// Malformed, oversized, or wrong number of passed fds.
    BadRequest,
    /// Allocation failed in the kernel.
    Io,
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Limit => "limit",
            Self::BadRequest => "bad_request",
            Self::Io => "io",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Two fds (master, slave) travel with this message.
    Opened {
        pts: String,
    },
    Refused(ErrorCode),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplyWire {
    v: u32,
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ErrorCode>,
}

impl Reply {
    pub fn to_bytes(&self) -> Vec<u8> {
        let wire = match self {
            Self::Opened { pts } => ReplyWire {
                v: PROTOCOL_VERSION,
                ok: true,
                pts: Some(pts.clone()),
                error: None,
            },
            Self::Refused(code) => ReplyWire {
                v: PROTOCOL_VERSION,
                ok: false,
                pts: None,
                error: Some(*code),
            },
        };
        serde_json::to_vec(&wire).expect("reply serializes")
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let wire: ReplyWire = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        if wire.v != PROTOCOL_VERSION {
            return Err(format!("unsupported version {}", wire.v));
        }
        match (wire.ok, wire.pts, wire.error) {
            (true, Some(pts), None) => Ok(Self::Opened { pts }),
            (false, None, Some(code)) => Ok(Self::Refused(code)),
            _ => Err("inconsistent ok/pts/error".into()),
        }
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
