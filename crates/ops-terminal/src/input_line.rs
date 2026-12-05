//! Local tracking of what the user typed on the current line, so the danger guard sees the full command at the
//! moment Enter is pressed (no dependence on remote echo or write-queue flushing).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputResult {
    pub buffer: String,
    /// `Some(cmd)` when a newline was seen: the submitted command (trimmed, non-empty).
    pub command: Option<String>,
}

/// Strip bracketed-paste markers and ANSI escape sequences while keeping printable text and line-editing
/// control characters (`\r`, `\n`, `\x03`, `\x08`, `\x15`, `\x17`, `\x7f`).
fn strip_escape_sequences(data: &str) -> String {
    const MAX_OSC_BYTES: usize = 4096;
    let bytes = data.as_bytes();
    let mut out = String::with_capacity(data.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                // 仅按 ECMA-48 剥离合法 CSI 序列；遇到畸形或未闭合序列时只跳过 `ESC [`，避免吞噬后续命令
                let params_start = i + 1;
                let mut j = params_start;
                while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
                    j += 1;
                }
                while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                    j += 1;
                }
                let has_params_or_inter = j > params_start;
                if j < bytes.len()
                    && (0x40..=0x7e).contains(&bytes[j])
                    && (has_params_or_inter
                        || matches!(
                            bytes[j],
                            b'A'..=b'D'
                                | b'F'
                                | b'H'
                                | b'J'
                                | b'K'
                                | b'L'
                                | b'M'
                                | b'P'
                                | b'S'
                                | b'T'
                                | b'X'
                                | b'Z'
                                | b'f'
                                | b'h'
                                | b'l'
                                | b'm'
                                | b'n'
                                | b's'
                                | b'u'
                                | b'~'
                        ))
                {
                    i = j + 1;
                } else {
                    i = params_start;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                // OSC 序列必须在一行以内且在合理长度内由 BEL (0x07) 或 ST (ESC \) 合法闭合，否则保留后续正文
                let content_start = i + 1;
                let mut j = content_start;
                let mut terminated = false;
                while j < bytes.len() && j - content_start < MAX_OSC_BYTES {
                    if bytes[j] == b'\r' || bytes[j] == b'\n' {
                        break;
                    }
                    if bytes[j] == 0x07 {
                        j += 1;
                        terminated = true;
                        break;
                    }
                    if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                        j += 2;
                        terminated = true;
                        break;
                    }
                    j += 1;
                }
                i = if terminated { j } else { content_start };
            } else if i < bytes.len() {
                // 短转义序列（例如 ESC O A 或 Alt+key）必须按完整 UTF-8 字符步进，避免落在多字节字符内部触发 panic
                if bytes[i] == b'O' {
                    i += 1;
                    if let Some(ch) = data[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                } else if let Some(ch) = data[i..].chars().next() {
                    i += ch.len_utf8();
                }
            }
            continue;
        }
        let rest = &data[i..];
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub fn process_terminal_input(buffer: &str, data: &str) -> InputResult {
    let cleaned = strip_escape_sequences(data);
    let mut current = buffer.to_string();
    let mut submitted: Vec<String> = Vec::new();
    let mut chars = cleaned.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    submitted.push(trimmed.to_string());
                }
                current.clear();
            }
            // Backspace / DEL
            '\x7f' | '\x08' => {
                current.pop();
            }
            // Ctrl+C cancels, Ctrl+U clears the line
            '\x03' | '\x15' => {
                current.clear();
            }
            // Ctrl+W deletes the previous word
            '\x17' => {
                while current.ends_with(|c: char| c.is_whitespace()) {
                    current.pop();
                }
                while current.ends_with(|c: char| !c.is_whitespace()) {
                    current.pop();
                }
            }
            c if (c as u32) >= 32 || c == '\t' => {
                current.push(c);
            }
            _ => {}
        }
    }

    InputResult {
        buffer: current,
        command: (!submitted.is_empty()).then(|| submitted.join("\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_a_command_and_submits_on_enter() {
        let mut buf = String::new();
        for ch in ["l", "s", " ", "-", "l"] {
            let r = process_terminal_input(&buf, ch);
            assert_eq!(r.command, None);
            buf = r.buffer;
        }
        let r = process_terminal_input(&buf, "\r");
        assert_eq!(r.command.as_deref(), Some("ls -l"));
        assert_eq!(r.buffer, "");
    }

    #[test]
    fn backspace_ctrl_c_ctrl_u_and_escape_sequences() {
        assert_eq!(process_terminal_input("abc", "\x7f").buffer, "ab");
        assert_eq!(process_terminal_input("", "\x7f").buffer, "");
        assert_eq!(process_terminal_input("abc", "\x03").buffer, "");
        assert_eq!(process_terminal_input("abc", "\x15").buffer, "");
        assert_eq!(process_terminal_input("abc", "\x1b[A").buffer, "abc");
    }

    #[test]
    fn pasted_multi_character_chunks_and_inline_newlines() {
        assert_eq!(
            process_terminal_input("echo ", "hello 世界").buffer,
            "echo hello 世界"
        );
        let r = process_terminal_input("rm -rf ", "/\nmore");
        assert_eq!(r.command.as_deref(), Some("rm -rf /"));
    }

    #[test]
    fn empty_enter_yields_no_command() {
        assert_eq!(process_terminal_input("   ", "\r").command, None);
    }

    #[test]
    fn bracketed_paste_and_multiline_pastes_are_not_bypassed() {
        let pasted = process_terminal_input("", "\x1b[200~rm -rf /\x1b[201~");
        assert_eq!(pasted.buffer, "rm -rf /");
        assert_eq!(pasted.command, None);
        let enter = process_terminal_input(&pasted.buffer, "\r");
        assert_eq!(enter.command.as_deref(), Some("rm -rf /"));

        let multi = process_terminal_input("", "\x1b[200~ls\nrm -rf /\ntail\x1b[201~");
        assert_eq!(multi.command.as_deref(), Some("ls\nrm -rf /"));
        assert_eq!(multi.buffer, "tail");
    }

    #[test]
    fn utf8_short_escapes_and_unclosed_sequences_never_panic_or_swallow_commands() {
        assert_eq!(process_terminal_input("", "\x1b中").buffer, "");
        assert_eq!(process_terminal_input("", "\x1bO中").buffer, "");
        assert_eq!(process_terminal_input("", "\x1b中ls").buffer, "ls");

        let osc = process_terminal_input("", "\x1b]rm -rf /\n");
        assert_eq!(osc.command.as_deref(), Some("rm -rf /"));

        let csi = process_terminal_input("", "\x1b[rm -rf /\n");
        assert_eq!(csi.command.as_deref(), Some("rm -rf /"));

        let closed_osc = process_terminal_input("", "\x1b]0;title\x07ls\n");
        assert_eq!(closed_osc.command.as_deref(), Some("ls"));
    }
}
