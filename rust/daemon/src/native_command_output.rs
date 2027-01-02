/// Keeps the tail of a long command within a remote chat frame, even after JSON escaping.
const COMMAND_OUTPUT_LIMIT: usize = 256 * 1024;

/// Accumulates readable command output without retaining an unbounded live transcript.
#[derive(Default)]
pub(crate) struct CommandOutputTail {
    terminal: TerminalOutput,
    text: String,
    truncated: bool,
}

impl CommandOutputTail {
    /// Appends a fragment while preserving terminal and Unicode boundaries.
    pub fn push(&mut self, text: &str) {
        let visible = self.terminal.push(text.as_bytes());
        let excess = (self.text.len() + visible.len()).saturating_sub(COMMAND_OUTPUT_LIMIT);
        if excess > self.text.len() {
            let start = visible.ceil_char_boundary(excess - self.text.len());
            self.text.clear();
            self.text.push_str(&visible[start..]);
        } else {
            let start = self.text.ceil_char_boundary(excess);
            self.text.drain(..start);
            self.text.push_str(&visible);
        }
        self.truncated |= excess > 0;
    }

    /// Exposes the captured output and whether its beginning was omitted.
    pub fn view(&self) -> (&str, bool) {
        (&self.text, self.truncated)
    }
}

/// Decodes one PTY stream and removes terminal control messages across frame boundaries.
#[derive(Default)]
pub(crate) struct TerminalOutput {
    partial: Vec<u8>,
    escape: Escape,
}

#[derive(Clone, Copy, Default)]
enum Escape {
    #[default]
    Ground,
    Start,
    Intermediate,
    Csi,
    String,
    StringEnd,
}

impl TerminalOutput {
    /// Keeps at most the incomplete suffix of a UTF-8 character for the next chunk.
    pub fn push(&mut self, bytes: &[u8]) -> String {
        let mut data = std::mem::take(&mut self.partial);
        data.extend_from_slice(bytes);
        let mut remaining = data.as_slice();
        let mut output = String::new();
        loop {
            match std::str::from_utf8(remaining) {
                Ok(text) => {
                    self.clean(text, &mut output);
                    break;
                }
                Err(error) => {
                    let (valid, suffix) = remaining.split_at(error.valid_up_to());
                    self.clean(
                        std::str::from_utf8(valid).expect("valid UTF-8 prefix"),
                        &mut output,
                    );
                    let Some(length) = error.error_len() else {
                        self.partial.extend_from_slice(suffix);
                        break;
                    };
                    self.clean("�", &mut output);
                    remaining = &suffix[length..];
                }
            }
        }
        output
    }

    /// Accounts for a terminally truncated character when the source reports exit.
    pub fn finish(&mut self) -> String {
        let mut output = String::new();
        if !self.partial.is_empty() {
            self.clean("�", &mut output);
            self.partial.clear();
        }
        output
    }

    /// Discards CSI, OSC, and control characters while keeping normal line breaks and tabs.
    fn clean(&mut self, text: &str, output: &mut String) {
        use Escape::*;

        for character in text.chars() {
            self.escape = match self.escape {
                Ground => match character {
                    '\u{1b}' => Start,
                    '\u{9b}' => Csi,
                    '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => String,
                    visible => {
                        if !visible.is_control() || matches!(visible, '\n' | '\r' | '\t') {
                            output.push(visible);
                        }
                        Ground
                    }
                },
                Start => match character {
                    '\u{1b}' => Start,
                    '[' => Csi,
                    ']' | 'P' | 'X' | '^' | '_' => String,
                    ' '..='/' => Intermediate,
                    _ => Ground,
                },
                Intermediate => match character {
                    '\u{1b}' => Start,
                    '\u{18}' | '\u{1a}' | '0'..='~' => Ground,
                    _ => Intermediate,
                },
                Csi => match character {
                    '\u{1b}' => Start,
                    '\u{18}' | '\u{1a}' | '@'..='~' => Ground,
                    _ => Csi,
                },
                String | StringEnd => match character {
                    '\u{7}' | '\u{9c}' | '\u{18}' | '\u{1a}' => Ground,
                    '\\' if matches!(self.escape, StringEnd) => Ground,
                    '\u{1b}' => StringEnd,
                    _ => String,
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{COMMAND_OUTPUT_LIMIT, CommandOutputTail, TerminalOutput};

    #[test]
    fn test_terminal_output_should_keep_text_when_unicode_and_escapes_span_frames() {
        let mut output = TerminalOutput::default();
        assert_eq!(output.push(b"text\x1b[3"), "text");
        assert_eq!(output.push(b"1m\xf0\x9f"), "");
        assert_eq!(output.push(b"\x90\x88\x1b]title\x1b"), "🐈");
        assert_eq!(output.push(b"\\\x07\n"), "\n");
        assert_eq!(output.finish(), "");
    }

    #[test]
    fn test_terminal_output_should_replace_bad_utf8_when_a_process_exits() {
        let mut output = TerminalOutput::default();
        assert_eq!(output.push(b"\xffx\xe2"), "�x");
        assert_eq!(output.finish(), "�");
    }

    #[test]
    fn test_command_tail_should_bound_the_output_without_splitting_unicode() {
        let output = "🐈".repeat(COMMAND_OUTPUT_LIMIT / 4);
        let mut tail = CommandOutputTail::default();
        tail.push(&output);
        tail.push("\nfin");

        let (text, truncated) = tail.view();
        assert!(truncated);
        assert_eq!(text.len(), COMMAND_OUTPUT_LIMIT);
        assert_eq!(text, format!("{}\nfin", &output[4..]));
    }
}
