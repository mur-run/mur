//! VLC tools. Inside an agent they go through the runtime's VLC broker, which
//! checks the agent's grants; anywhere else they drive VLC directly.

use anyhow::{Context, Result};
use mur_vlc::{Action, Request, Vlc, VlcError, VlcStatus};
use std::io::Read;

enum Backend {
    Direct(Vlc),
    #[cfg(unix)]
    Broker(mur_vlc::Client),
}

impl Backend {
    fn pick() -> Result<Self> {
        #[cfg(unix)]
        if let Some(client) = mur_vlc::Client::from_env() {
            return Ok(Self::Broker(client?));
        }
        Ok(Self::Direct(Vlc::new(&crate::cmd::resolve_mur_home()?)?))
    }

    fn status_of(&self, request: Request) -> Result<VlcStatus, VlcError> {
        match self {
            Self::Direct(vlc) => match request {
                Request::Open { source } => vlc.open(&source),
                Request::Playback(action) => vlc.playback(action),
                Request::Status | Request::Snapshot => vlc.status(),
            },
            #[cfg(unix)]
            Self::Broker(client) => client.status_of(&request),
        }
    }

    fn snapshot(&self) -> Result<std::fs::File, VlcError> {
        match self {
            Self::Direct(vlc) => vlc.snapshot(),
            #[cfg(unix)]
            Self::Broker(client) => client.snapshot(),
        }
    }
}

/// Both backends block, so they run off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce(Backend) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || work(Backend::pick()?))
        .await
        .context("VLC task")?
}

/// Open a local file path or a URL (e.g. YouTube) in VLC.
#[allow(dead_code)]
pub async fn open(source: &str) -> Result<VlcStatus> {
    let request = Request::Open {
        source: source.to_owned(),
    };
    let status = blocking(move |vlc| Ok(vlc.status_of(request)?)).await?;
    // For `video_analyze` without an argument: VLC's status names no source.
    let _ = super::resolve::save_last_source(&crate::cmd::resolve_mur_home()?, source);
    Ok(status)
}

/// Playback control. `action` ∈ {play, pause, toggle, stop, seek, volume}.
/// `value` is seconds (seek) or raw VLC volume (volume).
#[allow(dead_code)]
pub async fn playback(action: &str, value: Option<f64>) -> Result<VlcStatus> {
    let action = Action::parse(action, value).map_err(anyhow::Error::msg)?;
    blocking(move |vlc| Ok(vlc.status_of(Request::Playback(action))?)).await
}

/// Current playback status.
#[allow(dead_code)]
pub async fn status() -> Result<VlcStatus> {
    blocking(|vlc| Ok(vlc.status_of(Request::Status)?)).await
}

/// The current frame, as PNG bytes.
pub(super) async fn snapshot() -> Result<Vec<u8>> {
    blocking(|vlc| {
        let mut bytes = Vec::new();
        vlc.snapshot()?.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
    .await
}
