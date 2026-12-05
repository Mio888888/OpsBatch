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
    format_list_accepted: bool,
}

#[derive(Debug)]
pub(super) enum ClipboardAction {
    // 文本剪贴板
    AdvertiseText(bool),
    RequestRemoteText(ClipboardFormatId),
    SendTextResponse(OwnedFormatDataResponse),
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

    /// 轮询本地剪贴板：仅同步纯文本，绝不未经授权自动读取或广播本地文件列表。
    pub(super) fn poll_local_clipboard(&self) {
        let text = read_clipboard_text();
        self.poll_local_text(text);
    }

    fn poll_local_text(&self, text: Option<String>) {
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

    /// 检查远程是否已确认接受我们广告的剪贴板格式列表（含文件）
    pub(super) fn take_format_list_accepted(&self) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return false;
        };
        std::mem::replace(&mut state.format_list_accepted, false)
    }

    fn request_initial_format_list(&self) {
        let text = read_clipboard_text();
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.last_local_text = text.clone();
        state
            .actions
            .push_back(ClipboardAction::AdvertiseText(text.is_some()));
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

    fn send_local_text_response(&self, request: FormatDataRequest) {
        let response = match read_clipboard_text() {
            Some(text) if request.format == ClipboardFormatId::CF_TEXT => {
                OwnedFormatDataResponse::new_string(&text)
            }
            Some(text) => OwnedFormatDataResponse::new_unicode_string(&text),
            None => OwnedFormatDataResponse::new_error(),
        };
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state
            .actions
            .push_back(ClipboardAction::SendTextResponse(response));
    }

    fn store_remote_text(&self, response: FormatDataResponse<'_>) {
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
        if write_clipboard_text(&text).is_ok() {
            if let Ok(mut state) = self.inner.lock() {
                state.last_local_text = Some(text);
            }
        }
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
        self.bridge.request_initial_format_list();
    }

    fn on_format_list_response(&mut self, ok: bool) {
        if ok {
            if let Ok(mut state) = self.bridge.inner.lock() {
                state.format_list_accepted = true;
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
        self.bridge.send_local_text_response(request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.bridge.store_remote_text(response);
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

fn read_clipboard_text() -> Option<String> {
    Clipboard::new().ok()?.get_text().ok()
}

fn write_clipboard_text(text: &str) -> Result<(), arboard::Error> {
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
}
