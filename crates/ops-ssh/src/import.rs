use ops_core::db::Database;
use rusqlite::params;
use std::collections::HashSet;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImportResult {
    pub total: u32,
    pub imported: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

struct ValidatedCsvHost {
    line_no: usize,
    name: String,
    ip: String,
    port: i32,
    auth_type: String,
    os: String,
    tags: String,
    group_id: Option<String>,
    remark: String,
}

/// Strict RFC 4180 CSV parser supporting UTF-8 BOM stripping, quoted fields, `""` escapes, embedded commas/newlines, and strict closing-quote checks.
fn parse_csv_records(content: &str) -> Result<Vec<(usize, Vec<String>)>, String> {
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let mut records: Vec<(usize, Vec<String>)> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut just_closed_quote = false;
    let mut field_started = false;
    let mut line_no = 1usize;
    let mut row_start_line = 1usize;
    let mut chars = content.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                    just_closed_quote = true;
                }
            } else {
                if ch == '\n' {
                    line_no += 1;
                }
                field.push(ch);
            }
            continue;
        }

        if just_closed_quote {
            match ch {
                ',' => {
                    just_closed_quote = false;
                    row.push(std::mem::take(&mut field));
                    field_started = false;
                    continue;
                }
                '\r' => {
                    just_closed_quote = false;
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    if !(row.len() == 1 && row[0].is_empty()) {
                        records.push((row_start_line, std::mem::take(&mut row)));
                    } else {
                        row.clear();
                    }
                    line_no += 1;
                    row_start_line = line_no;
                    field_started = false;
                    continue;
                }
                '\n' => {
                    just_closed_quote = false;
                    row.push(std::mem::take(&mut field));
                    if !(row.len() == 1 && row[0].is_empty()) {
                        records.push((row_start_line, std::mem::take(&mut row)));
                    } else {
                        row.clear();
                    }
                    line_no += 1;
                    row_start_line = line_no;
                    field_started = false;
                    continue;
                }
                other => {
                    return Err(format!(
                        "CSV 格式错误：第 {} 行闭合引号后出现非法字符 '{}'",
                        row_start_line, other
                    ));
                }
            }
        }

        match ch {
            '"' if !field_started => {
                in_quotes = true;
                field_started = true;
            }
            '"' => {
                return Err(format!(
                    "CSV 格式错误：第 {} 行未加引号字段中出现双引号",
                    row_start_line
                ));
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                if !(row.len() == 1 && row[0].is_empty()) {
                    records.push((row_start_line, std::mem::take(&mut row)));
                } else {
                    row.clear();
                }
                line_no += 1;
                row_start_line = line_no;
                field_started = false;
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                if !(row.len() == 1 && row[0].is_empty()) {
                    records.push((row_start_line, std::mem::take(&mut row)));
                } else {
                    row.clear();
                }
                line_no += 1;
                row_start_line = line_no;
                field_started = false;
            }
            other => {
                field.push(other);
                field_started = true;
            }
        }
    }

    if in_quotes {
        return Err(format!(
            "CSV 格式错误：第 {} 行存在未闭合的双引号",
            row_start_line
        ));
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        if !(row.len() == 1 && row[0].is_empty()) {
            records.push((row_start_line, row));
        }
    }
    Ok(records)
}

fn normalize_csv_tags(raw: Option<&String>) -> Result<String, String> {
    let trimmed = raw.map(|s| s.trim()).unwrap_or("");
    if trimmed.is_empty() {
        return Ok("[]".to_string());
    }
    if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(trimmed) {
        let mut tags = Vec::with_capacity(arr.len());
        for elem in arr {
            match elem {
                serde_json::Value::String(s) => {
                    let t = s.trim();
                    if !t.is_empty() {
                        tags.push(t.to_string());
                    }
                }
                _ => {
                    return Err("tags JSON 数组元素必须全部为字符串".to_string());
                }
            }
        }
        return serde_json::to_string(&tags).map_err(|e| e.to_string());
    }
    let items: Vec<&str> = trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split([',', ';'])
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .collect();
    serde_json::to_string(&items).map_err(|e| e.to_string())
}

fn format_csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub fn import_hosts_csv(
    db: &Database,
    csv_content: String,
    mode: String,
) -> Result<ImportResult, String> {
    import_hosts_csv_with_registry(db, None, csv_content, mode)
}

pub fn import_hosts_csv_with_registry(
    db: &Database,
    registry: Option<&crate::ssh::SshConnectionRegistry>,
    csv_content: String,
    mode: String,
) -> Result<ImportResult, String> {
    if mode != "overwrite" && mode != "incremental" {
        return Err(format!(
            "不支持的导入模式: {}（仅支持 overwrite 或 incremental）",
            mode
        ));
    }

    // Parse and validate ALL records before touching the database so overwrite mode never wipes on bad input.
    let records = parse_csv_records(&csv_content)?;
    if records.is_empty() {
        return Err("CSV file is empty".to_string());
    }

    let mut result = ImportResult {
        total: 0,
        imported: 0,
        skipped: 0,
        errors: Vec::new(),
    };
    let mut validated: Vec<ValidatedCsvHost> = Vec::new();

    // Skip header record
    for (line_no, fields) in records.into_iter().skip(1) {
        result.total += 1;
        let name = fields.first().map(|s| s.trim()).unwrap_or("");
        let ip = fields.get(1).map(|s| s.trim()).unwrap_or("");

        if name.is_empty() || ip.is_empty() {
            result
                .errors
                .push(format!("line {}: name or ip is empty", line_no));
            result.skipped += 1;
            continue;
        }

        let port: i32 = match fields.get(2).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            Some(raw_port) => match raw_port.parse::<u16>() {
                Ok(p) if p > 0 => p as i32,
                _ => {
                    result
                        .errors
                        .push(format!("line {}: invalid port '{}'", line_no, raw_port));
                    result.skipped += 1;
                    continue;
                }
            },
            None => 22,
        };
        let auth_type = fields
            .get(3)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("password")
            .to_string();
        if auth_type != "password" && auth_type != "key" {
            result.errors.push(format!(
                "line {}: invalid auth_type '{}' (must be password or key)",
                line_no, auth_type
            ));
            result.skipped += 1;
            continue;
        }
        let os = fields
            .get(4)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("linux")
            .to_string();
        let tags = match normalize_csv_tags(fields.get(5)) {
            Ok(tags) => tags,
            Err(err) => {
                result.errors.push(format!("line {}: {}", line_no, err));
                result.skipped += 1;
                continue;
            }
        };
        let group_id = fields
            .get(6)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let remark = fields
            .get(7)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        validated.push(ValidatedCsvHost {
            line_no,
            name: name.to_string(),
            ip: ip.to_string(),
            port,
            auth_type,
            os,
            tags,
            group_id,
            remark,
        });
    }

    if mode == "overwrite" && validated.is_empty() {
        return Err(format!(
            "overwrite 模式拒绝空数据或无任何有效主机的 CSV（有效 0 条，错误 {} 条）",
            result.errors.len()
        ));
    }

    let mut conn = db.pool.get().map_err(|e| e.to_string())?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    let old_host_scopes: Vec<(String, String)> = if mode == "overwrite" {
        let mut stmt = tx
            .prepare("SELECT id, ip, port, COALESCE(jump_chain, '[]') FROM hosts")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i32>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        drop(stmt);
        // 在删库前用内存索引计算旧主机的端点/跳板作用域 HostKey 键名
        let endpoint_by_id: std::collections::HashMap<&str, (&str, u16)> = rows
            .iter()
            .filter_map(|(hid, ip, port, _)| {
                u16::try_from(*port)
                    .ok()
                    .filter(|&p| p > 0)
                    .map(|p| (hid.as_str(), (ip.as_str(), p)))
            })
            .collect();
        let scopes = rows
            .iter()
            .map(|(old_id, old_ip, old_port, jc)| {
                let port_u16 = (*old_port).clamp(0, u16::MAX as i32) as u16;
                let chain: Vec<String> = serde_json::from_str(jc).unwrap_or_default();
                let scope = if chain.is_empty() {
                    crate::ssh::endpoint_host_key_id(old_ip, port_u16)
                } else {
                    let mut jump_eps = Vec::with_capacity(chain.len());
                    let mut resolved = true;
                    for jid in &chain {
                        if let Some(&(jip, jport)) = endpoint_by_id.get(jid.as_str()) {
                            jump_eps.push((jip.to_string(), jport));
                        } else {
                            resolved = false;
                            break;
                        }
                    }
                    if resolved {
                        crate::ssh::scoped_host_key_id(&jump_eps, old_ip, port_u16)
                    } else {
                        crate::ssh::endpoint_host_key_id(old_ip, port_u16)
                    }
                };
                (old_id.clone(), scope)
            })
            .collect();
        tx.execute("DELETE FROM hosts", [])
            .map_err(|e| e.to_string())?;
        scopes
    } else {
        Vec::new()
    };

    let mut existing_endpoints: HashSet<(String, i32)> = if mode == "incremental" {
        let mut stmt = tx
            .prepare("SELECT ip, port FROM hosts")
            .map_err(|e| e.to_string())?;
        let eps = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)?))
            })
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .collect();
        eps
    } else {
        HashSet::new()
    };

    let mut new_scopes: HashSet<String> = HashSet::new();
    {
        let mut insert_stmt = tx
            .prepare(
                "INSERT INTO hosts (id, name, ip, port, auth_type, os, tags, group_id, remark) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| e.to_string())?;
        for row in validated {
            if mode == "incremental" && !existing_endpoints.insert((row.ip.clone(), row.port)) {
                result.skipped += 1;
                continue;
            }
            let id = uuid::Uuid::new_v4().to_string();
            match insert_stmt.execute(params![
                id,
                row.name,
                row.ip,
                row.port,
                row.auth_type,
                row.os,
                row.tags,
                row.group_id,
                row.remark
            ]) {
                Ok(_) => {
                    result.imported += 1;
                    if mode == "overwrite" {
                        new_scopes
                            .insert(crate::ssh::endpoint_host_key_id(&row.ip, row.port as u16));
                    }
                }
                Err(e) => {
                    result.errors.push(format!("line {}: {}", row.line_no, e));
                    result.skipped += 1;
                }
            }
        }
    }

    tx.commit().map_err(|e| e.to_string())?;

    for (old_id, old_scope) in old_host_scopes {
        if let Some(reg) = registry {
            reg.remove_connections_for_host(&old_id);
            reg.forget_config(&old_id);
        }
        // 仅当旧端点/跳板作用域不再被新导入主机集合引用时才删除 HostKey，防止 TOFU 降级
        let ep_to_delete = (!new_scopes.contains(&old_scope)).then_some(old_scope.as_str());
        let _ = ops_core::keychain::delete_host_secrets(&old_id, ep_to_delete);
    }

    Ok(result)
}
pub fn export_hosts_csv(db: &Database) -> Result<String, String> {
    let conn = db.pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT name, ip, port, auth_type, os, tags, group_id, remark FROM hosts ORDER BY name",
        )
        .map_err(|e| e.to_string())?;

    let mut csv = String::from("name,ip,port,auth_type,os,tags,group_id,remark\n");
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i32>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    for row in rows {
        let (name, ip, port, auth_type, os, tags, group_id, remark) =
            row.map_err(|e| e.to_string())?;
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{}\n",
            format_csv_field(&name),
            format_csv_field(&ip),
            port,
            format_csv_field(&auth_type),
            format_csv_field(&os),
            format_csv_field(&tags),
            format_csv_field(&group_id.unwrap_or_default()),
            format_csv_field(&remark),
        ));
    }

    Ok(csv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4180_csv_roundtrips_quoted_commas_newlines_and_json_tags() {
        let core = ops_core::Core::open_temp("csv-rfc4180").unwrap();
        let csv = "name,ip,port,auth_type,os,tags,group_id,remark\n\"web, 1\",10.2.0.1,22,password,linux,\"[\"\"prod\"\",\"\"web\"\"]\",,\"line1\nline2 \"\"quoted\"\"\"\n";
        let res = import_hosts_csv(&core.db, csv.into(), "incremental".into()).unwrap();
        assert_eq!((res.total, res.imported, res.skipped), (1, 1, 0), "{res:?}");

        let exported = export_hosts_csv(&core.db).unwrap();
        // Re-importing our own export in overwrite mode preserves all fields losslessly.
        let res2 = import_hosts_csv(&core.db, exported, "overwrite".into()).unwrap();
        assert_eq!(
            (res2.total, res2.imported, res2.skipped),
            (1, 1, 0),
            "{res2:?}"
        );

        let conn = core.db.pool.get().unwrap();
        let (name, tags, remark): (String, String, String) = conn
            .query_row(
                "SELECT name, tags, remark FROM hosts WHERE ip='10.2.0.1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, "web, 1");
        assert_eq!(tags, r#"["prod","web"]"#);
        assert_eq!(remark, "line1\nline2 \"quoted\"");
    }

    #[test]
    fn overwrite_does_not_wipe_existing_hosts_when_csv_is_malformed() {
        let core = ops_core::Core::open_temp("csv-safe-overwrite").unwrap();
        let good = "name,ip,port,auth_type,os,tags,group_id,remark\nweb,10.3.0.1,22,password,linux,[],,ok\n";
        import_hosts_csv(&core.db, good.into(), "incremental".into()).unwrap();

        let malformed = "name,ip\n\"unclosed,10.3.0.2";
        assert!(import_hosts_csv(&core.db, malformed.into(), "overwrite".into()).is_err());

        let count: i64 = core
            .db
            .pool
            .get()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM hosts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "existing hosts must survive failed overwrite");

        // 仅有表头或全校验失败的 CSV 在 overwrite 模式下也绝不可清库
        let header_only = "name,ip,port,auth_type,os,tags,group_id,remark\n";
        assert!(import_hosts_csv(&core.db, header_only.into(), "overwrite".into()).is_err());
        let invalid_auth = "name,ip,port,auth_type\nbad,10.3.0.3,22,kerberos\n";
        assert!(import_hosts_csv(&core.db, invalid_auth.into(), "overwrite".into()).is_err());
        let bom_multi_port =
            "\u{FEFF}name,ip,port,auth_type\nweb1,10.3.0.1,2201,password\nweb2,10.3.0.1,2202,key\n";
        let r = import_hosts_csv(&core.db, bom_multi_port.into(), "incremental".into()).unwrap();
        assert_eq!(r.imported, 2, "同 IP 不同端口与 BOM 应成功导入");
    }

    #[test]
    fn overwrite_preserves_host_keys_for_retained_endpoints_and_cleans_removed_ones() {
        let core = ops_core::Core::open_temp("csv-host-key-preserve").unwrap();
        let kept_ip = "10.99.0.1";
        let removed_ip = "10.99.0.2";
        let jump_target_ip = "10.99.0.3";
        let bastion_id = "bastion-csv-test";
        let target_id = "target-csv-test";

        {
            let conn = core.db.pool.get().unwrap();
            conn.execute(
                "INSERT INTO hosts (id, name, ip, port, auth_type, os, tags, remark, jump_chain) VALUES (?1, 'bastion', ?2, 22, 'password', 'linux', '[]', '', '[]')",
                params![bastion_id, kept_ip],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO hosts (id, name, ip, port, auth_type, os, tags, remark, jump_chain) VALUES (?1, 'removed', ?2, 22, 'password', 'linux', '[]', '', '[]')",
                params!["removed-csv-test", removed_ip],
            )
            .unwrap();
            let jc = serde_json::to_string(&[bastion_id]).unwrap();
            conn.execute(
                "INSERT INTO hosts (id, name, ip, port, auth_type, os, tags, remark, jump_chain) VALUES (?1, 'inner', ?2, 22, 'password', 'linux', '[]', '', ?3)",
                params![target_id, jump_target_ip, jc],
            )
            .unwrap();
        }

        let kept_ep = crate::ssh::endpoint_host_key_id(kept_ip, 22);
        let removed_ep = crate::ssh::endpoint_host_key_id(removed_ip, 22);
        let scoped_ep = crate::ssh::scoped_host_key_id(&[(kept_ip.into(), 22)], jump_target_ip, 22);
        ops_core::keychain::store_ssh_host_key(&kept_ep, "SHA256:kept").unwrap();
        ops_core::keychain::store_ssh_host_key(&removed_ep, "SHA256:removed").unwrap();
        ops_core::keychain::store_ssh_host_key(&scoped_ep, "SHA256:scoped").unwrap();
        ops_core::keychain::store_host_password(bastion_id, "old-pass").unwrap();

        let csv = format!(
            "name,ip,port,auth_type,os,tags,group_id,remark\nbastion-new,{kept_ip},22,password,linux,[],,ok\n"
        );
        import_hosts_csv(&core.db, csv, "overwrite".into()).unwrap();

        assert_eq!(
            ops_core::keychain::get_ssh_host_key(&kept_ep).unwrap(),
            "SHA256:kept",
            "被新导入主机集合引用的端点 HostKey 必须保留"
        );
        assert!(
            ops_core::keychain::get_ssh_host_key(&removed_ep).is_err(),
            "不再被引用的直连端点 HostKey 应被删除"
        );
        assert!(
            ops_core::keychain::get_ssh_host_key(&scoped_ep).is_err(),
            "不再被引用的跳板作用域 HostKey 应被删除"
        );
        assert!(
            ops_core::keychain::get_host_password(bastion_id).is_err(),
            "旧主机 ID 的密码凭据应被清理"
        );

        let _ = ops_core::keychain::delete_ssh_host_key(&kept_ep);
    }
}
