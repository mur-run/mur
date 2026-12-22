//! Test fixtures for [`FLEET_PROPOSAL_MAX_BYTES`](super::FLEET_PROPOSAL_MAX_BYTES).

use super::FleetProposal;

/// Counts the bytes handed out, to show how much of a file was really read.
pub struct Counting<R> {
    inner: R,
    pub read: usize,
}

impl<R> Counting<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, read: 0 }
    }
}

impl<R: std::io::Read> std::io::Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n;
        Ok(n)
    }
}

/// `p` with its reason replaced by padding, so that its file text, returned
/// with it, is exactly `size` bytes.
pub fn padded_to(mut p: FleetProposal, size: usize) -> (FleetProposal, String) {
    let text = |p: &FleetProposal| serde_yaml_ng::to_string(p).expect("a proposal serialises");
    p.reason = Some("x".into());
    let pad = size + 1 - text(&p).len();
    p.reason = Some("x".repeat(pad));
    let body = text(&p);
    assert_eq!(body.len(), size);
    (p, body)
}
