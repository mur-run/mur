//! Broker messages: one JSON value each way. A request carries the reply
//! socket; a [`Reply::Frame`] carries an open, already unlinked PNG file.

use mur_common::media::VlcStatus;
use serde::{Deserialize, Serialize};

/// Largest message. macOS refuses unix datagrams above 2048 bytes in total.
pub const MAX_MESSAGE_BYTES: usize = 1900;
/// Longest error text put in a reply, in bytes. JSON escaping can at most
/// sextuple it, which still fits [`MAX_MESSAGE_BYTES`].
const MAX_ERROR_BYTES: usize = 300;

/// VLC's own scale: 256 is 100%.
const MAX_VOLUME: i64 = 512;

/// Everything an agent can ask for. There is deliberately no variant for a
/// raw command, a directory listing, or VLC's stream-output manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Open { source: String },
    Playback(Action),
    Status,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Play,
    Pause,
    Toggle,
    Stop,
    /// Seconds from the start.
    Seek(i64),
    /// VLC's raw volume.
    Volume(i64),
}

impl Action {
    pub fn parse(name: &str, value: Option<f64>) -> Result<Self, String> {
        let number = || {
            value
                .map(|v| v as i64)
                .ok_or_else(|| format!("`{name}` needs a value"))
        };
        Ok(match name {
            "play" => Self::Play,
            "pause" => Self::Pause,
            "toggle" => Self::Toggle,
            "stop" => Self::Stop,
            "seek" => Self::Seek(number()?),
            "volume" => Self::Volume(number()?),
            other => return Err(format!("unknown playback action: {other}")),
        })
    }

    /// VLC's command name and its `val`.
    pub(crate) fn command(self) -> (&'static str, Option<i64>) {
        match self {
            Self::Play => ("pl_forceresume", None),
            Self::Pause => ("pl_forcepause", None),
            Self::Toggle => ("pl_pause", None),
            Self::Stop => ("pl_stop", None),
            Self::Seek(s) => ("seek", Some(s.max(0))),
            Self::Volume(v) => ("volume", Some(v.clamp(0, MAX_VOLUME))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Status(VlcStatus),
    Frame,
    Error(String),
}

impl Reply {
    pub fn error(text: impl std::fmt::Display) -> Self {
        let mut text = text.to_string();
        if text.len() > MAX_ERROR_BYTES {
            let end = (0..=MAX_ERROR_BYTES)
                .rev()
                .find(|i| text.is_char_boundary(*i))
                .unwrap_or(0);
            text.truncate(end);
        }
        Self::Error(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_operations_and_fields_do_not_parse() {
        for bad in [
            r#"{"vlm":"new x"}"#,
            r#""browse""#,
            r#"{"open":{"source":"/a.mp4","option":":sout=x"}}"#,
            r#"{"playback":"fullscreen"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn values_are_clamped_and_required() {
        assert_eq!(Action::Volume(9999).command(), ("volume", Some(512)));
        assert_eq!(Action::Seek(-5).command(), ("seek", Some(0)));
        assert!(Action::parse("seek", None).is_err());
        assert!(Action::parse("quit", None).is_err());
    }

    #[test]
    fn the_longest_error_still_fits_one_message() {
        for c in ["\u{1}", "影"] {
            let bytes = serde_json::to_vec(&Reply::error(c.repeat(5000))).unwrap();
            assert!(bytes.len() <= MAX_MESSAGE_BYTES, "{}", bytes.len());
        }
    }
}
