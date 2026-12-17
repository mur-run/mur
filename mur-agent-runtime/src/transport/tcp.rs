//! TCP transport with Noise XK handshake + length-prefixed JSON-RPC frames.
//!
//! Server (responder) accepts connections, completes Noise XK handshake
//! using its static key (= agent identity.key derived to X25519), then
//! hands the session to a per-connection handler that reads decrypted
//! frames and may write any number back (v1 streams send many per request). Client (initiator) dials a
//! known endpoint, knows the responder's X25519 pubkey a priori (from
//! Agent Card lookup), and speaks the same frame protocol post-handshake.

use crate::transport::noise::{MAX_FRAME_BYTES, build_initiator, build_responder, encode_frame};
use mur_common::identity::AgentIdentity;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

pub struct TcpTransportConfig {
    pub bind: String,
}

pub struct TcpListenerHandle {
    local_addr: SocketAddr,
    join: tokio::task::JoinHandle<()>,
}

impl TcpListenerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
    /// Wait for the listener task to exit. Call this AFTER dropping the
    /// shutdown sender so the listener actually stops.
    pub async fn await_shutdown(self) {
        let _ = self.join.await;
    }
}

/// Capacity of each connection's inbound and outbound frame queues. Same
/// bound as the unix socket's per-connection queue; a full queue makes the
/// sender wait rather than grow a backlog.
const CONN_QUEUE_CAP: usize = 256;

/// How long a closing connection waits for its queued frames to be written
/// before the socket goes.
const CONN_DRAIN: std::time::Duration = std::time::Duration::from_secs(2);

/// One authenticated Noise session, as the handler sees it: decrypted frames
/// in, plaintext frames out. Frames go out in the order they are queued, so a
/// handler that queues stream events before its response keeps them in order.
pub struct TcpConn {
    peer_static: [u8; 32],
    incoming: mpsc::Receiver<Vec<u8>>,
    outgoing: mpsc::Sender<Vec<u8>>,
}

impl TcpConn {
    /// The initiator's X25519 static key, authenticated by the handshake and
    /// already checked against the allowlist.
    pub fn peer_static(&self) -> [u8; 32] {
        self.peer_static
    }

    /// The next decrypted frame; `None` once the peer hangs up.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        self.incoming.recv().await
    }

    /// Queue one frame for encryption and writing.
    pub async fn send(&self, payload: Vec<u8>) -> io::Result<()> {
        self.outgoing
            .send(payload)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "noise connection closed"))
    }

    /// Another handle on the outbound queue, for frames sent from elsewhere.
    pub fn sender(&self) -> mpsc::Sender<Vec<u8>> {
        self.outgoing.clone()
    }
}

/// Spawn a Noise-XK TCP listener. Shutdown by dropping `shutdown_rx` sender.
///
/// `handler` runs once per authenticated connection and owns it until it
/// returns; it may send any number of frames per request.
///
/// `allowed_peers` is the set of X25519 static public keys (derived from the
/// agent's `trusted_peers`) permitted to connect. Noise-XK authenticates the
/// initiator's static key to the responder; this enforces authorization on top
/// of that authentication. **Fail-closed: an empty allowlist rejects every
/// peer**, so an exposed TCP agent with no declared peers accepts nothing.
pub async fn spawn_tcp_listener<F, Fut>(
    cfg: TcpTransportConfig,
    identity: Arc<AgentIdentity>,
    handler: Arc<F>,
    allowed_peers: Arc<Vec<[u8; 32]>>,
    shutdown_rx: mpsc::Receiver<()>,
) -> io::Result<TcpListenerHandle>
where
    F: Fn(TcpConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(&cfg.bind).await?;
    serve_tcp_listener(listener, identity, handler, allowed_peers, shutdown_rx)
}

/// [`spawn_tcp_listener`] over a listener bound earlier (see
/// [`crate::supervisor`]'s pre-seal bind, #2890): after the Landlock seal a
/// bind is refused when outbound is restricted, so the supervisor binds first
/// and serves the socket here.
pub fn serve_tcp_listener<F, Fut>(
    listener: TcpListener,
    identity: Arc<AgentIdentity>,
    handler: Arc<F>,
    allowed_peers: Arc<Vec<[u8; 32]>>,
    mut shutdown_rx: mpsc::Receiver<()>,
) -> io::Result<TcpListenerHandle>
where
    F: Fn(TcpConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let local_addr = listener.local_addr()?;
    info!(%local_addr, "TCP Noise listener bound");

    let static_secret = identity.to_x25519_static_secret().to_bytes();

    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("TCP listener shutting down");
                    break;
                }
                res = listener.accept() => {
                    match res {
                        Ok((stream, peer)) => {
                            debug!(%peer, "TCP accepted");
                            let h = handler.clone();
                            let s = static_secret;
                            let peers = allowed_peers.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle_connection(stream, s, h, peers).await {
                                    warn!(?e, "connection ended with error");
                                }
                            });
                        }
                        Err(e) => {
                            error!(?e, "accept failed");
                        }
                    }
                }
            }
        }
    });

    Ok(TcpListenerHandle { local_addr, join })
}

async fn handle_connection<F, Fut>(
    mut stream: TcpStream,
    static_secret: [u8; 32],
    handler: Arc<F>,
    allowed_peers: Arc<Vec<[u8; 32]>>,
) -> io::Result<()>
where
    F: Fn(TcpConn) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut noise = build_responder(&static_secret).map_err(|e| io::Error::other(e.to_string()))?;

    // handshake — msg 1 in
    let buf = read_framed(&mut stream).await?;
    let mut tmp = [0u8; 1024];
    noise
        .read_message(&buf, &mut tmp)
        .map_err(|e| io::Error::other(e.to_string()))?;

    // msg 2 out
    let mut out = [0u8; 1024];
    let n = noise
        .write_message(&[], &mut out)
        .map_err(|e| io::Error::other(e.to_string()))?;
    write_framed(&mut stream, &out[..n]).await?;

    // msg 3 in — carries the initiator's authenticated static key (XK)
    let buf = read_framed(&mut stream).await?;
    noise
        .read_message(&buf, &mut tmp)
        .map_err(|e| io::Error::other(e.to_string()))?;

    debug_assert!(noise.is_handshake_finished());

    // Peer authorization: Noise-XK has now authenticated the initiator's
    // static X25519 key. Require it to be in the trusted-peer allowlist before
    // dispatching anything. Fail-closed: an empty allowlist rejects all peers.
    let Some(peer_static) = noise
        .get_remote_static()
        .filter(|key| key.len() == 32)
        .map(|key| {
            let mut k = [0u8; 32];
            k.copy_from_slice(key);
            k
        })
        .filter(|k| allowed_peers.contains(k))
    else {
        warn!("TCP peer not in trusted_peers allowlist — rejecting connection");
        return Ok(());
    };

    let transport = noise
        .into_transport_mode()
        .map_err(|e| io::Error::other(e.to_string()))?;
    // The two directions use separate nonces; the lock only serialises the
    // short, synchronous encrypt / decrypt calls.
    let transport = Arc::new(std::sync::Mutex::new(transport));
    let (mut rd, mut wr) = stream.into_split();

    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(CONN_QUEUE_CAP);
    let t_in = transport.clone();
    let reader = tokio::spawn(async move {
        loop {
            let cipher = match read_framed(&mut rd).await {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => {
                    debug!(?e, "noise read ended");
                    break;
                }
            };
            let mut plain = vec![0u8; cipher.len()];
            let decrypted = t_in
                .lock()
                .map_err(|_| ())
                .and_then(|mut t| t.read_message(&cipher, &mut plain).map_err(|_| ()));
            let Ok(n) = decrypted else {
                warn!("noise frame failed to decrypt — closing connection");
                break;
            };
            plain.truncate(n);
            if in_tx.send(plain).await.is_err() {
                break;
            }
        }
    });

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(CONN_QUEUE_CAP);
    let mut writer = tokio::spawn(async move {
        while let Some(payload) = out_rx.recv().await {
            let mut cipher = vec![0u8; payload.len() + 16];
            let encrypted = transport
                .lock()
                .map_err(|_| ())
                .and_then(|mut t| t.write_message(&payload, &mut cipher).map_err(|_| ()));
            let Ok(n) = encrypted else {
                warn!(
                    len = payload.len(),
                    "noise frame failed to encrypt — closing connection"
                );
                break;
            };
            cipher.truncate(n);
            if write_framed(&mut wr, &cipher).await.is_err() {
                break;
            }
        }
    });

    handler(TcpConn {
        peer_static,
        incoming: in_rx,
        outgoing: out_tx,
    })
    .await;

    reader.abort();
    // The writer stops once every sender is gone; a sender held past the
    // handler (a turn moved to the background) only gets the drain window.
    if tokio::time::timeout(CONN_DRAIN, &mut writer).await.is_err() {
        writer.abort();
    }
    Ok(())
}

async fn read_framed<R: AsyncRead + Unpin>(stream: &mut R) -> io::Result<Vec<u8>> {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await?;
    let len = u32::from_be_bytes(hdr) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn write_framed<W: AsyncWrite + Unpin>(stream: &mut W, payload: &[u8]) -> io::Result<()> {
    let framed = encode_frame(payload).map_err(|e| io::Error::other(e.to_string()))?;
    stream.write_all(&framed).await?;
    Ok(())
}

// ---- Client side ------------------------------------------------------

pub struct TcpConnector {
    stream: TcpStream,
    transport: snow::TransportState,
}

impl TcpConnector {
    /// Dial with a single candidate pubkey. Convenience wrapper around
    /// `dial_with_fallback` for the common case.
    pub async fn dial(
        addr: &str,
        identity: Arc<AgentIdentity>,
        remote_static_pub: &[u8; 32],
    ) -> io::Result<Self> {
        Self::dial_with_fallback(addr, identity, &[*remote_static_pub]).await
    }

    /// Dial with a list of candidate pubkeys, tried in order. Used by peers
    /// that have an ambiguous cached pubkey (e.g. mid-rotation grace period).
    /// Returns on the first candidate whose handshake completes; returns the
    /// last error if all candidates fail.
    ///
    /// Each candidate gets a fresh TCP connection — Noise XK handshakes
    /// are not retryable on the same socket once they've started.
    pub async fn dial_with_fallback(
        addr: &str,
        identity: Arc<AgentIdentity>,
        candidates: &[[u8; 32]],
    ) -> io::Result<Self> {
        if candidates.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "dial_with_fallback: no candidate pubkeys",
            ));
        }
        let mut last_err: Option<io::Error> = None;
        for candidate in candidates {
            match Self::try_dial_one(addr, identity.clone(), candidate).await {
                Ok(conn) => return Ok(conn),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("dial_with_fallback exhausted candidates")))
    }

    /// One handshake attempt against a single candidate pubkey.
    async fn try_dial_one(
        addr: &str,
        identity: Arc<AgentIdentity>,
        remote_static_pub: &[u8; 32],
    ) -> io::Result<Self> {
        let mut stream = TcpStream::connect(addr).await?;
        let static_secret = identity.to_x25519_static_secret().to_bytes();
        let mut noise = build_initiator(&static_secret, remote_static_pub)
            .map_err(|e| io::Error::other(e.to_string()))?;

        // msg 1 out
        let mut buf = [0u8; 1024];
        let n = noise
            .write_message(&[], &mut buf)
            .map_err(|e| io::Error::other(e.to_string()))?;
        write_framed(&mut stream, &buf[..n]).await?;

        // msg 2 in
        let in_buf = read_framed(&mut stream).await?;
        let mut tmp = [0u8; 1024];
        noise
            .read_message(&in_buf, &mut tmp)
            .map_err(|e| io::Error::other(e.to_string()))?;

        // msg 3 out
        let n = noise
            .write_message(&[], &mut buf)
            .map_err(|e| io::Error::other(e.to_string()))?;
        write_framed(&mut stream, &buf[..n]).await?;

        debug_assert!(noise.is_handshake_finished());
        let transport = noise
            .into_transport_mode()
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(Self { stream, transport })
    }

    pub async fn send(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut cipher = vec![0u8; payload.len() + 16];
        let n = self
            .transport
            .write_message(payload, &mut cipher)
            .map_err(|e| io::Error::other(e.to_string()))?;
        cipher.truncate(n);
        write_framed(&mut self.stream, &cipher).await
    }

    pub async fn recv(&mut self) -> io::Result<Vec<u8>> {
        let cipher = read_framed(&mut self.stream).await?;
        let mut plain = vec![0u8; cipher.len()];
        let n = self
            .transport
            .read_message(&cipher, &mut plain)
            .map_err(|e| io::Error::other(e.to_string()))?;
        plain.truncate(n);
        Ok(plain)
    }
}
