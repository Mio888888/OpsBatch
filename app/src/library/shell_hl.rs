//! Lightweight shell highlighter for command previews (port of `tokenizeShell` in CommandsInlinePanel.tsx).

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    Keyword,
    Builtin,
    Str,
    Variable,
    Operator,
    Comment,
    Number,
    Text,
}

// 严格按 ASCII 字典序排列以支持二分查找，新增关键字须同步维护升序（单测有校验）。
const KEYWORDS: &[&str] = &[
    "alias",
    "bg",
    "break",
    "builtin",
    "case",
    "command",
    "continue",
    "coproc",
    "declare",
    "disown",
    "do",
    "done",
    "echo",
    "elif",
    "else",
    "esac",
    "eval",
    "exec",
    "exit",
    "export",
    "false",
    "fg",
    "fi",
    "for",
    "function",
    "getopts",
    "hash",
    "if",
    "in",
    "jobs",
    "let",
    "local",
    "logout",
    "mapfile",
    "printf",
    "read",
    "readarray",
    "readonly",
    "return",
    "select",
    "set",
    "shift",
    "source",
    "suspend",
    "test",
    "then",
    "time",
    "trap",
    "true",
    "type",
    "typeset",
    "unalias",
    "unset",
    "until",
    "wait",
    "while",
];

// 严格按 ASCII 字典序排列以支持二分查找，新增内建命令须同步维护升序（单测有校验）。
const BUILTINS: &[&str] = &[
    "apt",
    "awk",
    "badblocks",
    "blkid",
    "cal",
    "cat",
    "chmod",
    "chown",
    "cp",
    "crontab",
    "curl",
    "cut",
    "date",
    "df",
    "diff",
    "dig",
    "dmesg",
    "dmidecode",
    "dnf",
    "docker",
    "dpkg",
    "du",
    "fdisk",
    "find",
    "firewall-cmd",
    "free",
    "fsck",
    "git",
    "grep",
    "gunzip",
    "gzip",
    "head",
    "host",
    "hostnamectl",
    "htop",
    "id",
    "ifconfig",
    "insmod",
    "iostat",
    "ip",
    "iptables",
    "journalctl",
    "kill",
    "killall",
    "kubectl",
    "last",
    "lastb",
    "ln",
    "ls",
    "lsblk",
    "lscpu",
    "lsmod",
    "lsof",
    "mkdir",
    "mkfs",
    "modprobe",
    "mount",
    "mpstat",
    "mv",
    "nc",
    "netstat",
    "nice",
    "nohup",
    "npm",
    "npx",
    "nslookup",
    "paste",
    "patch",
    "ping",
    "pip",
    "ps",
    "renice",
    "rm",
    "rmdir",
    "rmmod",
    "rpm",
    "rsync",
    "scp",
    "sed",
    "service",
    "sleep",
    "snap",
    "sort",
    "ss",
    "ssh",
    "sudo",
    "systemctl",
    "tail",
    "tar",
    "tee",
    "timeout",
    "top",
    "touch",
    "tr",
    "traceroute",
    "ufw",
    "umount",
    "uname",
    "uniq",
    "unzip",
    "uptime",
    "vmstat",
    "w",
    "wc",
    "wget",
    "who",
    "whoami",
    "xargs",
    "yum",
    "zip",
];

/// Token spans (byte ranges, covering the whole string) with their class.
pub fn tokenize(code: &str) -> Vec<(Range<usize>, Tok)> {
    let b = code.as_bytes();
    let n = b.len();
    let mut out: Vec<(Range<usize>, Tok)> = Vec::new();
    let push = |out: &mut Vec<(Range<usize>, Tok)>, r: Range<usize>, t: Tok| out.push((r, t));
    let mut i = 0;
    while i < n {
        let c = b[i];
        if c == b'#' {
            let s = i;
            while i < n && b[i] != b'\n' {
                i += 1;
            }
            push(&mut out, s..i, Tok::Comment);
        } else if c == b'\'' {
            let s = i;
            i += 1;
            while i < n && b[i] != b'\'' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            push(&mut out, s..i, Tok::Str);
        } else if c == b'"' {
            let s = i;
            i += 1;
            while i < n && b[i] != b'"' {
                if b[i] == b'\\' && i + 1 < n {
                    i += 1;
                }
                i += 1;
            }
            if i < n {
                i += 1;
            }
            push(&mut out, s..i.min(n), Tok::Str);
        } else if c == b'$' && i + 1 < n && b[i + 1] == b'{' {
            let s = i;
            i += 2;
            while i < n && b[i] != b'}' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            push(&mut out, s..i, Tok::Variable);
        } else if c == b'$'
            && i + 1 < n
            && (matches!(b[i + 1], b'?' | b'!' | b'$' | b'-' | b'_')
                || b[i + 1].is_ascii_alphabetic())
        {
            let s = i;
            i += 1;
            if b[i].is_ascii_alphabetic() || b[i] == b'_' {
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
            } else {
                i += 1;
            }
            push(&mut out, s..i, Tok::Variable);
        } else if matches!(c, b'|' | b'&' | b';' | b'>' | b'<') {
            let s = i;
            i += 1;
            if i < n && b[i] == c && c != b';' {
                i += 1;
            }
            push(&mut out, s..i, Tok::Operator);
        } else if c.is_ascii_digit()
            && (i == 0
                || b[i - 1].is_ascii_whitespace()
                || matches!(b[i - 1], b'/' | b'=' | b'<' | b'>'))
        {
            let s = i;
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
            push(&mut out, s..i, Tok::Number);
        } else if c.is_ascii_alphabetic() || matches!(c, b'_' | b'.' | b'/' | b'~' | b'-') {
            let s = i;
            while i < n
                && (b[i].is_ascii_alphanumeric()
                    || matches!(b[i], b'_' | b'.' | b'/' | b'~' | b'-'))
            {
                i += 1;
            }
            let w = &code[s..i];
            let t = if KEYWORDS.binary_search(&w).is_ok() {
                Tok::Keyword
            } else if BUILTINS.binary_search(&w).is_ok() {
                Tok::Builtin
            } else {
                Tok::Text
            };
            push(&mut out, s..i, t);
        } else {
            // One (possibly multi-byte) character of plain text.
            let ch_len = code[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            push(&mut out, i..i + ch_len, Tok::Text);
            i += ch_len;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(code: &str) -> Vec<(&str, Tok)> {
        tokenize(code)
            .into_iter()
            .filter(|(_, t)| *t != Tok::Text)
            .map(|(r, t)| (&code[r], t))
            .collect()
    }

    #[test]
    fn classifies_common_shell_constructs() {
        let k = kinds("sudo docker ps | grep \"web\" && echo $HOME ${NAME} # done");
        assert_eq!(
            k,
            vec![
                ("sudo", Tok::Builtin),
                ("docker", Tok::Builtin),
                ("ps", Tok::Builtin),
                ("|", Tok::Operator),
                ("grep", Tok::Builtin),
                ("\"web\"", Tok::Str),
                ("&&", Tok::Operator),
                ("echo", Tok::Keyword),
                ("$HOME", Tok::Variable),
                ("${NAME}", Tok::Variable),
                ("# done", Tok::Comment),
            ]
        );
    }

    #[test]
    fn spans_cover_the_whole_input_even_with_unterminated_quotes_and_unicode() {
        for code in [
            "echo 'unterminated",
            "echo \"half",
            "printf '你好' | tr a b",
            "$",
            "a;;b",
            "x > /tmp/1 2>&1",
        ] {
            let t = tokenize(code);
            let mut at = 0;
            for (r, _) in &t {
                assert_eq!(r.start, at, "gap in {code:?}");
                at = r.end;
            }
            assert_eq!(at, code.len(), "{code:?}");
        }
    }

    #[test]
    fn numbers_only_after_separators() {
        assert_eq!(
            kinds("sleep 10"),
            vec![("sleep", Tok::Builtin), ("10", Tok::Number)]
        );
        assert!(kinds("file2").is_empty());
    }

    #[test]
    fn keyword_and_builtin_tables_are_strictly_sorted() {
        assert!(KEYWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(BUILTINS.windows(2).all(|w| w[0] < w[1]));
    }
}
