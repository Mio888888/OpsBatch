//! Every `t!("...")` and dynamic translation key used by the app and workspace crates exists in both dictionaries.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn collect_workspace_sources() -> Vec<PathBuf> {
    let app_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = app_dir.parent().expect("workspace root");
    let mut files = Vec::new();
    rust_files(&app_dir.join("src"), &mut files);
    if let Ok(crates) = std::fs::read_dir(workspace_root.join("crates")) {
        for entry in crates.flatten() {
            let src = entry.path().join("src");
            if src.is_dir() {
                rust_files(&src, &mut files);
            }
        }
    }
    files.sort();
    files
}

#[test]
fn all_translation_keys_used_in_the_app_exist() {
    let files = collect_workspace_sources();
    assert!(!files.is_empty());
    let mut missing = Vec::new();
    let mut seen = BTreeSet::new();
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        let rel = f
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for key in extract_t_keys(&text) {
            seen.insert(key.clone());
            for lang in [ops_i18n::Language::ZhCn, ops_i18n::Language::EnUs] {
                if !ops_i18n::has_key(lang, &key) {
                    missing.push(format!("{rel}: {key} ({})", lang.code()));
                }
            }
        }
    }
    // Guard against scanner regressions: there are hundreds of keys across app + crates.
    assert!(
        seen.len() > 150,
        "scanner found only {} unique keys",
        seen.len()
    );

    // Keys constructed dynamically at runtime via enum helpers or `format!(...)`.
    let mut dynamic_keys: Vec<String> = Vec::new();
    for m in opsbatch_app::workbench::Mode::ALL {
        dynamic_keys.push(m.label_key().to_string());
    }
    for r in ["low", "medium", "high", "critical"] {
        let risk = opsbatch_app::library::model::Risk::parse(r);
        dynamic_keys.push(risk.label_key().to_string());
        dynamic_keys.push(risk.option_key().to_string());
        dynamic_keys.push(format!("ai.risk.{r}"));
    }
    for d in ["safe", "confirm", "block"] {
        dynamic_keys.push(format!("ai.decision.{d}"));
    }
    for p in ["linux", "windows", "both"] {
        dynamic_keys.push(format!("library.platformShort.{p}"));
    }
    for c in [
        "cleanup",
        "compose",
        "containers",
        "cpu",
        "deployment",
        "diagnostics",
        "disk",
        "images",
        "inspection",
        "log",
        "maintenance",
        "memory",
        "monitoring",
        "network",
        "other",
        "overview",
        "packageManagement",
        "process",
        "registry",
        "resources",
        "security",
        "service",
        "shell",
        "storage",
        "system",
        "systemInfo",
        "troubleshooting",
        "user",
        "volumes",
    ] {
        dynamic_keys.push(format!("library.category.{c}"));
    }
    for s in ["pending", "running", "success", "failed", "timeout"] {
        dynamic_keys.push(
            opsbatch_app::batch_exec::Status::parse(s)
                .label_key()
                .to_string(),
        );
    }
    for s in [
        "general",
        "appearance",
        "quickActions",
        "commandLib",
        "dockerLib",
        "scriptLib",
        "ai",
        "danger",
        "data",
    ] {
        dynamic_keys.push(format!("settings.sections.{s}"));
        dynamic_keys.push(format!("settings.sections.{s}Desc"));
    }
    for st in [
        "idle",
        "connecting",
        "connected",
        "disconnected",
        "terminated",
        "error",
    ] {
        dynamic_keys.push(format!("rdp.state.{st}"));
    }
    for op in [
        "rdp.opLeftButton",
        "rdp.opMiddleButton",
        "rdp.opRightButton",
        "rdp.opClick",
        "rdp.opDoubleClick",
        "rdp.opMove",
        "rdp.opDrag",
        "rdp.opScroll",
        "rdp.opAxisVertical",
        "rdp.opAxisHorizontal",
        "rdp.opType",
        "rdp.opKey",
        "rdp.opWait",
    ] {
        dynamic_keys.push(op.to_string());
    }
    for def in ops_ai::mcp_bridge::tool_definitions() {
        let name = def["name"].as_str().expect("tool definition has name");
        dynamic_keys.push(format!("mcpwin.tool.{name}"));
    }
    for m in ["observer", "confirm", "auto"] {
        dynamic_keys.push(format!("ncai.safety.permissionMode.{m}"));
        dynamic_keys.push(format!("mcpwin.mode.{m}"));
    }
    for st in ["openai", "anthropic", "google"] {
        dynamic_keys.push(format!("ncai.providers.style.{st}"));
    }
    for al in ["off", "unfocused", "always"] {
        dynamic_keys.push(format!("ncai.externalMcp.approvalAlert.{al}"));
    }
    for cl in ["codex", "claude", "grok", "cursor", "other"] {
        dynamic_keys.push(format!("ncai.externalMcp.client.{cl}"));
    }
    for key in &dynamic_keys {
        for lang in [ops_i18n::Language::ZhCn, ops_i18n::Language::EnUs] {
            if !ops_i18n::has_key(lang, key) {
                missing.push(format!("dynamic: {key} ({})", lang.code()));
            }
        }
    }

    assert!(
        missing.is_empty(),
        "missing translations:\n{}",
        missing.join("\n")
    );
}

/// Finds `t!("literal"` and multi-line `t!(\n    "literal"` occurrences across source files.
fn extract_t_keys(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b't' && bytes[i + 1] == b'!' {
            let before_ok =
                i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
            if before_ok {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'(' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        let start = j + 1;
                        if let Some(rel_end) = text[start..].find('"') {
                            let key = &text[start..start + rel_end];
                            if key.contains('.')
                                && key
                                    .chars()
                                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
                            {
                                out.push(key.to_string());
                            }
                            i = start + rel_end + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

#[test]
fn extractor_handles_multiline_and_qualified_calls() {
    let sample = r#"
        let a = t!("common.save");
        let b = ops_i18n::t!(
            "rdp.opClick",
            button = "x"
        );
        let c = format!("ignore.not_a_key");
        let d = my_print!("ignore.not_t");
    "#;
    assert_eq!(
        extract_t_keys(sample),
        vec!["common.save".to_string(), "rdp.opClick".to_string()]
    );
}
