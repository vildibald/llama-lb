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
        // A boundary may have started in the previous chunk. Accept either
        // LF or CRLF for each of the two line endings, including mixed forms
        // such as LF/CRLF and CRLF/LF. Bare CR is not a boundary here; the
        // Responses relay rejects it separately as a possible injection.
        let from = self.scanned.saturating_sub(3);
        for i in from..self.buffer.len() {
            let Some(first) = line_ending_len(&self.buffer, i) else {
                continue;
            };
            let second = i + first;
            if let Some(second_len) = line_ending_len(&self.buffer, second) {
                return Some(second + second_len);
            }
        }
        self.scanned = self.buffer.len();
        None
    }
}

fn line_ending_len(buffer: &[u8], index: usize) -> Option<usize> {
    match buffer.get(index) {
        Some(b'\n') => Some(1),
        Some(b'\r') if buffer.get(index + 1) == Some(&b'\n') => Some(2),
        _ => None,
    }
}

/// The content of an event's `data` lines.
pub fn data(event: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(event).ok()?;
    let lines: Vec<_> = text
        .lines()
        .filter_map(|line| {
            // An SSE field without a colon has an empty value, so `data` is
            // an empty-data frame just like `data:` and `data: `.
            let (field, value) = line
                .split_once(':')
                .map_or((line, ""), |(field, value)| (field, value));
            (field == "data").then(|| value.strip_prefix(' ').unwrap_or(value))
        })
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
        assert_eq!(data(b"data\n\n").unwrap(), "");
        assert_eq!(data(b"data: \n\n").unwrap(), "");
        assert_eq!(data(b"id: keep\n\n"), None);
        assert_eq!(data(&[0xff]), None);
    }

    #[test]
    fn splits_mixed_line_endings_without_coalescing_frames() {
        const STREAM: &[u8] = b"id: one\r\nretry: 100\n\r\ndata:\n\r\ndata: x\r\n\n";
        let expected = vec![
            b"id: one\r\nretry: 100\n\r\n".to_vec(),
            b"data:\n\r\n".to_vec(),
            b"data: x\r\n\n".to_vec(),
        ];
        for size in 1..=STREAM.len() {
            let mut splitter = Splitter::default();
            let events: Vec<_> = STREAM
                .chunks(size)
                .flat_map(|chunk| splitter.push(chunk))
                .collect();
            assert_eq!(events, expected, "chunks of {size}");
            assert_eq!(splitter.finish(), Vec::<u8>::new());
            let data: Vec<_> = events.iter().map(|event| data(event)).collect();
            assert_eq!(
                data,
                [None, Some(String::new()), Some("x".to_owned())],
                "chunks of {size}"
            );
        }
    }

    #[test]
    fn does_not_collect_an_endless_event() {
        let mut splitter = Splitter::default();
        let events = splitter.push(&vec![b'x'; MAX_EVENT + 1]);
        assert_eq!(events.len(), 1);
        assert_eq!(splitter.finish(), Vec::<u8>::new());
    }
}
