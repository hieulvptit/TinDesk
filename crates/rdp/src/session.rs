//! One RDP connection: TCP → TLS → CredSSP (NLA) → active session, driven on a tokio task.
//! Frames leave through a callback as full RGBA images; input arrives on a channel.
use crate::{
    Error,
    clipboard::{ClipChannel, ClipboardSink, Request, TEXT_LIMIT, TextBackend, text_format},
    files::{self, Download, FileEvent, FileSink, Step},
    log::log,
};
use ironrdp_cliprdr::{Cliprdr, CliprdrClient, pdu::FormatDataResponse};
use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectionResult, ConnectorError,
    ConnectorErrorKind, Credentials, DesktopSize, ServerName, sspi::generator::NetworkRequest,
};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, client_codecs_capabilities};
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
use ironrdp_svc::SvcMessage;
use ironrdp_svc::SvcProcessorMessages;
use ironrdp_tokio::{FramedWrite, NetworkClient, TokioFramed, split_tokio_framed};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpStream, sync::mpsc, task::JoinHandle};

/// Per-stage limits. The TLS stage includes waiting for the user to answer the certificate
/// prompt, so it is longer than the prompt's own answer timeout.
const TCP_TIMEOUT: Duration = Duration::from_secs(15);
const NEGOTIATE_TIMEOUT: Duration = Duration::from_secs(90);
const TLS_TIMEOUT: Duration = Duration::from_secs(150);
const LOGON_TIMEOUT: Duration = Duration::from_secs(45);

/// The app links several rustls users (ring and aws-lc-rs both), so rustls cannot pick a
/// default provider on its own and would panic during the TLS handshake.
fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // An error only means another thread installed one first.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

async fn stage<T>(
    what: &str,
    limit: Duration,
    work: impl std::future::Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let started = std::time::Instant::now();
    log(format!("stage start: {what}"));
    let result = tokio::time::timeout(limit, work)
        .await
        .map_err(|_| Error::Connect(format!("timed out while {what}")))
        .and_then(|r| r);
    let ms = started.elapsed().as_millis();
    match &result {
        Ok(_) => log(format!("stage ok ({ms} ms): {what}")),
        Err(e) => log(format!("stage failed ({ms} ms): {e}")),
    }
    result
}
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Password and tokens never appear in `Debug` output.
#[derive(Clone)]
pub struct Secret(pub String);
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A server certificate the platform trust store did not accept.
#[derive(Debug, Clone)]
pub struct CertPrompt {
    pub host: String,
    /// Lowercase hex SHA-256 of the DER certificate.
    pub fingerprint: String,
    pub reason: String,
}

/// Decides whether to trust a certificate that failed normal validation. Called on the
/// connection task while the handshake waits, so it may block (for a UI answer).
pub type CertDecider = Arc<dyn Fn(&CertPrompt) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Secret,
    pub domain: Option<String>,
    /// PAM jump hosts (CyberArk PSM) pass the real target here.
    pub alternate_shell: Option<String>,
    pub work_dir: Option<String>,
    pub width: u16,
    pub height: u16,
    /// SHA-256 fingerprints (lowercase hex) already trusted for this host.
    pub trusted: Vec<String>,
    pub decide: CertDecider,
    /// `Some` enables text clipboard sharing; remote copies are delivered here.
    pub clipboard: Option<ClipboardSink>,
    /// Progress and offers for file transfer (needs `clipboard`).
    pub files: Option<FileSink>,
}

#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone)]
pub enum Input {
    Pointer {
        x: u16,
        y: u16,
    },
    Button {
        button: Button,
        pressed: bool,
    },
    /// Wheel notches; positive scrolls content up/left.
    Wheel {
        vertical: bool,
        units: i16,
    },
    /// PC/AT set-1 scancode; `extended` is the E0 prefix.
    Key {
        scancode: u8,
        extended: bool,
        pressed: bool,
    },
    /// Text the keyboard layout produced (IME, dead keys); sent as Unicode input.
    Unicode {
        ch: char,
        pressed: bool,
    },
    /// Local clipboard changed; offered to the server (ignored if clipboard is off).
    ClipboardText(String),
    /// Local files were copied; offered to the server for pasting there.
    ClipboardFiles(Vec<PathBuf>),
    /// Save the files the remote copied into a new folder under this directory.
    Download(PathBuf),
    /// Release everything held (window lost focus).
    ReleaseAll,
}

pub struct RdpSession {
    pub input: mpsc::UnboundedSender<Input>,
    task: JoinHandle<()>,
}

impl RdpSession {
    pub fn send(&self, input: Input) {
        let _ = self.input.send(input);
    }
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
    /// Drop the connection immediately.
    pub fn abort(&self) {
        self.task.abort();
    }
}
impl Drop for RdpSession {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Connects, then runs the session until it ends. `on_frame` gets throttled full frames;
/// `on_end` is called once with the reason the session finished.
pub async fn connect(
    params: ConnectParams,
    on_frame: impl Fn(Frame) + Send + 'static,
    on_end: impl FnOnce(String) + Send + 'static,
) -> Result<RdpSession, Error> {
    ensure_crypto_provider();
    log(format!(
        "connect {}:{} size={}x{} alternate_shell={} clipboard={}",
        params.host,
        params.port,
        params.width,
        params.height,
        params.alternate_shell.is_some(),
        params.clipboard.is_some()
    ));
    let established = establish(&params)
        .await
        .inspect_err(|e| log(format!("connect failed: {e}")))?;
    log("session established");
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let reason = match run(established, rx, on_frame).await {
            Ok(reason) => reason,
            Err(e) => e.to_string(),
        };
        log(format!("session ended: {reason}"));
        on_end(reason);
    });
    Ok(RdpSession { input: tx, task })
}

struct Established {
    reader: ironrdp_tokio::TokioFramed<tokio::io::ReadHalf<ironrdp_tls::TlsStream<TcpStream>>>,
    writer: ironrdp_tokio::TokioFramed<tokio::io::WriteHalf<ironrdp_tls::TlsStream<TcpStream>>>,
    outcome: ConnectionResult,
    requests: mpsc::UnboundedReceiver<Request>,
    local: Arc<Mutex<Option<String>>>,
    files: Option<FileSink>,
}

/// No Kerberos/KDC proxying: NTLM over CredSSP covers the PAM and plain Windows hosts.
struct NoNetwork;
impl NetworkClient for NoNetwork {
    async fn send(&mut self, _: &NetworkRequest) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        Err(ConnectorError::new(
            "network authentication",
            ConnectorErrorKind::General,
        ))
    }
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn establish(p: &ConnectParams) -> Result<Established, Error> {
    let config = Config {
        desktop_size: DesktopSize {
            width: p.width,
            height: p.height,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: p.username.clone(),
            password: p.password.0.clone(),
        },
        domain: p.domain.clone(),
        client_build: 0,
        client_name: "BinaChicken".into(),
        keyboard_type: ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0x0409,
        keyboard_functional_keys_count: 12,
        connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: Some(ironrdp_connector::BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs: client_codecs_capabilities(&[]).map_err(Error::Connect)?,
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        platform: MajorPlatformType::MACINTOSH,
        hardware_id: None,
        request_data: None,
        autologon: !p.username.is_empty(),
        enable_audio_playback: false,
        enable_audio_capture: false,
        license_cache: None,
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        alternate_shell: p.alternate_shell.clone().unwrap_or_default(),
        work_dir: p.work_dir.clone().unwrap_or_default(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
    };

    let stream = stage("opening the TCP connection", TCP_TIMEOUT, async {
        TcpStream::connect((p.host.as_str(), p.port))
            .await
            .map_err(Error::Io)
    })
    .await?;
    stream.set_nodelay(true).ok();
    let client_addr: SocketAddr = stream.local_addr().map_err(Error::Io)?;
    let mut framed = TokioFramed::new(stream);
    let mut connector = ClientConnector::new(config, client_addr);
    let (req_tx, requests) = mpsc::unbounded_channel();
    let local = Arc::new(Mutex::new(None));
    if let Some(sink) = p.clipboard.clone() {
        connector.attach_static_channel(ClipChannel(Cliprdr::<ironrdp_cliprdr::Client>::new(
            Box::new(TextBackend {
                requests: req_tx,
                local: local.clone(),
                sink,
                temp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
            }),
        )));
    }

    let upgrade = stage(
        "waiting for the server to negotiate (no answer; PAM tokens are single-use, so download a fresh .rdp instead of pressing Connect again)",
        NEGOTIATE_TIMEOUT,
        async {
            ironrdp_tokio::connect_begin(&mut framed, &mut connector)
                .await
                .map_err(conn)
        },
    )
    .await?;
    let raw = framed.into_inner_no_leftover();

    let host = p.host.clone();
    let trusted = p.trusted.clone();
    let decide = p.decide.clone();
    let callback: ironrdp_tls::CertificateValidationCallback =
        Arc::new(move |der, _endpoint, reason| {
            let fp = fingerprint(der);
            if trusted.contains(&fp) {
                log(format!("certificate {fp}: already trusted ({reason})"));
                return true;
            }
            log(format!(
                "certificate {fp}: not trusted by the system ({reason}); asking the user"
            ));
            let ok = decide(&CertPrompt {
                host: host.clone(),
                fingerprint: fp.clone(),
                reason: reason.to_owned(),
            });
            log(format!(
                "certificate {fp}: user {}",
                if ok { "trusted it" } else { "rejected it" }
            ));
            ok
        });
    let (tls, cert) = stage("setting up TLS", TLS_TIMEOUT, async {
        ironrdp_tls::upgrade_with_certificate_validation_callback(raw, &p.host, callback)
            .await
            .map_err(|e| Error::Tls(e.to_string()))
    })
    .await?;
    let public_key = ironrdp_tls::extract_tls_server_public_key(&cert)
        .ok_or_else(|| Error::Tls("certificate has no public key".into()))?
        .to_vec();

    let upgraded = ironrdp_tokio::mark_as_upgraded(upgrade, &mut connector);
    let mut framed = TokioFramed::new(tls);
    let outcome = match stage("logging on", LOGON_TIMEOUT, async {
        ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut NoNetwork,
            ServerName::new(p.host.clone()),
            public_key,
            None,
        )
        .await
        .map_err(conn)
    })
    .await?
    {
        ConnectionOutcome::Connected(result) => result,
        ConnectionOutcome::Redirected(_) => {
            return Err(Error::Connect("server redirection is not supported".into()));
        }
    };
    let (reader, writer) = split_tokio_framed(framed);
    Ok(Established {
        reader,
        writer,
        outcome,
        requests,
        local,
        files: p.files.clone(),
    })
}

fn conn(e: ConnectorError) -> Error {
    // The reason chain is safe to show; it never contains credentials.
    match e.kind() {
        ConnectorErrorKind::Credssp(_) => Error::Auth(e.to_string()),
        _ => Error::Connect(e.to_string()),
    }
}

async fn run(
    est: Established,
    mut rx: mpsc::UnboundedReceiver<Input>,
    on_frame: impl Fn(Frame),
) -> Result<String, Error> {
    let Established {
        mut reader,
        mut writer,
        outcome,
        mut requests,
        local,
        files: sink,
    } = est;
    let emit = |e: FileEvent| {
        if let Some(s) = &sink {
            s(e);
        }
    };
    let mut uploads: Arc<Vec<Option<PathBuf>>> = Arc::default();
    let mut remote = Vec::new();
    let mut download: Option<Download> = None;
    let factory = outcome.activation_factory.clone();
    let (io_channel_id, user_channel_id) = (outcome.io_channel_id, outcome.user_channel_id);
    let mut image = DecodedImage::new(
        PixelFormat::RgbA32,
        outcome.desktop_size.width,
        outcome.desktop_size.height,
    );
    let mut stage = ActiveStageBuilder {
        static_channels: outcome.static_channels,
        user_channel_id: outcome.user_channel_id,
        io_channel_id: outcome.io_channel_id,
        message_channel_id: outcome.message_channel_id,
        share_id: outcome.share_id,
        compression_type: outcome.compression_type,
        enable_server_pointer: outcome.enable_server_pointer,
        pointer_software_rendering: outcome.pointer_software_rendering,
    }
    .build();
    let mut keys = Database::new();
    let mut dirty = false;
    let mut x224_logged = 0u32;
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let outputs = tokio::select! {
            read = reader.read_pdu() => {
                let (action, payload) = read.map_err(Error::Io)?;
                // Diagnostics for virtual-channel traffic: slow-path (X.224) PDUs are rare once
                // the session runs, so the first few are worth a line each.
                if matches!(action, ironrdp_pdu::Action::X224) && x224_logged < 40 {
                    x224_logged += 1;
                    log(format!("x224 pdu from server, {} bytes", payload.len()));
                }
                stage.process(&mut image, action, &payload, None).map_err(|e| Error::Session(e.to_string()))?
            }
            request = requests.recv() => {
                let Some(request) = request else { continue };
                let frame = match request {
                    Request::FileRead(req) => {
                        let paths = uploads.clone();
                        let resp = tokio::task::spawn_blocking(move || files::serve(&paths, &req))
                            .await
                            .map_err(|e| Error::Session(e.to_string()))?;
                        clipboard_request(&mut stage, Request::FileData(resp))?
                    }
                    Request::RemoteFiles(list) => {
                        let (entries, bytes) = files::summarize(&list);
                        log(format!("files: remote offered {entries} entries, {bytes} bytes"));
                        remote = list;
                        emit(FileEvent::Offered { entries, bytes });
                        None
                    }
                    Request::FileChunk { stream_id, data } => {
                        let step = download.as_mut().map(|d| d.chunk(stream_id, data.as_deref()));
                        match step {
                            Some(Ok(())) => advance(&mut download, &mut stage, &emit),
                            Some(Err(e)) => {
                                fail(&mut download, &emit, e);
                                None
                            }
                            None => None,
                        }
                    }
                    other => clipboard_request(&mut stage, other)?,
                };
                if let Some(frame) = frame {
                    writer.write_all(&frame).await.map_err(Error::Io)?;
                }
                continue;
            }
            input = rx.recv() => {
                let Some(input) = input else { return Ok("closed".into()) };
                if let Input::ClipboardText(text) = input {
                    if text.len() <= TEXT_LIMIT {
                        crate::log::log(format!("clipboard: local text offered, {} bytes", text.len()));
                        *local.lock().unwrap() = Some(text);
                        if let Some(frame) = clipboard_request(&mut stage, Request::Advertise)? {
                            writer.write_all(&frame).await.map_err(Error::Io)?;
                        }
                    }
                    continue;
                }
                let mut frame = None;
                let outputs = match input {
                    Input::ClipboardFiles(paths) => {
                        let local_files = files::collect_local(&paths);
                        if local_files.descriptors.is_empty() {
                            continue;
                        }
                        uploads = Arc::new(local_files.paths);
                        match clipboard_request(&mut stage, Request::CopyFiles(local_files.descriptors)) {
                            Ok(f) => frame = f,
                            Err(e) => emit(FileEvent::Failed(e.to_string())),
                        }
                        Vec::new()
                    }
                    Input::Download(dir) => {
                        if download.is_some() {
                            continue;
                        }
                        match Download::new(&dir, remote.clone()) {
                            Ok(d) => {
                                log(format!("files: download started, {} entries", remote.len()));
                                download = Some(d);
                                frame = advance(&mut download, &mut stage, &emit);
                            }
                            Err(e) => emit(FileEvent::Failed(e)),
                        }
                        Vec::new()
                    }
                    other => {
                        let events = match other {
                            Input::ReleaseAll => keys.release_all(),
                            other => keys.apply(operation(other)),
                        };
                        stage
                            .process_fastpath_input(&mut image, &events)
                            .map_err(|e| Error::Session(e.to_string()))?
                    }
                };
                if let Some(frame) = frame {
                    writer.write_all(&frame).await.map_err(Error::Io)?;
                }
                outputs
            }
            _ = tick.tick(), if dirty => {
                dirty = false;
                on_frame(snapshot(&image));
                continue;
            }
        };
        for out in outputs {
            match out {
                ActiveStageOutput::ResponseFrame(bytes) => {
                    writer.write_all(&bytes).await.map_err(Error::Io)?;
                }
                ActiveStageOutput::GraphicsUpdate(_) => dirty = true,
                ActiveStageOutput::Terminate(reason) => return Ok(reason.to_string()),
                ActiveStageOutput::DeactivateAll => {
                    log("server requested reactivation");
                    let done = tokio::time::timeout(
                        REACTIVATE_TIMEOUT,
                        reactivate(&factory, &mut reader, &mut writer),
                    )
                    .await
                    .map_err(|_| Error::Session("reactivation timed out".into()))??;
                    let (w, h) = (done.desktop_size.width, done.desktop_size.height);
                    if !stage.reactivate(
                        io_channel_id,
                        user_channel_id,
                        done.share_id,
                        done.enable_server_pointer,
                        done.pointer_software_rendering,
                        done.chunk_size,
                    ) {
                        return Err(Error::Session(
                            "invalid channel chunk size on reactivation".into(),
                        ));
                    }
                    image = DecodedImage::new(PixelFormat::RgbA32, w, h);
                    dirty = true;
                    log(format!(
                        "reactivated, desktop {w}x{h}, channel chunk size {}",
                        done.chunk_size
                    ));
                }
                _ => {}
            }
        }
    }
}

const REACTIVATE_TIMEOUT: Duration = Duration::from_secs(30);

struct Reactivated {
    desktop_size: DesktopSize,
    share_id: u32,
    enable_server_pointer: bool,
    pointer_software_rendering: bool,
    chunk_size: usize,
}

type TlsReader = TokioFramed<tokio::io::ReadHalf<ironrdp_tls::TlsStream<TcpStream>>>;
type TlsWriter = TokioFramed<tokio::io::WriteHalf<ironrdp_tls::TlsStream<TcpStream>>>;

/// Deactivation-Reactivation Sequence: the server re-sends its capabilities (often right after
/// logon or on a resolution change) and the client answers until finalization completes.
async fn reactivate(
    factory: &ironrdp_connector::connection_activation::ConnectionActivationFactory,
    reader: &mut TlsReader,
    writer: &mut TlsWriter,
) -> Result<Reactivated, Error> {
    use ironrdp_connector::connection_activation::ConnectionActivationState as State;
    let err = |e: ConnectorError| Error::Session(format!("reactivation: {e}"));
    let mut seq = factory.create();
    let mut buf = ironrdp_core::WriteBuf::new();
    loop {
        let written = ironrdp_tokio::single_sequence_step_read(reader, &mut seq, &mut buf)
            .await
            .map_err(err)?;
        if written.size().is_some() {
            writer.write_all(buf.filled()).await.map_err(Error::Io)?;
        }
        match seq.connection_activation_state() {
            State::Finalized {
                desktop_size,
                share_id,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                ..
            } => {
                return Ok(Reactivated {
                    desktop_size,
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    chunk_size: static_channel_chunk_size,
                });
            }
            State::Consumed | State::Redirected { .. } => {
                return Err(Error::Session(
                    "reactivation: sequence ended without finalizing (server redirection is not supported)".into(),
                ));
            }
            _ => {}
        }
    }
}

fn fail(download: &mut Option<Download>, emit: &impl Fn(FileEvent), why: String) {
    if let Some(d) = download.take() {
        d.discard();
    }
    emit(FileEvent::Failed(why));
}

/// Sends the next range request of the running download, or finishes it.
fn advance(
    download: &mut Option<Download>,
    stage: &mut ActiveStage,
    emit: &impl Fn(FileEvent),
) -> Option<Vec<u8>> {
    let dl = download.as_mut()?;
    let step = match dl.next_step() {
        Ok(Step::Finished) => {
            let root = dl.root().to_path_buf();
            *download = None;
            emit(FileEvent::Done(root));
            return None;
        }
        Ok(Step::Request(req)) => match clipboard_request(stage, Request::FetchFile(req)) {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => Err("the clipboard channel is not ready".to_string()),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e),
    };
    match step {
        Ok(frame) => {
            let (done, total) = dl.progress();
            emit(FileEvent::Progress { done, total });
            Some(frame)
        }
        Err(e) => {
            fail(download, emit, e);
            None
        }
    }
}

fn snapshot(image: &DecodedImage) -> Frame {
    let mut rgba = image.data().to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px[3] = 255; // the decoder leaves alpha undefined
    }
    Frame {
        width: image.width().into(),
        height: image.height().into(),
        rgba,
    }
}

fn operation(input: Input) -> Vec<Operation> {
    let map = |b: Button| match b {
        Button::Left => MouseButton::Left,
        Button::Middle => MouseButton::Middle,
        Button::Right => MouseButton::Right,
    };
    match input {
        Input::Pointer { x, y } => vec![Operation::MouseMove(MousePosition { x, y })],
        Input::Button {
            button,
            pressed: true,
        } => vec![Operation::MouseButtonPressed(map(button))],
        Input::Button {
            button,
            pressed: false,
        } => vec![Operation::MouseButtonReleased(map(button))],
        Input::Wheel { vertical, units } => {
            vec![Operation::WheelRotations(WheelRotations {
                is_vertical: vertical,
                rotation_units: units,
            })]
        }
        Input::Key {
            scancode,
            extended,
            pressed,
        } => {
            let code = Scancode::from_u8(extended, scancode);
            vec![if pressed {
                Operation::KeyPressed(code)
            } else {
                Operation::KeyReleased(code)
            }]
        }
        Input::Unicode { ch, pressed: true } => vec![Operation::UnicodeKeyPressed(ch)],
        Input::Unicode { ch, pressed: false } => vec![Operation::UnicodeKeyReleased(ch)],
        Input::ReleaseAll
        | Input::ClipboardText(_)
        | Input::ClipboardFiles(_)
        | Input::Download(_) => vec![],
    }
}

/// Encodes a clipboard request as the bytes to write; `None` when the channel is not ready.
fn clipboard_request(stage: &mut ActiveStage, request: Request) -> Result<Option<Vec<u8>>, Error> {
    let err = |e: &dyn std::fmt::Display| Error::Session(format!("clipboard: {e}"));
    let Some(ClipChannel(cliprdr)) = stage.get_svc_processor_mut::<ClipChannel>() else {
        crate::log::log("clipboard: request dropped, no clipboard channel");
        return Ok(None);
    };
    if let Request::Init = request {
        // Always declare text, even with nothing copied yet (it is answered with an error until
        // there is some): servers may refuse an empty first list and then never finish setup.
        let messages = cliprdr
            .initiate_copy(&[text_format()])
            .map_err(|e| err(&e))?;
        let frame = stage
            .process_svc_processor_messages(rewrap(messages))
            .map_err(|e| err(&e))?;
        crate::log::log(format!(
            "clipboard: setup reply encoded, {} bytes to send",
            frame.len()
        ));
        return Ok(Some(frame));
    }
    if !cliprdr.is_ready() {
        crate::log::log("clipboard: request dropped, channel not ready");
        return Ok(None);
    }
    let messages: SvcProcessorMessages<CliprdrClient> = match request {
        Request::Advertise => cliprdr
            .initiate_copy(&[text_format()])
            .map_err(|e| err(&e))?,
        Request::Paste => cliprdr
            .initiate_paste(ironrdp_cliprdr::pdu::ClipboardFormatId::CF_UNICODETEXT)
            .map_err(|e| err(&e))?,
        Request::PasteFiles(id) => cliprdr.initiate_paste(id).map_err(|e| err(&e))?,
        Request::CopyFiles(list) => cliprdr.initiate_file_copy(list).map_err(|e| err(&e))?,
        Request::FileData(resp) => cliprdr.submit_file_contents(resp).map_err(|e| err(&e))?,
        Request::FetchFile(req) => cliprdr.request_file_contents(req).map_err(|e| err(&e))?,
        Request::Init
        | Request::FileRead(_)
        | Request::RemoteFiles(_)
        | Request::FileChunk { .. } => {
            return Ok(None);
        }
        Request::Answer(text) => cliprdr
            .submit_format_data(match text {
                Some(t) => FormatDataResponse::new_unicode_string(&t),
                None => FormatDataResponse::new_error(),
            })
            .map_err(|e| err(&e))?,
    };
    stage
        .process_svc_processor_messages(rewrap(messages))
        .map(Some)
        .map_err(|e| err(&e))
}

/// Messages built by the inner `Cliprdr`, addressed to the `ClipChannel` that wraps it.
fn rewrap(messages: SvcProcessorMessages<CliprdrClient>) -> SvcProcessorMessages<ClipChannel> {
    Vec::<SvcMessage>::from(messages).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_lowercase_hex_sha256() {
        let fp = fingerprint(b"abc");
        assert_eq!(
            fp,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn maps_input_to_operations() {
        assert!(matches!(
            operation(Input::Key {
                scancode: 0x1e,
                extended: false,
                pressed: true
            })
            .as_slice(),
            [Operation::KeyPressed(_)]
        ));
        assert!(matches!(
            operation(Input::Unicode {
                ch: 'é',
                pressed: false
            })
            .as_slice(),
            [Operation::UnicodeKeyReleased('é')]
        ));
        assert!(matches!(
            operation(Input::Button {
                button: Button::Right,
                pressed: true
            })
            .as_slice(),
            [Operation::MouseButtonPressed(MouseButton::Right)]
        ));
        // Clipboard text and release-all are handled elsewhere, never as key operations.
        assert!(operation(Input::ClipboardText("x".into())).is_empty());
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        assert_eq!(format!("{:?}", Secret("hunter2".into())), "<redacted>");
    }

    #[test]
    fn snapshot_forces_opaque_alpha() {
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 2, 1);
        assert_eq!((image.width(), image.height()), (2, 1));
        let frame = snapshot(&image);
        assert!(frame.rgba.chunks(4).all(|px| px[3] == 255));
        let _ = &mut image;
    }

    #[tokio::test]
    async fn connect_to_a_closed_port_fails_fast() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let params = ConnectParams {
            host: "127.0.0.1".into(),
            port,
            username: String::new(),
            password: Secret(String::new()),
            domain: None,
            alternate_shell: None,
            work_dir: None,
            width: 640,
            height: 480,
            trusted: vec![],
            decide: Arc::new(|_| false),
            clipboard: None,
            files: None,
        };
        assert!(matches!(
            connect(params, |_| {}, |_| {}).await,
            Err(Error::Io(_))
        ));
    }
}
