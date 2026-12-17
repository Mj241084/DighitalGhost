//! Hand-written server-sent-events parser (§3.3).
//!
//! Endpoints disagree about SSE details, so the parser is deliberately small and
//! permissive: it accepts `event:`/`data:` fields, multi-line `data:` (joined with
//! `\n`), CRLF and bare LF, comment lines (`:`), and empty field names. Chunk
//! boundaries may fall inside a line or inside a UTF-8 sequence; bytes are only
//! decoded once a full line is available, so that case cannot corrupt data.

/// One dispatched server-sent event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` name; empty when the stream does not send one.
    pub event: String,
    /// Joined `data:` payload lines.
    pub data: String,
}

impl SseEvent {
    /// True for the OpenAI-style end marker (`data: [DONE]`).
    #[must_use]
    pub fn is_done_marker(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

/// Incremental SSE parser.
#[derive(Debug, Default)]
pub struct SseParser {
    /// Bytes of the unterminated line being assembled.
    pending_line: Vec<u8>,
    /// `event:` value of the event being assembled.
    event: String,
    /// `data:` lines of the event being assembled.
    data: String,
    /// Whether any `data:` field was seen for the pending event.
    has_data: bool,
}

impl SseParser {
    /// Creates an empty parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a byte chunk and returns every event completed by it.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                let line = std::mem::take(&mut self.pending_line);
                self.handle_line(&line, &mut out);
            } else {
                self.pending_line.push(byte);
            }
        }
        out
    }

    /// Flushes a trailing line without newline and dispatches the pending event.
    ///
    /// Called when the byte stream ends (EOF) so a provider that omits the final
    /// blank line still yields its last event.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            self.handle_line(&line, &mut out);
        }
        self.dispatch(&mut out);
        out
    }

    fn handle_line(&mut self, line: &[u8], out: &mut Vec<SseEvent>) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line[0] == b':' {
            // Comment / keep-alive.
            return;
        }
        let (field, value) = match line.iter().position(|b| *b == b':') {
            Some(pos) => {
                let raw = &line[pos + 1..];
                let raw = raw.strip_prefix(b" ").unwrap_or(raw);
                (&line[..pos], raw)
            }
            None => (line, &[][..]),
        };
        match field {
            b"data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(&String::from_utf8_lossy(value));
                self.has_data = true;
            }
            b"event" => self.event = String::from_utf8_lossy(value).into_owned(),
            _ => {}
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        if !self.has_data && self.event.is_empty() {
            return;
        }
        out.push(SseEvent {
            event: std::mem::take(&mut self.event),
            data: std::mem::take(&mut self.data),
        });
        self.has_data = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_events_and_done_marker() {
        let mut p = SseParser::new();
        let events = p.push(b"data: {\"a\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert!(events[1].is_done_marker());
    }

    #[test]
    fn joins_multiline_data_and_ignores_comments() {
        let mut p = SseParser::new();
        let events = p.push(b": keep-alive\ndata: line1\ndata: line2\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "line1\nline2");
    }

    #[test]
    fn handles_crlf_and_event_names() {
        let mut p = SseParser::new();
        let events = p.push(b"event: message_start\r\ndata: {\"x\":1}\r\n\r\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "message_start");
        assert_eq!(events[0].data, "{\"x\":1}");
    }

    #[test]
    fn survives_chunks_split_inside_lines_and_utf8() {
        let payload = "data: {\"t\":\"سلام\"}\n\n";
        let bytes = payload.as_bytes();
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for chunk in bytes.chunks(3) {
            out.extend(p.push(chunk));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, "{\"t\":\"سلام\"}");
    }

    #[test]
    fn finish_flushes_last_event_without_blank_line() {
        let mut p = SseParser::new();
        assert!(p.push(b"data: {\"a\":1}\n").is_empty());
        let events = p.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "{\"a\":1}");
    }

    #[test]
    fn tolerates_missing_space_after_colon_and_empty_data() {
        let mut p = SseParser::new();
        let events = p.push(b"data:{\"a\":1}\n\ndata:\n\n");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data, "{\"a\":1}");
        assert_eq!(events[1].data, "");
    }
}
