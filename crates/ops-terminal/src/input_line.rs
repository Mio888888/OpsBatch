//! Local tracking of what the user typed on the current line, so the danger guard sees the full command at the
//! moment Enter is pressed (no dependence on remote echo or write-queue flushing).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputResult {
    pub buffer: String,
    /// `Some(cmd)` when a newline was seen: the submitted command (trimmed, non-empty).
    pub command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputLineState {
    pub buffer: String,
    /// 当前光标的字符索引（范围 `0..=buffer.chars().count()`）。
    pub cursor: usize,
}

impl InputLineState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 处理一批终端输入并原地更新行缓冲与光标位置，返回期间提交的命令。
    pub fn process(&mut self, data: &str) -> Option<String> {
        let (next_buffer, next_cursor, command) =
            apply_terminal_input(&self.buffer, self.cursor, data);
        self.buffer = next_buffer;
        self.cursor = next_cursor;
        command
    }
}

/// 识别并解析行编辑相关的 CSI 序列（左右方向键、Home/End、Delete）或安全跳过其他转义序列。
enum EscapeAction {
    CursorLeft,
    CursorRight,
    Home,
    End,
    Delete,
    Ignore,
}

/// 安全解析一条 ECMA-48 CSI / OSC / 短转义序列，返回消耗后的新字节索引与可选编辑动作。
fn parse_escape_sequence(data: &str, esc_idx: usize) -> (usize, EscapeAction) {
    const MAX_OSC_BYTES: usize = 4096;
    let bytes = data.as_bytes();
    let mut i = esc_idx + 1;
    if i >= bytes.len() {
        return (i, EscapeAction::Ignore);
    }

    if bytes[i] == b'[' {
        // 仅按 ECMA-48 剥离合法 CSI 序列；遇到畸形或未闭合序列时只跳过 `ESC [`，避免吞噬后续命令
        let params_start = i + 1;
        let mut j = params_start;
        while j < bytes.len() && (0x30..=0x3f).contains(&bytes[j]) {
            j += 1;
        }
        let params_end = j;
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
            let final_byte = bytes[j];
            let params = &data[params_start..params_end];
            let action = match (final_byte, params) {
                (b'D', "") | (b'D', "1") => EscapeAction::CursorLeft,
                (b'C', "") | (b'C', "1") => EscapeAction::CursorRight,
                (b'H', "") | (b'H', "1") | (b'~', "1") | (b'~', "7") => EscapeAction::Home,
                (b'F', "") | (b'F', "1") | (b'~', "4") | (b'~', "8") => EscapeAction::End,
                (b'~', "3") => EscapeAction::Delete,
                _ => EscapeAction::Ignore,
            };
            (j + 1, action)
        } else {
            (params_start, EscapeAction::Ignore)
        }
    } else if bytes[i] == b']' {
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
        (
            if terminated { j } else { content_start },
            EscapeAction::Ignore,
        )
    } else if bytes[i] == b'O' {
        // SS3 应用模式按键序列（如 ESC O D / ESC O C / ESC O H / ESC O F）
        i += 1;
        if let Some(ch) = data[i..].chars().next() {
            let action = match ch {
                'D' => EscapeAction::CursorLeft,
                'C' => EscapeAction::CursorRight,
                'H' => EscapeAction::Home,
                'F' => EscapeAction::End,
                _ => EscapeAction::Ignore,
            };
            (i + ch.len_utf8(), action)
        } else {
            (i, EscapeAction::Ignore)
        }
    } else if let Some(ch) = data[i..].chars().next() {
        // 短转义序列（例如 Alt+key）必须按完整 UTF-8 字符步进，避免落在多字节字符内部触发 panic
        (i + ch.len_utf8(), EscapeAction::Ignore)
    } else {
        (i, EscapeAction::Ignore)
    }
}

fn apply_terminal_input(
    buffer: &str,
    initial_cursor: usize,
    data: &str,
) -> (String, usize, Option<String>) {
    let mut chars: Vec<char> = buffer.chars().collect();
    let mut cursor = initial_cursor.min(chars.len());
    let mut submitted: Vec<String> = Vec::new();
    let bytes = data.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let (next_i, action) = parse_escape_sequence(data, i);
            i = next_i;
            match action {
                EscapeAction::CursorLeft => cursor = cursor.saturating_sub(1),
                EscapeAction::CursorRight => cursor = (cursor + 1).min(chars.len()),
                EscapeAction::Home => cursor = 0,
                EscapeAction::End => cursor = chars.len(),
                EscapeAction::Delete => {
                    if cursor < chars.len() {
                        chars.remove(cursor);
                    }
                }
                EscapeAction::Ignore => {}
            }
            continue;
        }

        let Some(ch) = data[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();

        match ch {
            '\r' | '\n' => {
                if ch == '\r' && data[i..].starts_with('\n') {
                    i += 1;
                }
                let line: String = chars.iter().collect();
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    submitted.push(trimmed.to_string());
                }
                chars.clear();
                cursor = 0;
            }
            // Ctrl+A 移至行首
            '\x01' => {
                cursor = 0;
            }
            // Ctrl+E 移至行尾
            '\x05' => {
                cursor = chars.len();
            }
            // Ctrl+K 删除光标至行尾
            '\x0b' => {
                chars.truncate(cursor);
            }
            // Backspace / DEL：删除光标前一个字符
            '\x7f' | '\x08' => {
                if cursor > 0 {
                    cursor -= 1;
                    chars.remove(cursor);
                }
            }
            // Ctrl+C 取消整行
            '\x03' => {
                chars.clear();
                cursor = 0;
            }
            // Ctrl+U 删除光标至行首（光标在行尾时即清空整行）
            '\x15' => {
                chars.drain(0..cursor);
                cursor = 0;
            }
            // Ctrl+W 删除光标前的一个单词
            '\x17' => {
                let mut start = cursor;
                while start > 0 && chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                chars.drain(start..cursor);
                cursor = start;
            }
            c if (c as u32) >= 32 || c == '\t' => {
                chars.insert(cursor, c);
                cursor += 1;
            }
            _ => {}
        }
    }

    (
        chars.into_iter().collect(),
        cursor,
        (!submitted.is_empty()).then(|| submitted.join("\n")),
    )
}

pub fn process_terminal_input(buffer: &str, data: &str) -> InputResult {
    let end_cursor = buffer.chars().count();
    let (next_buffer, _cursor, command) = apply_terminal_input(buffer, end_cursor, data);
    InputResult {
        buffer: next_buffer,
        command,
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

    #[test]
    fn cursor_editing_tracks_arrows_home_end_ctrl_ae_delete_and_ctrl_k() {
        // 利用左移补齐 `r` 构成 `rm -rf /`
        let res = process_terminal_input("rm -f /", "\x1b[D\x1b[D\x1b[Dr\r");
        assert_eq!(res.command.as_deref(), Some("rm -rf /"));

        // Home / End / Delete / Ctrl+A / Ctrl+E / Ctrl+K
        let mut st = InputLineState::new();
        assert_eq!(st.process("world"), None);
        assert_eq!(st.process("\x1b[Hhello "), None);
        assert_eq!(st.buffer, "hello world");
        assert_eq!(st.process("\x1b[F!"), None);
        assert_eq!(st.buffer, "hello world!");
        assert_eq!(st.process("\x01\x1b[C\x1b[3~"), None);
        assert_eq!(st.buffer, "hllo world!");
        assert_eq!(st.process("\x05\x1b[D\x0b"), None);
        assert_eq!(st.buffer, "hllo world");

        // Ctrl+U 在行中仅删除光标左侧
        assert_eq!(st.process("\x01\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x15"), None);
        assert_eq!(st.buffer, "world");

        // UTF-8 字符上左右移动与 Delete
        let mut utf = InputLineState::new();
        utf.process("你好世界");
        utf.process("\x1b[D\x1b[D\x1b[3~!");
        assert_eq!(utf.buffer, "你好!界");
    }
}
