//! VLC broker: how a sealed agent with `processes.vlc` controls VLC (#3103).
//!
//! VLC's HTTP password is worth more than playback: the interface also lists
//! directories and runs stream-output commands, outside every sandbox. So the
//! password stays with a helper started before the seal, and the agent can
//! only ask it for fixed operations.

pub mod authorize;
