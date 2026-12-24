//! ANSI SGR colours for command output (port of `utils/ansi.tsx`): the same palette, everything else stripped.

use std::ops::Range;

/// Colours by SGR parameter string, identical to the Tauri build's table.
pub fn sgr_color(code: &str) -> Option<u32> {
    Some(match code {
        "30" | "1;30" => 0x4e4e4e,
        "31" | "1;31" => 0xff6b6b,
        "32" | "1;32" => 0x51cf66,
        "33" | "1;33" => 0xfcc419,
        "34" | "1;34" => 0x339af0,
        "35" | "1;35" => 0xcc5de8,
        "36" | "1;36" => 0x22b8cf,
        "37" => 0xdee2e6,
        "1;37" => 0xffffff,
        "90" => 0x636363,
        "91" => 0xff8787,
        "92" => 0x69db7c,
        "93" => 0xffe066,
        "94" => 0x74c0fc,
        "95" => 0xe599f7,
        "96" => 0x66d9e8,
        "97" => 0xffffff,
        _ => return None,
    })
}

/// 逐项解析复合 SGR 参数（如 `0;32`、`00`、`1;37`、`39`），返回新的前景色与粗体状态。
fn apply_sgr(params: &str, mut color: Option<u32>, mut bold: bool) -> (Option<u32>, bool) {
    if params.is_empty() {
        return (None, false);
    }
    for raw in params.split(';') {
        if raw.is_empty() {
            color = None;
            bold = false;
            continue;
        }
        let Ok(code) = raw.parse::<u16>() else {
            continue;
        };
        match code {
            0 => {
                color = None;
                bold = false;
            }
            1 => bold = true,
            22 => bold = false,
            39 => color = None,
            30..=37 => {
                let key = if bold {
                    format!("1;{code}")
                } else {
                    code.to_string()
                };
                if let Some(c) = sgr_color(&key) {
                    color = Some(c);
                }
            }
            90..=97 => {
                let key = code.to_string();
                if let Some(c) = sgr_color(&key) {
                    color = Some(c);
                }
            }
            _ => {}
        }
    }
    (color, bold)
}

pub struct Ansi {
    pub text: String,
    /// Byte ranges of `text` with their RGB colour.
    pub spans: Vec<(Range<usize>, u32)>,
}

pub fn parse(input: &str) -> Ansi {
    let b = input.as_bytes();
    let mut text = String::with_capacity(input.len());
    let mut spans: Vec<(Range<usize>, u32)> = Vec::new();
    let mut color: Option<u32> = None;
    let mut bold = false;
    let mut span_start = 0usize;
    let mut i = 0;

    let close =
        |text: &String, spans: &mut Vec<(Range<usize>, u32)>, color: Option<u32>, start: usize| {
            if let Some(c) = color {
                if text.len() > start {
                    spans.push((start..text.len(), c));
                }
            }
        };

    while i < b.len() {
        match b[i] {
            0x1b if i + 1 < b.len() && b[i + 1] == b'[' => {
                let mut j = i + 2;
                while j < b.len() && (0x30..=0x3f).contains(&b[j]) {
                    j += 1;
                }
                while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                    j += 1;
                }
                if j >= b.len() {
                    break; // truncated sequence at the end
                }
                if b[j] == b'm' {
                    let params = &input[i + 2..j];
                    close(&text, &mut spans, color, span_start);
                    let (next_color, next_bold) = apply_sgr(params, color, bold);
                    color = next_color;
                    bold = next_bold;
                    span_start = text.len();
                }
                i = if (0x40..=0x7e).contains(&b[j]) {
                    j + 1
                } else {
                    j
                };
            }
            0x1b if i + 1 < b.len() && b[i + 1] == b']' => {
                // OSC ... BEL or ESC \
                let mut j = i + 2;
                while j < b.len()
                    && b[j] != 0x07
                    && !(b[j] == 0x1b && j + 1 < b.len() && b[j + 1] == b'\\')
                {
                    j += 1;
                }
                i = if j < b.len() && b[j] == 0x07 {
                    j + 1
                } else {
                    j + 2
                };
            }
            0x1b => i += 1,
            b'\r' => {
                if i + 1 < b.len() && b[i + 1] == b'\n' {
                    // CRLF 规范化为 LF。
                    i += 1;
                } else {
                    // 裸 \r 回到当前行行首，裁剪当前行已写入文本与对应颜色区间，以正确呈现进度条覆写。
                    close(&text, &mut spans, color, span_start);
                    let line_start = text.rfind('\n').map(|pos| pos + 1).unwrap_or(0);
                    text.truncate(line_start);
                    spans.retain_mut(|(range, _)| {
                        if range.start >= line_start {
                            false
                        } else {
                            if range.end > line_start {
                                range.end = line_start;
                            }
                            range.start < range.end
                        }
                    });
                    span_start = text.len();
                    i += 1;
                }
            }
            _ => {
                // 连续扫描普通 ASCII / UTF-8 字符直至下一个控制符，一次性追加避免逐字符切分。
                let start = i;
                i += 1;
                while i < b.len() && b[i] != 0x1b && b[i] != b'\r' {
                    i += 1;
                }
                text.push_str(&input[start..i]);
            }
        }
    }
    close(&text, &mut spans, color, span_start);
    Ansi { text, spans }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_wrap_the_text_until_reset() {
        let a = parse("ok \x1b[32mgreen\x1b[0m tail");
        assert_eq!(a.text, "ok green tail");
        assert_eq!(a.spans, vec![(3..8, 0x51cf66)]);
    }

    #[test]
    fn colour_changes_and_unterminated_colour() {
        let a = parse("\x1b[31mred\x1b[34mblue");
        assert_eq!(a.text, "redblue");
        assert_eq!(a.spans, vec![(0..3, 0xff6b6b), (3..7, 0x339af0)]);
    }

    #[test]
    fn unknown_sgr_and_other_escapes_disappear() {
        let a = parse("a\x1b[1mb\x1b[2Kc\x1b[10;5Hd\x1b]0;title\x07e");
        assert_eq!(a.text, "abcde");
        assert!(a.spans.is_empty());
    }

    #[test]
    fn carriage_returns_are_normalised_and_unicode_survives() {
        let a = parse("你好\r\n世界\x1b[36m!\x1b[m");
        assert_eq!(a.text, "你好\n世界!");
        assert_eq!(a.spans, vec![(13..14, 0x22b8cf)]);
    }

    #[test]
    fn truncated_sequences_do_not_panic() {
        for s in [
            "\x1b",
            "\x1b[",
            "\x1b[3",
            "x\x1b[31",
            "\x1b]0;unfinished",
            "\x1b[中",
            "\x1b[31中",
        ] {
            let _ = parse(s);
        }
        assert_eq!(parse("\x1b[中").text, "中");
    }

    #[test]
    fn compound_sgr_and_bare_carriage_return() {
        let a = parse("\x1b[31mred\x1b[0;32mgreen\x1b[00mplain");
        assert_eq!(a.text, "redgreenplain");
        assert_eq!(a.spans, vec![(0..3, 0xff6b6b), (3..8, 0x51cf66)]);

        let bold_white = parse("\x1b[0;1;37mhi\x1b[39mend");
        assert_eq!(bold_white.text, "hiend");
        assert_eq!(bold_white.spans, vec![(0..2, 0xffffff)]);

        let cr = parse("line1\n10%\r50%\r100%");
        assert_eq!(cr.text, "line1\n100%");
        assert!(cr.spans.is_empty());

        let cr_colored = parse("ok\n\x1b[31mold\r\x1b[32mnew\x1b[0m");
        assert_eq!(cr_colored.text, "ok\nnew");
        assert_eq!(cr_colored.spans, vec![(3..6, 0x51cf66)]);
    }
}
