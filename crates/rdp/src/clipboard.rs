//! Text clipboard over CLIPRDR. The backend only forwards requests to the session loop
//! (it cannot touch the channel itself) and keeps the latest local text for delayed rendering.
use ironrdp_cliprdr::CliprdrClient;
use ironrdp_cliprdr::{
    backend::CliprdrBackend,
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
        FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
        FormatDataResponse, LockDataId,
    },
};
use ironrdp_pdu::{PduResult, gcc::ChannelOptions};
use ironrdp_svc::{CompressionCondition, SvcClientProcessor, SvcMessage, SvcProcessor};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;

/// The CLIPRDR channel, declared the way mstsc / Windows App declare it.
///
/// IronRDP declares `cliprdr` with `COMPRESS_RDP` only, yet marks every clipboard PDU with
/// `CHANNEL_FLAG_SHOW_PROTOCOL`. [MS-RDPBCGR] ties that flag to `CHANNEL_OPTION_SHOW_PROTOCOL`,
/// and some servers/proxies (PAM gateways) silently drop the client's clipboard setup on the
/// mismatch, so the channel never becomes ready. mstsc sends `0xC0A00000`.
#[derive(Debug)]
pub(crate) struct ClipChannel(pub CliprdrClient);

ironrdp_core::impl_as_any!(ClipChannel);

pub(crate) const CHANNEL_OPTIONS: ChannelOptions = ChannelOptions::INITIALIZED
    .union(ChannelOptions::ENCRYPT_RDP)
    .union(ChannelOptions::COMPRESS_RDP)
    .union(ChannelOptions::SHOW_PROTOCOL);

impl SvcProcessor for ClipChannel {
    fn channel_name(&self) -> ironrdp_pdu::gcc::ChannelName {
        self.0.channel_name()
    }
    fn compression_condition(&self) -> CompressionCondition {
        self.0.compression_condition()
    }
    fn channel_options(&self) -> ChannelOptions {
        CHANNEL_OPTIONS
    }
    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.0.start()
    }
    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        self.0.process(payload)
    }
}

impl SvcClientProcessor for ClipChannel {}

/// Largest text we send or accept (UTF-16 bytes on the wire are twice this).
pub const TEXT_LIMIT: usize = 1 << 20;

/// Called with text the remote copied.
pub type ClipboardSink = Arc<dyn Fn(String) + Send + Sync>;

pub(crate) enum Request {
    /// Advertise our clipboard (text) to the server.
    Advertise,
    /// Finish the channel handshake: capabilities plus a first (possibly empty) format list.
    /// The server only completes initialization after it has seen that list.
    Init,
    /// Ask the server for its text.
    Paste,
    Answer(Option<String>),
    /// Offer these local files to the server.
    CopyFiles(Vec<FileDescriptor>),
    /// The server wants part of a file we offered.
    FileRead(FileContentsRequest),
    /// Our answer to `FileRead`.
    FileData(FileContentsResponse<'static>),
    /// The server copied files; ask it for the list.
    PasteFiles(ClipboardFormatId),
    /// The server's file list arrived.
    RemoteFiles(Vec<FileDescriptor>),
    /// Ask the server for part of one of its files.
    FetchFile(FileContentsRequest),
    /// The server's answer to `FetchFile` (`None` = refused).
    FileChunk {
        stream_id: u32,
        data: Option<Vec<u8>>,
    },
}

pub(crate) struct TextBackend {
    pub requests: UnboundedSender<Request>,
    pub local: Arc<Mutex<Option<String>>>,
    pub sink: ClipboardSink,
    pub temp_dir: String,
}

ironrdp_core::impl_as_any!(TextBackend);

pub(crate) fn text_format() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
}

// Clipboard text must not leak through `{:?}`.
impl std::fmt::Debug for TextBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TextBackend")
    }
}

impl CliprdrBackend for TextBackend {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }
    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        // Same set as mstsc / Windows App. With CAN_LOCK_CLIPDATA the crate locks the remote
        // clipboard before fetching files; some servers (PAM/PSM relaying a nested session)
        // refuse file contents that are not locked.
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }
    fn on_ready(&mut self) {
        crate::log::log("clipboard: channel ready");
    }
    fn on_request_format_list(&mut self) {
        // Always answer, even with nothing to offer: without this the channel never becomes ready.
        let has_text = self.local.lock().unwrap().is_some();
        crate::log::log(format!(
            "clipboard: server finished its setup, sending ours (text={has_text})"
        ));
        let _ = self.requests.send(Request::Init);
    }
    fn on_process_negotiated_capabilities(&mut self, flags: ClipboardGeneralCapabilityFlags) {
        crate::log::log(format!(
            "clipboard: server capabilities received, negotiated flags {:#x}",
            flags.bits()
        ));
    }
    fn on_format_list_response(&mut self, accepted: bool) {
        crate::log::log(format!(
            "clipboard: server answered our format list, accepted={accepted}"
        ));
    }
    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        crate::log::log(format!(
            "clipboard: remote copied, {} format(s), text={}",
            formats.len(),
            formats
                .iter()
                .any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)
        ));
        let files = formats.iter().find(|f| {
            f.name
                .as_ref()
                .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
        });
        if let Some(f) = files {
            let _ = self.requests.send(Request::PasteFiles(f.id));
            return;
        }
        if formats
            .iter()
            .any(|f| f.id == ClipboardFormatId::CF_UNICODETEXT)
        {
            let _ = self.requests.send(Request::Paste);
        }
    }
    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        crate::log::log("clipboard: remote asked for our text");
        let text = (request.format == ClipboardFormatId::CF_UNICODETEXT)
            .then(|| self.local.lock().unwrap().clone())
            .flatten();
        let _ = self.requests.send(Request::Answer(text));
    }
    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        crate::log::log(format!(
            "clipboard: remote text arrived, error={} bytes={}",
            response.is_error(),
            response.data().len()
        ));
        if response.is_error() || response.data().len() > TEXT_LIMIT * 2 {
            return;
        }
        if let Ok(text) = response.to_unicode_string()
            && text.len() <= TEXT_LIMIT
        {
            (self.sink)(text);
        }
    }
    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self.requests.send(Request::FileRead(request));
    }
    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let data = (!response.is_error()).then(|| response.data().to_vec());
        let _ = self.requests.send(Request::FileChunk {
            stream_id: response.stream_id(),
            data,
        });
    }
    fn on_remote_file_list(&mut self, files: &[FileDescriptor], _: Option<u32>) {
        let _ = self.requests.send(Request::RemoteFiles(files.to_vec()));
    }
    fn on_lock(&mut self, id: LockDataId) {
        crate::log::log(format!("clipboard: server locked our clipboard ({})", id.0));
    }
    fn on_unlock(&mut self, id: LockDataId) {
        crate::log::log(format!(
            "clipboard: server unlocked our clipboard ({})",
            id.0
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn backend() -> (
        TextBackend,
        mpsc::UnboundedReceiver<Request>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let got = Arc::new(Mutex::new(vec![]));
        let sink = got.clone();
        let b = TextBackend {
            requests: tx,
            local: Arc::new(Mutex::new(None)),
            sink: Arc::new(move |t| sink.lock().unwrap().push(t)),
            temp_dir: String::new(),
        };
        (b, rx, got)
    }

    #[test]
    fn remote_text_copy_triggers_a_paste() {
        let (mut b, mut rx, _) = backend();
        b.on_remote_copy(&[text_format()]);
        assert!(matches!(rx.try_recv(), Ok(Request::Paste)));
        // Non-text formats (images) are ignored for now.
        b.on_remote_copy(&[ClipboardFormat::new(ClipboardFormatId::CF_DIB)]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn remote_file_copy_asks_for_the_list_not_text() {
        let (mut b, mut rx, _) = backend();
        let list = ClipboardFormat::new(ClipboardFormatId::new(0xC0F0))
            .with_name(ClipboardFormatName::FILE_LIST);
        b.on_remote_copy(&[text_format(), list]);
        assert!(
            matches!(rx.try_recv(), Ok(Request::PasteFiles(id)) if id == ClipboardFormatId::new(0xC0F0))
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn file_callbacks_are_forwarded() {
        let (mut b, mut rx, _) = backend();
        b.on_remote_file_list(&[FileDescriptor::new("a")], None);
        assert!(matches!(rx.try_recv(), Ok(Request::RemoteFiles(f)) if f.len() == 1));
        b.on_file_contents_response(FileContentsResponse::new_error(3));
        assert!(matches!(
            rx.try_recv(),
            Ok(Request::FileChunk {
                stream_id: 3,
                data: None
            })
        ));
        b.on_file_contents_response(FileContentsResponse::new_data_response(4, vec![1, 2]));
        assert!(matches!(
            rx.try_recv(),
            Ok(Request::FileChunk { stream_id: 4, data: Some(d) }) if d == [1, 2]
        ));
    }

    #[test]
    fn answers_data_requests_from_local_text_only_for_text() {
        let (mut b, mut rx, _) = backend();
        *b.local.lock().unwrap() = Some("héllo".into());
        b.on_format_data_request(FormatDataRequest {
            format: ClipboardFormatId::CF_UNICODETEXT,
        });
        assert!(matches!(rx.try_recv(), Ok(Request::Answer(Some(t))) if t == "héllo"));
        b.on_format_data_request(FormatDataRequest {
            format: ClipboardFormatId::CF_DIB,
        });
        assert!(matches!(rx.try_recv(), Ok(Request::Answer(None))));
    }

    #[test]
    fn delivers_remote_text_and_enforces_the_limit() {
        let (mut b, _rx, got) = backend();
        b.on_format_data_response(FormatDataResponse::new_unicode_string("xin chào"));
        b.on_format_data_response(FormatDataResponse::new_error());
        b.on_format_data_response(FormatDataResponse::new_unicode_string(
            &"a".repeat(TEXT_LIMIT + 1),
        ));
        assert_eq!(*got.lock().unwrap(), vec!["xin chào".to_string()]);
    }

    #[test]
    fn always_answers_the_servers_setup_so_the_channel_becomes_ready() {
        let (mut b, mut rx, _) = backend();
        b.on_request_format_list();
        assert!(matches!(rx.try_recv(), Ok(Request::Init)));
        *b.local.lock().unwrap() = Some("x".into());
        b.on_request_format_list();
        assert!(matches!(rx.try_recv(), Ok(Request::Init)));
    }

    #[test]
    fn channel_is_declared_like_mstsc() {
        let (b, _rx, _) = backend();
        let ch = ClipChannel(ironrdp_cliprdr::Cliprdr::new(Box::new(b)));
        assert_eq!(ch.channel_options().bits(), 0xC0A0_0000);
        assert_eq!(ch.channel_name().as_str(), Some("cliprdr"));
    }

    #[test]
    fn debug_does_not_leak_text() {
        let (b, _rx, _) = backend();
        *b.local.lock().unwrap() = Some("secret".into());
        assert!(!format!("{b:?}").contains("secret"));
    }
}
