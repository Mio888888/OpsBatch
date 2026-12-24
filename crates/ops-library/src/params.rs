//! `{{name:default}}` placeholders in quick-action commands and the `curl | bash` builder for remote scripts
//! (ports of `utils/quickActionParams.ts` and `utils/remoteScriptCommand.ts`).

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\{\{([A-Za-z0-9_]+)(?::([^}]+))?\}\}").expect("valid static placeholder regex")
    })
}

fn dollar_param_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\$\{([A-Za-z0-9_.-]+)\}").expect("valid static dollar param regex")
    })
}

fn is_valid_param_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let rest = name.strip_prefix('-').unwrap_or(name);
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn is_safe_bare_shell_token(token: &str) -> bool {
    !token.is_empty()
        && token.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '=' | '+')
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickActionParam {
    pub name: String,
    pub default_value: String,
}

/// Distinct placeholders in order of first appearance.
pub fn parse_quick_action_params(command: &str) -> Vec<QuickActionParam> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for c in placeholder_re().captures_iter(command) {
        let name = c[1].to_string();
        if seen.insert(name.clone()) {
            out.push(QuickActionParam {
                name,
                default_value: c.get(2).map(|m| m.as_str().to_string()).unwrap_or_default(),
            });
        }
    }
    out
}

/// 过滤控制字符与换行符，并根据占位符所在位置的引号上下文对参数值进行安全转义。
fn sanitize_and_escape_param_value(raw: &str, quote_ctx: Option<char>) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch != '\0' && !ch.is_control())
        .collect();
    if cleaned.is_empty() {
        return cleaned;
    }
    match quote_ctx {
        Some('\'') => cleaned.replace('\'', "'\\''"),
        Some('"') => {
            let mut out = String::with_capacity(cleaned.len());
            for ch in cleaned.chars() {
                if matches!(ch, '\\' | '"' | '$' | '`') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        }
        _ => {
            if is_safe_bare_shell_token(&cleaned) {
                cleaned
            } else {
                quote_shell_arg(&cleaned)
            }
        }
    }
}

/// 计算字符偏移 `target_byte` 之前的未闭合引号上下文（`None` / `Some('\'')` / `Some('"')`）。
fn quote_context_at(command: &str, target_byte: usize) -> Option<char> {
    let mut quote: Option<char> = None;
    let mut chars = command[..target_byte.min(command.len())].chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => {
                if c == '\\' {
                    let _ = chars.next();
                } else if c == '"' {
                    quote = None;
                }
            }
            _ => match c {
                '\\' => {
                    let _ = chars.next();
                }
                '\'' | '"' => quote = Some(c),
                _ => {}
            },
        }
    }
    quote
}

pub fn replace_quick_action_params(command: &str, values: &HashMap<String, String>) -> String {
    placeholder_re()
        .replace_all(command, |c: &regex::Captures| {
            let start = c.get(0).map(|m| m.start()).unwrap_or(0);
            let raw = match values.get(&c[1]) {
                Some(v) => v.as_str(),
                None => c.get(2).map(|m| m.as_str()).unwrap_or(""),
            };
            sanitize_and_escape_param_value(raw, quote_context_at(command, start))
        })
        .into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteScriptParam {
    pub name: String,
    pub default_value: String,
}

pub fn quote_shell_arg(value: &str) -> String {
    let sanitized: String = value
        .chars()
        .filter(|ch| *ch != '\0' && !ch.is_control())
        .collect();
    ops_core::security::shell_quote(&sanitized)
        .unwrap_or_else(|_| format!("'{}'", sanitized.replace('\'', "'\\''")))
}

fn build_args(params: &[RemoteScriptParam], values: &HashMap<String, String>) -> Vec<String> {
    let mut args = Vec::new();
    for p in params {
        if !is_valid_param_name(&p.name) {
            continue;
        }
        let value = values
            .get(&p.name)
            .unwrap_or(&p.default_value)
            .trim()
            .to_string();
        if value.is_empty() {
            continue;
        }
        if p.name == "args" {
            for token in value.split_whitespace() {
                if is_safe_bare_shell_token(token) {
                    args.push(token.to_string());
                } else {
                    args.push(quote_shell_arg(token));
                }
            }
        } else if p.name.starts_with('-') {
            args.push(p.name.clone());
            if value != "true" {
                args.push(quote_shell_arg(&value));
            }
        } else {
            args.push(format!("{}={}", p.name, quote_shell_arg(&value)));
        }
    }
    args
}

/// 校验远程脚本地址：仅允许 `http://` 或 `https://`（忽略大小写），且拒绝空白、控制字符或 NUL。
pub fn validate_remote_script_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err("仅支持 http:// 或 https:// 远程脚本地址".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err("远程脚本地址不能包含空白或控制字符".to_string());
    }
    Ok(trimmed)
}

pub fn try_build_remote_script_command(
    url: &str,
    params: &[RemoteScriptParam],
    values: &HashMap<String, String>,
) -> Result<String, String> {
    let valid_url = validate_remote_script_url(url)?;
    let args = build_args(params, values).join(" ");
    if args.is_empty() {
        Ok(format!(
            "curl -sSL -- {} | bash",
            quote_shell_arg(valid_url)
        ))
    } else {
        Ok(format!(
            "curl -sSL -- {} | bash -s -- {}",
            quote_shell_arg(valid_url),
            args
        ))
    }
}

pub fn build_remote_script_command(
    url: &str,
    params: &[RemoteScriptParam],
    values: &HashMap<String, String>,
) -> String {
    match try_build_remote_script_command(url, params, values) {
        Ok(cmd) => cmd,
        Err(err) => format!("echo {} >&2; false", quote_shell_arg(&err)),
    }
}

/// Replace `${NAME}` with the supplied value (or the parameter default) for every declared parameter
/// in a single pass so substituted values containing `${OTHER}` are never re-expanded.
pub fn resolve_command_params(
    command: &str,
    params: &[RemoteScriptParam],
    values: &HashMap<String, String>,
) -> String {
    let resolved_map: HashMap<&str, &str> = params
        .iter()
        .filter(|p| is_valid_param_name(&p.name))
        .map(|p| {
            let val = values
                .get(&p.name)
                .map(String::as_str)
                .unwrap_or(p.default_value.as_str());
            (p.name.as_str(), val)
        })
        .collect();
    dollar_param_re()
        .replace_all(command, |caps: &regex::Captures<'_>| {
            let start = caps.get(0).map(|m| m.start()).unwrap_or(0);
            match resolved_map.get(&caps[1]) {
                Some(val) => sanitize_and_escape_param_value(val, quote_context_at(command, start)),
                None => caps[0].to_string(),
            }
        })
        .into_owned()
}

/// The command that is inserted into a terminal for a library entry: remote scripts become `curl | bash`.
pub fn effective_command(
    command: &str,
    url: &str,
    params: &[RemoteScriptParam],
    values: &HashMap<String, String>,
) -> String {
    if url.is_empty() {
        resolve_command_params(command, params, values)
    } else {
        build_remote_script_command(url, params, values)
    }
}

/// 远程脚本预览抓取上限（512 KiB）。
const MAX_REMOTE_SCRIPT_BYTES: usize = 512 * 1024;

/// 拒绝访问本机回环、私网、链路本地及云元数据地址，防止 SSRF。
fn check_url_not_private(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("仅支持 http:// 或 https:// 脚本地址".to_string());
    }
    let Some(host) = url.host_str() else {
        return Err("远程脚本地址缺少主机名".to_string());
    };
    let lower = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower == "metadata.google.internal"
    {
        return Err("出于安全考虑，禁止访问本地或内网脚本地址".to_string());
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
                    || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
        if blocked {
            return Err("出于安全考虑，禁止访问本地或内网脚本地址".to_string());
        }
    }
    Ok(())
}

fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 5 {
                    return attempt.error("重定向次数过多");
                }
                if let Err(err) = check_url_not_private(attempt.url()) {
                    return attempt.error(err);
                }
                attempt.follow()
            });
            reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(redirect_policy)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// 抓取远程脚本源码供预览（校验 URL、拦截内网/重定向 SSRF，并施加 512 KiB 流式大小上限）。
pub async fn fetch_remote_script(url: &str) -> Result<String, String> {
    let trimmed = validate_remote_script_url(url)?;
    let parsed = reqwest::Url::parse(trimmed).map_err(|e| format!("无效的脚本地址: {e}"))?;
    check_url_not_private(&parsed)?;
    let client = shared_http_client()?;
    let mut resp = client.get(parsed).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let s = resp.status();
        return Err(format!(
            "HTTP {} {}",
            s.as_u16(),
            s.canonical_reason().unwrap_or("")
        ));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_REMOTE_SCRIPT_BYTES as u64 {
            return Err(format!(
                "远程脚本超过 {} KiB 上限",
                MAX_REMOTE_SCRIPT_BYTES / 1024
            ));
        }
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len().saturating_add(chunk.len()) > MAX_REMOTE_SCRIPT_BYTES {
            return Err(format!(
                "远程脚本超过 {} KiB 上限",
                MAX_REMOTE_SCRIPT_BYTES / 1024
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| format!("远程脚本不是有效的 UTF-8 文本: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> RemoteScriptParam {
        RemoteScriptParam {
            name: name.into(),
            default_value: String::new(),
        }
    }
    fn vals(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }
    const ECS: &str = "https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh";

    #[test]
    fn omits_empty_remote_script_parameters() {
        let c = build_remote_script_command(ECS, &[p("-m"), p("-en"), p("args")], &HashMap::new());
        assert_eq!(
            c,
            "curl -sSL -- 'https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh' | bash"
        );
    }

    #[test]
    fn passes_non_empty_option_parameters_to_bash_argv() {
        let c = build_remote_script_command(
            ECS,
            &[p("-m"), p("-banup"), p("args")],
            &vals(&[
                ("-m", "1"),
                ("-banup", "true"),
                ("args", "-base -ctype gb5"),
            ]),
        );
        assert_eq!(c, "curl -sSL -- 'https://raw.githubusercontent.com/spiritLHLS/ecs/main/ecs.sh' | bash -s -- -m '1' -banup -base -ctype gb5");
    }

    #[test]
    fn quotes_parameter_values_passed_as_argv() {
        let c = build_remote_script_command(
            "https://example.com/install.sh",
            &[p("--name"), p("--path")],
            &vals(&[("--name", "mio's app"), ("--path", "/opt/Ops Batch")]),
        );
        assert_eq!(c, "curl -sSL -- 'https://example.com/install.sh' | bash -s -- --name 'mio'\\''s app' --path '/opt/Ops Batch'");
    }

    #[test]
    fn named_parameters_become_assignments_and_defaults_apply() {
        let params = [RemoteScriptParam {
            name: "VERSION".into(),
            default_value: "1.2".into(),
        }];
        assert!(
            build_remote_script_command("https://x/y.sh", &params, &HashMap::new())
                .ends_with("bash -s -- VERSION='1.2'")
        );
    }

    #[test]
    fn placeholders_parse_once_in_order_with_defaults() {
        let ps = parse_quick_action_params("tail -n {{lines:100}} {{file}} && echo {{lines}}");
        assert_eq!(
            ps,
            vec![
                QuickActionParam {
                    name: "lines".into(),
                    default_value: "100".into()
                },
                QuickActionParam {
                    name: "file".into(),
                    default_value: String::new()
                }
            ]
        );
        assert!(parse_quick_action_params("ls -la").is_empty());
    }

    #[test]
    fn placeholders_are_replaced_with_values_or_fallbacks() {
        let out = replace_quick_action_params(
            "tail -n {{lines:100}} {{file}}",
            &vals(&[("file", "/var/log/syslog")]),
        );
        assert_eq!(out, "tail -n 100 /var/log/syslog");
        let out = replace_quick_action_params("echo {{x:a}}", &vals(&[("x", "")]));
        assert_eq!(
            out, "echo ",
            "an explicit empty value wins over the default"
        );
    }

    #[test]
    fn dollar_brace_parameters_are_substituted_with_defaults() {
        let params = [
            RemoteScriptParam {
                name: "NAME".into(),
                default_value: "web".into(),
            },
            RemoteScriptParam {
                name: "PORT".into(),
                default_value: "80".into(),
            },
        ];
        let v = vals(&[("PORT", "8080")]);
        assert_eq!(
            resolve_command_params("docker logs ${NAME} -p ${PORT} ${NAME}", &params, &v),
            "docker logs web -p 8080 web"
        );
        assert_eq!(
            resolve_command_params("echo $HOME ${UNDECLARED}", &params, &v),
            "echo $HOME ${UNDECLARED}"
        );
    }

    #[test]
    fn effective_command_prefers_the_remote_url() {
        let none = HashMap::new();
        assert_eq!(effective_command("ls", "", &[], &none), "ls");
        assert_eq!(
            effective_command("ignored", "https://x/y.sh", &[], &none),
            "curl -sSL -- 'https://x/y.sh' | bash"
        );
        assert!(try_build_remote_script_command("file:///etc/passwd", &[], &none).is_err());
        assert!(try_build_remote_script_command("-K/etc/curlrc", &[], &none).is_err());
        assert!(try_build_remote_script_command("https://x/y.sh\nrm -rf /", &[], &none).is_err());
        let bad = build_remote_script_command("file:///etc/passwd", &[], &none);
        assert!(!bad.contains("curl "));
    }

    #[test]
    fn rejects_invalid_param_names_quotes_metachars_and_avoids_double_expansion() {
        let c = build_remote_script_command(
            "https://example.com/install.sh",
            &[p("-m;id"), p("args")],
            &vals(&[("-m;id", "1"), ("args", "-base; $(id)")]),
        );
        assert!(!c.contains("-m;id"));
        assert!(c.contains("'-base;' '$(id)'"), "{c}");

        let params = [
            RemoteScriptParam {
                name: "A".into(),
                default_value: String::new(),
            },
            RemoteScriptParam {
                name: "B".into(),
                default_value: "secret".into(),
            },
        ];
        let out = resolve_command_params("echo ${A} ${B}", &params, &vals(&[("A", "${B}")]));
        assert_eq!(out, "echo '${B}' secret");

        // 过滤控制字符/换行并对未加引号的注入参数安全转义
        let injected = replace_quick_action_params(
            "echo {{msg}} \"{{q}}\"",
            &vals(&[("msg", "hi\n; id"), ("q", "a\"$(id)")]),
        );
        assert_eq!(injected, "echo 'hi; id' \"a\\\"\\$(id)\"");
    }
}
