use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use arboard::Clipboard;
use ironrdp::cliprdr::backend::CliprdrBackend;
use ironrdp::cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFileContentsResponse, OwnedFormatDataResponse,
};
use ironrdp::core::{AsAny, IntoOwned};

/// 双向纯文本剪贴板大小上限（4 MiB），防止恶意远端或超大本地文本引发内存膨胀。
pub(super) const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormatListKind {
    Text,
    File,
}

#[derive(Debug, Clone)]
pub(super) struct ClipboardBridge {
    inner: Arc<Mutex<ClipboardState>>,
}

#[derive(Debug, Default)]
struct ClipboardState {
    actions: VecDeque<ClipboardAction>,
    last_local_text: Option<String>,
    pending_remote_format: Option<ClipboardFormatId>,
    /// 远端广告了 FileGroupDescriptorW 时仅暂存格式 ID，绝不自动下载，等待用户显式请求。
    pending_remote_file_format: Option<ClipboardFormatId>,
    /// 仅当用户显式发起远端文件下载时置位，防止恶意服务端未经点击自动推送文件列表触发下载。
    remote_file_download_authorized: bool,
    /// 记录待确认的 FormatList 类型，避免将纯文本确认误判为文件列表确认从而误触发自动 Ctrl+V。
    pending_format_list_kinds: VecDeque<FormatListKind>,
    file_format_list_accepted: bool,
}

#[derive(Debug)]
pub(super) enum ClipboardAction {
    // 文本剪贴板（系统剪贴板读写统一在异步任务中通过 spawn_blocking 执行，绝不阻塞 CliprdrBackend 回调）
    RequestInitialFormatList,
    AdvertiseText(bool),
    RequestRemoteText(ClipboardFormatId),
    ServeLocalTextRequest(FormatDataRequest),
    WriteRemoteText(String),
    // 文件上传（仅由用户显式拖拽/上传触发：本地 → 远程）
    InitiateFileCopy(Vec<FileDescriptor>),
    ServeFileContentsRequest(FileContentsRequest),
    // 文件下载（仅由用户显式点击请求触发：远程 → 本地）
    RequestRemoteFileList(ClipboardFormatId),
    StartFileDownload {
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    },
    ProcessFileContentsResponse(OwnedFileContentsResponse),
}

impl ClipboardBridge {
    pub(super) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClipboardState::default())),
        }
    }

    /// 轮询本地剪贴板：仅同步不超过上限的纯文本，绝不未经授权自动读取或广播本地文件列表。
    pub(super) fn poll_local_clipboard(&self) {
        let text = read_clipboard_text();
        self.poll_local_text(text);
    }

    fn poll_local_text(&self, text: Option<String>) {
        let text = text.filter(|t| t.len() <= MAX_CLIPBOARD_TEXT_BYTES);
        let Ok(mut state) = self.inner.lock() else {
            return;
        };

        // 文本变化检测（绝不在此自动广播本地文件）
        if state.last_local_text != text {
            state.last_local_text = text.clone();
            state
                .actions
                .push_back(ClipboardAction::AdvertiseText(text.is_some()));
        }
    }

    pub(super) fn drain_actions(&self) -> Vec<ClipboardAction> {
        let Ok(mut state) = self.inner.lock() else {
            return Vec::new();
        };
        state.actions.drain(..).collect()
    }

    /// 在实际发出 FormatList PDU 前登记其种类，用于匹配后续 `on_format_list_response`。
    pub(super) fn note_format_list_sent(&self, kind: FormatListKind) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.pending_format_list_kinds.push_back(kind);
    }

    /// 检查远程是否已确认接受我们广告的**文件**格式列表（纯文本确认不会触发）。
    pub(super) fn take_file_format_list_accepted(&self) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return false;
        };
        std::mem::replace(&mut state.file_format_list_accepted, false)
    }

    /// 记录最近成功同步的本地文本（在 blocking 读写完成后调用）。
    pub(super) fn set_last_local_text(&self, text: Option<String>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.last_local_text = text;
    }

    fn enqueue_initial_format_list(&self) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::RequestInitialFormatList);
    }

    fn request_remote_text(&self, format: ClipboardFormatId) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.pending_remote_format = Some(format);
        state
            .actions
            .push_back(ClipboardAction::RequestRemoteText(format));
    }

    fn enqueue_local_text_request(&self, request: FormatDataRequest) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::ServeLocalTextRequest(request));
    }

    fn enqueue_remote_text(&self, response: FormatDataResponse<'_>) {
        if response.is_error() {
            return;
        }
        let format = {
            let Ok(mut state) = self.inner.lock() else {
                return;
            };
            state.pending_remote_format.take()
        };
        let text = match format {
            Some(ClipboardFormatId::CF_TEXT) => response.to_string().ok(),
            _ => response.to_unicode_string().ok(),
        };
        let Some(text) = text else {
            return;
        };
        // 拒绝超出 4 MiB 上限的远端纯文本剪贴板
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return;
        }
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::WriteRemoteText(text));
    }

    // ===== 文件传输方法 =====

    /// 前端拖拽上传：广告本地文件到远程
    pub(super) fn advertise_files(&self, files: Vec<FileDescriptor>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::InitiateFileCopy(files));
    }

    /// 记录远端存在待下载文件格式，但绝不自动拉取文件列表。
    fn record_remote_file_format(&self, format: Option<ClipboardFormatId>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.pending_remote_file_format = format;
        state.remote_file_download_authorized = false;
    }

    /// 用户显式请求下载远端剪贴板文件时调用，授权并请求 FileGroupDescriptorW。
    #[allow(dead_code)]
    pub(super) fn request_pending_remote_files(&self) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return false;
        };
        let Some(format) = state.pending_remote_file_format else {
            return false;
        };
        state.remote_file_download_authorized = true;
        state
            .actions
            .push_back(ClipboardAction::RequestRemoteFileList(format));
        true
    }

    /// 收到远程文件列表元数据：仅当用户已显式授权下载时才启动下载。
    fn start_file_download(&self, files: Vec<FileDescriptor>, clip_data_id: Option<u32>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        if !std::mem::replace(&mut state.remote_file_download_authorized, false) {
            return;
        }
        state.actions.push_back(ClipboardAction::StartFileDownload {
            files,
            clip_data_id,
        });
    }

    /// 远端请求上传方向的文件内容（本地 → 远程）
    fn serve_file_contents_request(&self, request: FileContentsRequest) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::ServeFileContentsRequest(request));
    }

    /// 收到下载方向的文件内容响应（远程 → 本地）
    fn process_file_contents_response(&self, response: FileContentsResponse<'_>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::ProcessFileContentsResponse(
                response.into_owned(),
            ));
    }
}

#[derive(Debug, Clone)]
pub(super) struct TextClipboardBackend {
    bridge: ClipboardBridge,
}

impl TextClipboardBackend {
    pub(super) fn new(bridge: ClipboardBridge) -> Self {
        Self { bridge }
    }
}

impl AsAny for TextClipboardBackend {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

impl CliprdrBackend for TextClipboardBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {
        self.bridge.enqueue_initial_format_list();
    }

    fn on_format_list_response(&mut self, ok: bool) {
        if let Ok(mut state) = self.bridge.inner.lock() {
            let kind = state.pending_format_list_kinds.pop_front();
            if ok && kind == Some(FormatListKind::File) {
                state.file_format_list_accepted = true;
            }
        }
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // 仅记录远端文件格式，绝不在无用户点击授权时自动请求或下载远端文件。
        let file_format = available_formats
            .iter()
            .find(|f| {
                f.name
                    .as_ref()
                    .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
            })
            .map(|f| f.id);
        self.bridge.record_remote_file_format(file_format);

        // 仅自动同步文本格式
        if let Some(format) = preferred_text_format(available_formats) {
            self.bridge.request_remote_text(format);
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.bridge.enqueue_local_text_request(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.bridge.enqueue_remote_text(response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.bridge.serve_file_contents_request(request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.bridge.process_file_contents_response(response);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.bridge
            .start_file_download(files.to_vec(), clip_data_id);
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

pub(super) fn text_clipboard_formats(enabled: bool) -> Vec<ClipboardFormat> {
    if enabled {
        vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
    } else {
        Vec::new()
    }
}

pub(super) fn build_local_text_response(request: FormatDataRequest) -> OwnedFormatDataResponse {
    match read_clipboard_text() {
        Some(text) if text.len() <= MAX_CLIPBOARD_TEXT_BYTES => {
            if request.format == ClipboardFormatId::CF_TEXT {
                OwnedFormatDataResponse::new_string(&text)
            } else {
                OwnedFormatDataResponse::new_unicode_string(&text)
            }
        }
        _ => OwnedFormatDataResponse::new_error(),
    }
}

fn preferred_text_format(formats: &[ClipboardFormat]) -> Option<ClipboardFormatId> {
    formats
        .iter()
        .find(|format| format.id == ClipboardFormatId::CF_UNICODETEXT)
        .or_else(|| {
            formats
                .iter()
                .find(|format| format.id == ClipboardFormatId::CF_TEXT)
        })
        .map(|format| format.id)
}

pub(super) fn read_clipboard_text() -> Option<String> {
    Clipboard::new()
        .ok()?
        .get_text()
        .ok()
        .filter(|text| text.len() <= MAX_CLIPBOARD_TEXT_BYTES)
}

pub(super) fn write_clipboard_text(text: &str) -> Result<(), arboard::Error> {
    Clipboard::new()?.set_text(text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_remote_copy_never_auto_downloads_remote_files() {
        let bridge = ClipboardBridge::new();
        let mut backend = TextClipboardBackend::new(bridge.clone());
        let file_fmt = ClipboardFormat::new(ClipboardFormatId::new(49158))
            .with_name(ClipboardFormatName::FILE_LIST.clone());

        backend.on_remote_copy(&[file_fmt]);
        assert!(
            bridge.drain_actions().is_empty(),
            "远端复制文件时绝不能未经用户点击自动请求文件列表"
        );

        // 即使远端强行下发文件列表，未授权也不启动下载
        backend.on_remote_file_list(&[FileDescriptor::new("evil.exe")], None);
        assert!(bridge.drain_actions().is_empty());

        // 仅在显式请求后才发送 RequestRemoteFileList 并在下一次列表回调时启动下载
        assert!(bridge.request_pending_remote_files());
        let actions = bridge.drain_actions();
        assert!(matches!(
            actions.as_slice(),
            [ClipboardAction::RequestRemoteFileList(_)]
        ));

        backend.on_remote_file_list(&[FileDescriptor::new("ok.txt")], Some(9));
        let actions = bridge.drain_actions();
        assert!(matches!(
            actions.as_slice(),
            [ClipboardAction::StartFileDownload { .. }]
        ));
    }

    #[test]
    fn poll_local_clipboard_only_advertises_text_not_files() {
        let bridge = ClipboardBridge::new();
        bridge.poll_local_text(Some("hello".into()));
        let actions = bridge.drain_actions();
        assert!(matches!(
            actions.as_slice(),
            [ClipboardAction::AdvertiseText(true)]
        ));
    }

    #[test]
    fn text_format_list_response_does_not_trigger_file_accept() {
        let bridge = ClipboardBridge::new();
        let mut backend = TextClipboardBackend::new(bridge.clone());

        bridge.note_format_list_sent(FormatListKind::Text);
        backend.on_format_list_response(true);
        assert!(!bridge.take_file_format_list_accepted());

        bridge.note_format_list_sent(FormatListKind::File);
        backend.on_format_list_response(true);
        assert!(bridge.take_file_format_list_accepted());
        assert!(!bridge.take_file_format_list_accepted());
    }

    #[test]
    fn oversized_clipboard_text_is_dropped_bidirectionally() {
        let bridge = ClipboardBridge::new();
        let mut backend = TextClipboardBackend::new(bridge.clone());

        let huge = "a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        bridge.poll_local_text(Some(huge.clone()));
        let actions = bridge.drain_actions();
        // last_local_text 初始为 None，超大文本被过滤为 None 后不应触发广告
        assert!(actions.is_empty());

        let resp = OwnedFormatDataResponse::new_unicode_string(&huge);
        backend.on_format_data_response(resp);
        assert!(bridge.drain_actions().is_empty());
    }
}
