use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_RECORDING_READ_BYTES: u64 = 16 * 1024 * 1024;

fn validate_recording_id(label: &str, id: &str) -> Result<(), String> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(format!("invalid {label}: {id}"));
    }
    Ok(())
}

/// Asciinema v2 format header
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsciinemaHeader {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp: u64,
    pub env: AsciinemaEnv,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsciinemaEnv {
    pub term: String,
    pub shell: String,
}

/// Write asciinema recording for an execution session
pub fn write_asciinema_recording(
    core: &crate::Core,
    history_id: String,
    host_id: String,
    _host_name: String,
    command: String,
    output: String,
) -> Result<String, String> {
    validate_recording_id("history_id", &history_id)?;
    validate_recording_id("host_id", &host_id)?;
    let app_data_dir = core.data_dir().to_path_buf();
    let recordings_dir = app_data_dir.join("recordings");
    fs::create_dir_all(&recordings_dir).map_err(|e| e.to_string())?;

    let filename = format!("{}_{}.cast", history_id, host_id);
    let filepath = recordings_dir.join(&filename);

    let start_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Header
    let header = AsciinemaHeader {
        version: 2,
        width: 200,
        height: 50,
        timestamp: start_time,
        env: AsciinemaEnv {
            term: "xterm-256color".into(),
            shell: "/bin/bash".into(),
        },
    };

    let mut file_opts = OpenOptions::new();
    file_opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file_opts.mode(0o600);
    }
    let file = file_opts.open(&filepath).map_err(|e| e.to_string())?;
    let _ = crate::security::set_private_file_permissions(&filepath);
    let mut writer = BufWriter::new(file);
    serde_json::to_writer(&mut writer, &header).map_err(|e| e.to_string())?;
    writer.write_all(b"\n").map_err(|e| e.to_string())?;

    // Command line as first output event [time, "o", "content"]
    let mut line_buf = String::with_capacity(command.len() + 2);
    line_buf.push_str(&command);
    line_buf.push_str("\r\n");
    writer
        .write_all(b"[0.000000, \"o\", ")
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut writer, &line_buf).map_err(|e| e.to_string())?;
    writer.write_all(b"]").map_err(|e| e.to_string())?;

    // Output with incremental timing (simulate streaming at ~10ms per line)
    let mut elapsed = 0.05; // small delay after command prompt
    for line in output.split('\n') {
        line_buf.clear();
        line_buf.push_str(line);
        line_buf.push_str("\r\n");
        write!(writer, "\n[{elapsed:.6}, \"o\", ").map_err(|e| e.to_string())?;
        serde_json::to_writer(&mut writer, &line_buf).map_err(|e| e.to_string())?;
        writer.write_all(b"]").map_err(|e| e.to_string())?;
        elapsed += 0.01 + (line.len() as f64 * 0.0001);
    }
    writer.flush().map_err(|e| e.to_string())?;

    Ok(filepath.to_string_lossy().to_string())
}

/// Read asciinema recording for replay
#[derive(Debug, Clone, Serialize)]
pub struct AsciinemaEvent {
    pub time: f64,
    pub event_type: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AsciinemaRecording {
    pub header: AsciinemaHeader,
    pub events: Vec<AsciinemaEvent>,
    pub filepath: String,
}
pub fn read_asciinema_recording(
    core: &crate::Core,
    history_id: String,
    host_id: String,
) -> Result<Option<AsciinemaRecording>, String> {
    validate_recording_id("history_id", &history_id)?;
    validate_recording_id("host_id", &host_id)?;
    let app_data_dir = core.data_dir().to_path_buf();
    let filepath = app_data_dir
        .join("recordings")
        .join(format!("{}_{}.cast", history_id, host_id));

    if !filepath.exists() {
        return Ok(None);
    }

    let file = File::open(&filepath).map_err(|e| e.to_string())?;
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    if file_len > MAX_RECORDING_READ_BYTES {
        return Err(format!(
            "录像文件超过最大读取限制 ({file_len} > {MAX_RECORDING_READ_BYTES} bytes)"
        ));
    }
    let mut reader = BufReader::new(file.take(MAX_RECORDING_READ_BYTES + 1));
    let mut total_read: u64 = 0;
    let mut line_str = String::new();

    // Parse header
    let n = reader.read_line(&mut line_str).map_err(|e| e.to_string())?;
    total_read = total_read.saturating_add(n as u64);
    if n == 0 {
        return Err("Empty recording file".to_string());
    }
    if total_read > MAX_RECORDING_READ_BYTES {
        return Err(format!(
            "录像文件超过最大读取限制 ({MAX_RECORDING_READ_BYTES} bytes)"
        ));
    }
    let header_line = line_str.trim_end_matches(['\r', '\n']);
    let header: AsciinemaHeader = serde_json::from_str(header_line).map_err(|e| e.to_string())?;

    // Parse events
    let mut events = Vec::new();
    loop {
        line_str.clear();
        let read = reader.read_line(&mut line_str).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        total_read = total_read.saturating_add(read as u64);
        if total_read > MAX_RECORDING_READ_BYTES {
            return Err(format!(
                "录像文件超过最大读取限制 ({MAX_RECORDING_READ_BYTES} bytes)"
            ));
        }
        let line = line_str.trim();
        if line.is_empty() {
            continue;
        }
        // 直接反序列化强类型三元组 `[time, "type", "content"]`，避免每行构建动态 Value DOM。
        if let Ok((time, event_type, content)) = serde_json::from_str::<(f64, String, String)>(line)
        {
            events.push(AsciinemaEvent {
                time,
                event_type,
                content,
            });
        }
    }

    Ok(Some(AsciinemaRecording {
        header,
        events,
        filepath: filepath.to_string_lossy().to_string(),
    }))
}

/// List available recordings for a history entry
#[derive(Debug, Clone, Serialize)]
pub struct RecordingMeta {
    pub host_id: String,
    pub host_name: String,
    pub filepath: String,
    pub duration: f64,
}
fn read_recording_duration(path: &std::path::Path) -> f64 {
    const INITIAL_TAIL_BYTES: u64 = 16 * 1024;
    const MAX_TAIL_BYTES: u64 = 16 * 1024 * 1024;
    let Ok(mut file) = File::open(path) else {
        return 0.0;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return 0.0;
    };
    if len == 0 {
        return 0.0;
    }

    let mut window = INITIAL_TAIL_BYTES.min(len);
    loop {
        if window < len {
            if file.seek(SeekFrom::End(-(window as i64))).is_err() {
                return 0.0;
            }
        } else if file.seek(SeekFrom::Start(0)).is_err() {
            return 0.0;
        }
        let mut buf = Vec::new();
        if file.read_to_end(&mut buf).is_err() {
            return 0.0;
        }
        let text = String::from_utf8_lossy(&buf);
        // 若非从文件头读取，丢弃首个可能被截断的残行，避免把残缺末段误当成完整事件
        let slice: &str = if window < len {
            text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
        } else {
            &text
        };
        if let Some(last_line) = slice.lines().rev().find(|line| !line.trim().is_empty()) {
            if let Ok((ts, _, _)) =
                serde_json::from_str::<(f64, serde::de::IgnoredAny, serde::de::IgnoredAny)>(
                    last_line,
                )
            {
                return ts;
            }
        }
        if window >= len || window >= MAX_TAIL_BYTES {
            return 0.0;
        }
        window = window.saturating_mul(2).min(len).min(MAX_TAIL_BYTES);
    }
}

pub fn list_recordings(
    core: &crate::Core,
    history_id: String,
) -> Result<Vec<RecordingMeta>, String> {
    validate_recording_id("history_id", &history_id)?;
    let app_data_dir = core.data_dir().to_path_buf();
    let recordings_dir = app_data_dir.join("recordings");
    if !recordings_dir.exists() {
        return Ok(Vec::new());
    }

    let prefix = format!("{}_", history_id);
    let mut recordings = Vec::new();

    for entry in fs::read_dir(&recordings_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let fname = entry.file_name().to_string_lossy().to_string();
        if let Some(host_id) = fname
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".cast"))
            .filter(|s| !s.is_empty())
        {
            let duration = read_recording_duration(&entry.path());
            recordings.push(RecordingMeta {
                host_id: host_id.to_string(),
                host_name: String::new(),
                filepath: entry.path().to_string_lossy().to_string(),
                duration,
            });
        }
    }

    Ok(recordings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_recording_reads_back_with_its_content() {
        let core = crate::Core::open_temp("cast").unwrap();
        write_asciinema_recording(
            &core,
            "h1".into(),
            "web".into(),
            "web".into(),
            "echo \"hi\"".into(),
            "line one\n中文 line two".into(),
        )
        .unwrap();
        let rec = read_asciinema_recording(&core, "h1".into(), "web".into())
            .unwrap()
            .expect("recording");
        let text: String = rec.events.iter().map(|e| e.content.as_str()).collect();
        assert_eq!(text, "echo \"hi\"\r\nline one\r\n中文 line two\r\n");
        assert!(rec.events.windows(2).all(|w| w[0].time <= w[1].time));
        let list = list_recordings(&core, "h1".into()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].host_id, "web");
        assert!(
            read_asciinema_recording(&core, "h1".into(), "missing".into())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn long_last_recording_line_over_16k_reads_duration() {
        let dir = std::env::temp_dir().join(format!("opsbatch-cast-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("long.cast");
        let long_payload = "x".repeat(32 * 1024);
        let line = serde_json::json!([42.5, "o", long_payload]).to_string();
        std::fs::write(&path, format!("{{\"version\":2}}\n{line}\n")).unwrap();
        assert!((read_recording_duration(&path) - 42.5).abs() < f64::EPSILON);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_recordings_preserves_repeated_prefix_and_suffix_in_host_id() {
        let core = crate::Core::open_temp("cast-strip").unwrap();
        let host_id = "h1_node.cast";
        let path = write_asciinema_recording(
            &core,
            "h1".into(),
            host_id.into(),
            host_id.into(),
            "id".into(),
            "ok".into(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = path;
        let list = list_recordings(&core, "h1".into()).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].host_id, host_id);
    }

    #[test]
    fn read_asciinema_recording_rejects_files_over_16_mib() {
        let core = crate::Core::open_temp("cast-limit").unwrap();
        let recordings_dir = core.data_dir().join("recordings");
        std::fs::create_dir_all(&recordings_dir).unwrap();
        let path = recordings_dir.join("big_host.cast");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_RECORDING_READ_BYTES + 1).unwrap();
        let err = read_asciinema_recording(&core, "big".into(), "host".into()).unwrap_err();
        assert!(err.contains("超过最大读取限制"), "{err}");
    }
}
