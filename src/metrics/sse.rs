//! Splits a server-sent event stream into events.

use std::mem;

/// Longer than any sensible event. A stream without event boundaries is not collected forever.
const MAX_EVENT: usize = 32 << 20;

#[derive(Debug, Default)]
pub struct Splitter {
    buffer: Vec<u8>,
    /// How much of the buffer is known to contain no boundary.
    scanned: usize,
}

impl Splitter {
    /// Adds received bytes and returns the events that are now complete, unchanged and including
    /// the blank line that ends them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.boundary() {
            let rest = self.buffer.split_off(end);
            events.push(mem::replace(&mut self.buffer, rest));
            self.scanned = 0;
        }
        if self.buffer.len() > MAX_EVENT {
            events.push(self.finish());
        }
        events
    }

    /// Returns what is left, which is an event without its end.
    pub fn finish(&mut self) -> Vec<u8> {
        self.scanned = 0;
        mem::take(&mut self.buffer)
    }

    fn boundary(&mut self) -> Option<usize> {
        // A boundary may have started in the previous chunk.
        let from = self.scanned.saturating_sub(3);
        for i in from..self.buffer.len() {
            for end in [&b"\n\n"[..], b"\r\n\r\n"] {
                if self.buffer[i..].starts_with(end) {
                    return Some(i + end.len());
                }
            }
        }
        self.scanned = self.buffer.len();
        None
    }
}

/// The content of an event's `data` lines.
pub fn data(event: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(event).ok()?;
    let lines: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| data.strip_prefix(' ').unwrap_or(data))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &[u8] = b"event: a\ndata: 1\n\ndata: 2\r\n\r\n: comment\n\ndata: 3";

    #[test]
    fn finds_the_same_events_for_every_chunk_size() {
        for size in 1..=STREAM.len() {
            let mut splitter = Splitter::default();
            let mut events: Vec<_> = STREAM.chunks(size).flat_map(|c| splitter.push(c)).collect();
            assert_eq!(events.len(), 3, "chunks of {size}");
            events.push(splitter.finish());
            assert_eq!(events.concat(), STREAM);
            let data: Vec<_> = events.iter().map(|e| data(e)).collect();
            assert_eq!(
                data,
                [Some("1".into()), Some("2".into()), None, Some("3".into())]
            );
        }
    }

    #[test]
    fn joins_several_data_lines() {
        assert_eq!(data(b"data:a\ndata: b\n\n").unwrap(), "a\nb");
        assert_eq!(data(&[0xff]), None);
    }

    #[test]
    fn does_not_collect_an_endless_event() {
        let mut splitter = Splitter::default();
        let events = splitter.push(&vec![b'x'; MAX_EVENT + 1]);
        assert_eq!(events.len(), 1);
        assert_eq!(splitter.finish(), Vec::<u8>::new());
    }
}
