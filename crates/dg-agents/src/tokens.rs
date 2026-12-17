//! Token estimation for the context budget (§6.5).

use dg_types::{Block, ChatRequest};

/// Characters of one block; `image_chars` is the initial cost of an image.
#[must_use]
pub fn chars_of_block(b: &Block, image_chars: usize) -> usize {
    match b {
        Block::Text { text, .. } => text.chars().count(),
        // Reasoning text is display-only (§6.2) and is not sent to the model.
        Block::Reasoning { .. } => 0,
        Block::ToolUse { name, input, .. } => name.len() + input.to_string().len(),
        Block::ToolResult { content, .. } => {
            content.iter().map(|c| chars_of_block(c, image_chars)).sum()
        }
        Block::Image { .. } => image_chars,
        Block::File { path, note, .. } => path.len() + note.as_ref().map_or(0, String::len) + 16,
    }
}

/// Characters of a whole request (system + tools + messages).
#[must_use]
pub fn request_chars(req: &ChatRequest, image_chars: usize) -> usize {
    req.system.iter().map(String::len).sum::<usize>()
        + req
            .tools
            .iter()
            .map(|t| t.description.len() + t.json_schema.to_string().len() + t.name.len())
            .sum::<usize>()
        + req
            .messages
            .iter()
            .flat_map(|m| m.blocks.iter())
            .map(|b| chars_of_block(b, image_chars))
            .sum::<usize>()
}

/// Token estimate driven by an EMA of real/estimated characters (§6.5).
#[derive(Debug, Clone)]
pub struct TokenState {
    pub ratio: f64,
    pub last_input: u64,
    pub chars_at_last: usize,
}

impl Default for TokenState {
    fn default() -> Self {
        Self {
            ratio: 1.0 / 3.5,
            last_input: 0,
            chars_at_last: 0,
        }
    }
}

impl TokenState {
    /// Estimates the prompt size in tokens for `chars_now`.
    #[must_use]
    pub fn estimate(&self, chars_now: usize) -> u64 {
        if self.last_input == 0 {
            return (chars_now as f64 * self.ratio).ceil() as u64;
        }
        let delta = chars_now.saturating_sub(self.chars_at_last);
        self.last_input + (delta as f64 * self.ratio).ceil() as u64
    }

    /// Feeds back the provider's real input token count.
    pub fn observe(&mut self, chars_sent: usize, real_input: u64) {
        if chars_sent > 0 && real_input > 0 {
            self.ratio = 0.7 * self.ratio + 0.3 * (real_input as f64 / chars_sent as f64);
        }
        self.last_input = real_input;
        self.chars_at_last = chars_sent;
    }

    /// Forgets the observed anchor (model switch, compaction).
    pub fn reset(&mut self) {
        self.last_input = 0;
        self.chars_at_last = 0;
    }
}
