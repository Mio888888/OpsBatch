//! Dangerous-command guard: pre-compiled regex rules checked when the user presses Enter in a terminal.

use std::sync::OnceLock;

use regex::Regex;

pub use ops_core::settings::DangerRule;

#[derive(Debug, Clone)]
pub struct CompiledDangerRule {
    pub name: String,
    pub regex: Regex,
}

fn ansi_or_control_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
            .expect("valid static ANSI/control regex")
    })
}

/// Strip terminal escape sequences (including bracketed paste markers) and non-newline control characters,
/// then normalize trivial shell evasions (redundant whitespace, backslashes/quotes inside command names)
/// so multi-line or pasted dangerous commands cannot bypass regex rules.
fn normalize_command_for_danger_check(cmd: &str) -> String {
    let stripped = ansi_or_control_re().replace_all(cmd, "");
    // 先将 CRLF 合并为单个 LF，避免续行符 `\<CR><LF>` 被拆成两个换行而绕过反混淆
    let crlf_normalized = stripped.replace("\r\n", "\n");
    let mut out = String::with_capacity(crlf_normalized.len());
    for (idx, line) in crlf_normalized.split(['\r', '\n']).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let mut prev_ws = false;
        for ch in line.trim().chars() {
            if ch == ' ' || ch == '\t' {
                if !prev_ws {
                    out.push(' ');
                    prev_ws = true;
                }
            } else {
                out.push(ch);
                prev_ws = false;
            }
        }
    }
    out
}

/// Compile enabled rules once (call again only when rules change). Invalid patterns are skipped.
pub fn compile_danger_rules(rules: &[DangerRule]) -> Vec<CompiledDangerRule> {
    rules
        .iter()
        .filter(|r| r.enabled)
        .filter_map(|r| {
            Regex::new(&r.pattern).ok().map(|regex| CompiledDangerRule {
                name: r.name.clone(),
                regex,
            })
        })
        .collect()
}

/// 剥离 shell 命令中成对的引号混淆、`$'\x..'` ANSI-C 引号、续行符（`\<换行>`）与转义反斜杠
/// （例如 `\rm`、`r\<换行>m`、`r'm'`、`r"m"`、`$'\x72\x6d'`、`'rm'`、`rm -'r'f`）。
fn deobfuscate_shell_quotes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        // 续行符 `\` + `\r\n` 或 `\` + `\n` 直接删除并拼接前后字符
        if chars[i] == '\\' && i + 1 < chars.len() {
            if chars[i + 1] == '\n' {
                i += 2;
                continue;
            }
            if chars[i + 1] == '\r' && chars.get(i + 2) == Some(&'\n') {
                i += 3;
                continue;
            }
        }
        // ANSI-C 引号 `$'...'`（支持 \xHH 十六进制、八进制及常见控制转义）
        if chars[i] == '$' && chars.get(i + 1) == Some(&'\'') {
            let mut j = i + 2;
            let mut bytes = Vec::new();
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '\'' {
                    closed = true;
                    break;
                }
                if chars[j] == '\\' && j + 1 < chars.len() {
                    let esc = chars[j + 1];
                    match esc {
                        'x' => {
                            let mut val = 0u8;
                            let mut digits = 0usize;
                            let mut k = j + 2;
                            while digits < 2 && k < chars.len() {
                                if let Some(d) = chars[k].to_digit(16) {
                                    val = (val << 4) | (d as u8);
                                    digits += 1;
                                    k += 1;
                                } else {
                                    break;
                                }
                            }
                            if digits > 0 {
                                bytes.push(val);
                                j = k;
                                continue;
                            }
                            bytes.push(b'x');
                            j += 2;
                        }
                        '0'..='7' => {
                            let mut val = 0u16;
                            let mut digits = 0usize;
                            let mut k = j + 1;
                            while digits < 3 && k < chars.len() {
                                if let Some(d) = chars[k].to_digit(8) {
                                    val = (val << 3) | (d as u16);
                                    digits += 1;
                                    k += 1;
                                } else {
                                    break;
                                }
                            }
                            bytes.push((val & 0xff) as u8);
                            j = k;
                        }
                        'n' => {
                            bytes.push(b'\n');
                            j += 2;
                        }
                        'r' => {
                            bytes.push(b'\r');
                            j += 2;
                        }
                        't' => {
                            bytes.push(b'\t');
                            j += 2;
                        }
                        'a' => {
                            bytes.push(0x07);
                            j += 2;
                        }
                        'b' => {
                            bytes.push(0x08);
                            j += 2;
                        }
                        'e' | 'E' => {
                            bytes.push(0x1b);
                            j += 2;
                        }
                        'f' => {
                            bytes.push(0x0c);
                            j += 2;
                        }
                        'v' => {
                            bytes.push(0x0b);
                            j += 2;
                        }
                        other => {
                            let mut buf = [0u8; 4];
                            bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                            j += 2;
                        }
                    }
                    continue;
                }
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(chars[j].encode_utf8(&mut buf).as_bytes());
                j += 1;
            }
            if closed {
                out.push_str(&String::from_utf8_lossy(&bytes));
                i = j + 1;
                continue;
            }
            out.push('$');
            i += 1;
            continue;
        }
        match chars[i] {
            '\'' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '\'') {
                    for &inner in &chars[i + 1..i + 1 + rel_end] {
                        out.push(inner);
                    }
                    i += rel_end + 2;
                    continue;
                }
                out.push('\'');
            }
            '"' => {
                let mut j = i + 1;
                let mut content = String::new();
                let mut closed = false;
                while j < chars.len() {
                    if chars[j] == '\\' && j + 1 < chars.len() {
                        if chars[j + 1] == '\n' {
                            j += 2;
                            continue;
                        }
                        if chars[j + 1] == '\r' && chars.get(j + 2) == Some(&'\n') {
                            j += 3;
                            continue;
                        }
                        content.push(chars[j + 1]);
                        j += 2;
                        continue;
                    }
                    if chars[j] == '"' {
                        closed = true;
                        break;
                    }
                    content.push(chars[j]);
                    j += 1;
                }
                if closed {
                    out.push_str(&content);
                    i = j + 1;
                    continue;
                }
                out.push('"');
            }
            '\\' if i + 1 < chars.len() => {
                out.push(chars[i + 1]);
                i += 2;
                continue;
            }
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// Names of all rules the command matches (checks both raw and control-stripped/normalized lines).
pub fn check_dangerous_command(compiled: &[CompiledDangerRule], cmd: &str) -> Vec<String> {
    let normalized = normalize_command_for_danger_check(cmd);
    let check_normalized = normalized != cmd;
    let deobfuscated = if normalized.contains(['\'', '"', '\\']) {
        let candidate = deobfuscate_shell_quotes(&normalized);
        (candidate != normalized && candidate != cmd).then_some(candidate)
    } else {
        None
    };
    compiled
        .iter()
        .filter(|r| {
            r.regex.is_match(cmd)
                || (check_normalized && r.regex.is_match(&normalized))
                || deobfuscated.as_deref().is_some_and(|d| r.regex.is_match(d))
        })
        .map(|r| r.name.clone())
        .collect()
}

/// Built-in patterns, identical to the backend seed list. Used as the fallback so a terminal is protected
/// from its first keystroke, before the stored rules (with user additions) have been loaded.
const DEFAULT_PATTERNS: &[(&str, &str, &str)] = &[
    (
        "builtin-rm-rf-danger",
        "rm -rf (危险路径)",
        r#"(?:^|[\s;|&(])(?:sudo\s+)?(?:/usr/bin/|/bin/)?rm\s+(?:--?[a-zA-Z0-9_-]+\s+)*(?:-[a-zA-Z]*[rR][a-zA-Z]*f[a-zA-Z]*|-[a-zA-Z]*f[a-zA-Z]*[rR][a-zA-Z]*|(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*f[a-zA-Z]*|--force)|(?:-[a-zA-Z]*f[a-zA-Z]*|--force)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive))(?:\s+--?[a-zA-Z0-9_-]+)*\s+['"]?[/.*~]"#,
    ),
    (
        "builtin-fork-bomb",
        "fork bomb",
        r#":\(\)\{\s*:\|:\&\s*\}\s*;"#,
    ),
    (
        "builtin-dd",
        "dd overwrite",
        r#"\bdd\s+(?:[^\n;|&]*\s)?of=/dev/"#,
    ),
    ("builtin-mkfs", "mkfs", r#"\bmkfs(?:\.|\s+-t\s+)"#),
    (
        "builtin-dev-sda",
        "/dev/sda redirect",
        r#"(?:>|tee\s+(?:-a\s+)?)\s*/dev/(?:sd[a-z]|nvme\d+n\d+|vd[a-z]|hd[a-z]|xvd[a-z])"#,
    ),
    (
        "builtin-chmod-777",
        "chmod 777 /",
        r#"\bchmod\s+(?:-R\s+0?777|0?777\s+-R|-R\s+a\+rwx)\s+/"#,
    ),
    (
        "builtin-chown-root",
        "chown /",
        r#"\bchown\s+-R\s+[\w.:-]+\s+/"#,
    ),
    ("builtin-shutdown", "shutdown", r#"\bshutdown\s+"#),
    ("builtin-reboot", "reboot", r#"\breboot\b"#),
    ("builtin-init", "init 0/6", r#"\binit\s+[06]\b"#),
    (
        "builtin-drop-db",
        "drop database",
        r#"(?:DROP|drop)\s+(?:DATABASE|database|SCHEMA|schema)"#,
    ),
    (
        "builtin-truncate",
        "truncate table",
        r#"(?i)\btruncate\s+table\s+\w"#,
    ),
    (
        "builtin-systemctl-critical",
        "systemctl stop critical",
        r#"\bsystemctl\s+(?:stop|disable|mask)\s+(?:--now\s+)?(?:sshd|nginx|docker|firewalld|NetworkManager|systemd)\b"#,
    ),
    (
        "builtin-iptables-flush",
        "iptables flush",
        r#"\b(?:iptables\s+(?:-F|--flush)|nft\s+flush\s+ruleset)"#,
    ),
    (
        "builtin-rm-var-log",
        "rm -rf var/log",
        r#"(?:^|[\s;|&(])(?:sudo\s+)?(?:/usr/bin/|/bin/)?rm\s+(?:--?[a-zA-Z0-9_-]+\s+)*(?:-[a-zA-Z]*[rR][a-zA-Z]*f[a-zA-Z]*|-[a-zA-Z]*f[a-zA-Z]*[rR][a-zA-Z]*|(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*f[a-zA-Z]*|--force)|(?:-[a-zA-Z]*f[a-zA-Z]*|--force)(?:\s+--?[a-zA-Z0-9_-]+)*\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*|--recursive))(?:\s+--?[a-zA-Z0-9_-]+)*\s+/var/log"#,
    ),
    ("builtin-wipefs", "wipefs", r#"\bwipefs\s+-a"#),
    (
        "builtin-passwd",
        "> /etc/passwd",
        r#"(?:>|tee\s+(?:-a\s+)?)\s*/etc/passwd"#,
    ),
    (
        "builtin-mv-devnull",
        "mv /* /dev/null",
        r#"\bmv\s+/\S*\s+/dev/null"#,
    ),
];

pub fn default_danger_rules() -> Vec<DangerRule> {
    DEFAULT_PATTERNS
        .iter()
        .map(|(id, name, pattern)| DangerRule {
            id: id.to_string(),
            name: name.to_string(),
            pattern: pattern.to_string(),
            enabled: true,
            is_builtin: true,
        })
        .collect()
}

pub fn default_compiled_danger_rules() -> Vec<CompiledDangerRule> {
    static DEFAULT_COMPILED: OnceLock<Vec<CompiledDangerRule>> = OnceLock::new();
    DEFAULT_COMPILED
        .get_or_init(|| compile_danger_rules(&default_danger_rules()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hits(cmd: &str) -> Vec<String> {
        check_dangerous_command(&default_compiled_danger_rules(), cmd)
    }

    #[test]
    fn every_default_pattern_compiles() {
        assert_eq!(
            default_compiled_danger_rules().len(),
            DEFAULT_PATTERNS.len()
        );
        assert_eq!(DEFAULT_PATTERNS.len(), 18);
    }

    #[test]
    fn flags_destructive_commands() {
        assert!(hits("rm -rf /").iter().any(|n| n.contains("rm -rf")));
        assert!(hits("rm -rf ~/").iter().any(|n| n.contains("rm -rf")));
        assert!(hits(":(){ :|:& };:").contains(&"fork bomb".to_string()));
        assert!(hits("dd if=/dev/zero of=/dev/sda").contains(&"dd overwrite".to_string()));
        assert!(hits("mkfs.ext4 /dev/sdb1").contains(&"mkfs".to_string()));
        assert!(hits("echo x > /dev/sda").contains(&"/dev/sda redirect".to_string()));
        assert!(hits("chmod -R 777 /").contains(&"chmod 777 /".to_string()));
        assert!(hits("shutdown -h now").contains(&"shutdown".to_string()));
        assert!(hits("sudo reboot").contains(&"reboot".to_string()));
        assert!(hits("init 0").contains(&"init 0/6".to_string()));
        assert!(hits("mysql -e 'DROP DATABASE prod'").contains(&"drop database".to_string()));
        assert!(hits("systemctl stop sshd").contains(&"systemctl stop critical".to_string()));
        assert!(hits("iptables -F").contains(&"iptables flush".to_string()));
        assert!(hits("wipefs -a /dev/sda").contains(&"wipefs".to_string()));
    }

    #[test]
    fn leaves_ordinary_commands_alone() {
        for cmd in [
            "ls -la",
            "rm -rf build",
            "systemctl status nginx",
            "echo hello",
            "git reset --hard",
            "cat /etc/passwd",
        ] {
            assert!(hits(cmd).is_empty(), "{cmd} -> {:?}", hits(cmd));
        }
    }

    #[test]
    fn disabled_and_invalid_rules_are_skipped() {
        let rules = vec![
            DangerRule {
                id: "1".into(),
                name: "off".into(),
                pattern: "foo".into(),
                enabled: false,
                is_builtin: false,
            },
            DangerRule {
                id: "2".into(),
                name: "bad".into(),
                pattern: "(".into(),
                enabled: true,
                is_builtin: false,
            },
            DangerRule {
                id: "3".into(),
                name: "custom".into(),
                pattern: "curl .*\\| sh".into(),
                enabled: true,
                is_builtin: false,
            },
        ];
        let compiled = compile_danger_rules(&rules);
        assert_eq!(compiled.len(), 1);
        assert_eq!(
            check_dangerous_command(&compiled, "curl http://x | sh"),
            vec!["custom".to_string()]
        );
        assert!(check_dangerous_command(&compiled, "foo").is_empty());
    }

    #[test]
    fn catches_common_evasion_variants_and_control_sequences() {
        for cmd in [
            "rm -fr /",
            "rm -r -f /",
            "rm --recursive --force /",
            "/bin/rm -rf /",
            "\\rm -rf /",
            "chown -R root:root /",
            "dd of=/dev/sda if=/dev/zero",
            "echo x > /dev/nvme0n1",
            "chmod 777 -R /",
            "systemctl disable --now sshd",
            "mkfs -t ext4 /dev/sdb1",
            "iptables --flush",
            "\x1b[200~rm -rf /\x1b[201~",
            "ls -la\nrm -rf /",
            "rm -Rf /",
            "rm -fR /",
            "rm -R -f /",
            "rm -rf --no-preserve-root /",
            "rm --no-preserve-root -rf /",
            "rm -rf -v /",
            "r'm' -rf /",
            "r\"m\" -rf /",
            "'rm' -rf /",
            "rm -'r'f /",
            "rm -Rf /var/log",
            "r\\\nm -rf /",
            "r\\\r\nm -rf /",
            "$'rm' -rf /",
            "$'\\x72\\x6d' -rf /",
            "rm $'-rf' /",
            "TRUNCATE TABLE users",
            "truncate table logs",
        ] {
            assert!(!hits(cmd).is_empty(), "expected {cmd:?} to be flagged");
        }
    }

    #[test]
    fn tightened_dd_and_truncate_rules_avoid_false_positives() {
        for benign in [
            "truncate -s 0 app.log",
            "truncate --size=0 /var/log/app.log",
            "dd if=backup.img of=copy.img bs=4M",
            "dd if=/dev/urandom of=/tmp/random.bin count=1",
        ] {
            assert!(
                hits(benign).is_empty(),
                "expected benign command {benign:?} not to be flagged, got {:?}",
                hits(benign)
            );
        }
        assert!(hits("dd if=/dev/zero of=/dev/sda").contains(&"dd overwrite".to_string()));
        assert!(hits("dd of=/dev/nvme0n1 if=img").contains(&"dd overwrite".to_string()));
        assert!(hits("truncate table orders").contains(&"truncate table".to_string()));
    }
}
