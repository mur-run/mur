//! Decodes a streamed reply that the network may split at any byte.

use std::future::ready;
use std::str::Utf8Error;

use futures::stream::{Stream, StreamExt};

/// The bytes of a character whose end has not arrived yet.
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    /// The text that is complete so far. Bytes that no later chunk can turn
    /// into a character are an error.
    fn decode(&mut self, bytes: &[u8]) -> Result<String, Utf8Error> {
        self.pending.extend_from_slice(bytes);
        let complete = match std::str::from_utf8(&self.pending) {
            Ok(s) => s.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(e) => return Err(e),
        };
        let rest = self.pending.split_off(complete);
        let text = std::mem::replace(&mut self.pending, rest);
        String::from_utf8(text).map_err(|e| e.utf8_error())
    }
}

/// `chunks` as text, with a character split across chunks joined again. One
/// that is still incomplete when the stream ends is dropped: the record it was
/// in is cut off too, and the caller reports that.
pub(super) fn utf8_chunks<B: AsRef<[u8]>, E>(
    chunks: impl Stream<Item = Result<B, E>> + Unpin,
) -> impl Stream<Item = Result<Result<String, Utf8Error>, E>> + Unpin {
    chunks.scan(Utf8Chunks::default(), |decoder, chunk| {
        ready(Some(chunk.map(|bytes| decoder.decode(bytes.as_ref()))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_survives_a_split_at_every_byte() {
        let text = "a é 中文 🐦 z";
        for size in 1..=text.len() {
            let mut decoder = Utf8Chunks::default();
            let got: String = text
                .as_bytes()
                .chunks(size)
                .map(|c| decoder.decode(c).unwrap())
                .collect();
            assert_eq!(got, text, "chunks of {size}");
        }
    }

    #[test]
    fn a_character_that_is_never_finished_is_an_error() {
        let mut decoder = Utf8Chunks::default();
        assert_eq!(decoder.decode(&"中".as_bytes()[..1]).unwrap(), "");
        assert!(decoder.decode(b"a").is_err());
    }
}
