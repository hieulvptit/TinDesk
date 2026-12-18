//! Direct RDP sessions: a connect form, `.rdp` file loading and the remote-desktop view.
//! Independent of the BinaChicken sign-in; credentials live only in memory.
use crate::clipboard::{Content, MacPasteboard, Pasteboard};
use binachicken_rdp::{
    Button, CertPrompt, ConnectParams, FileEvent, Frame, Input, RdpFile, RdpSession, Secret,
};
use eframe::egui;
use std::{
    path::Path,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

pub enum Action {
    None,
    Close,
}

#[derive(Default, Clone)]
struct Form {
    host: String,
    port: String,
    username: String,
    password: String,
    domain: String,
}

#[derive(PartialEq)]
enum Phase {
    Form,
    Connecting,
    Connected,
}

struct CertRequest {
    prompt: CertPrompt,
    reply: mpsc::Sender<bool>,
}

#[derive(Default)]
struct Inner {
    frame: Option<Frame>,
    session: Option<RdpSession>,
    /// Set once the connection finished (error or remote logoff).
    ended: Option<Result<String, String>>,
    cert: Option<CertRequest>,
    connected: bool,
    /// Text the remote copied, waiting to be put on the Mac pasteboard.
    remote_text: Option<String>,
    /// Files the remote copied: (entries, bytes), waiting for the user to fetch them.
    offer: Option<(usize, u64)>,
    /// Progress line while receiving, or the outcome of the last transfer.
    transfer: Option<Transfer>,
}

enum Transfer {
    Running { done: u64, total: u64 },
    Done(std::path::PathBuf),
    Failed(String),
}
type Shared = Arc<Mutex<Inner>>;

fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let (mut v, mut i) = (bytes as f64, 0);
    while v >= 1024. && i < UNITS.len() - 1 {
        v /= 1024.;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

pub struct RdpView {
    form: Form,
    phase: Phase,
    error: Option<String>,
    notice: Option<String>,
    /// From a `.rdp` file: not editable, sent with every connect attempt.
    alternate_shell: Option<String>,
    work_dir: Option<String>,
    size: (u16, u16),
    shared: Shared,
    runtime: Option<tokio::runtime::Runtime>,
    texture: Option<egui::TextureHandle>,
    frame_size: Option<(u32, u32)>,
    focus: bool,
    sent_modifiers: [bool; 3],
    scroll: [f32; 2],
    share_clipboard: bool,
    board: MacPasteboard,
    board_count: i64,
    board_polled: Option<std::time::Instant>,
    /// Answer of the native file chooser running on its own thread.
    picker: Option<mpsc::Receiver<Option<std::path::PathBuf>>>,
}

impl Default for RdpView {
    fn default() -> Self {
        Self::new()
    }
}

impl RdpView {
    pub fn new() -> Self {
        Self {
            form: Form {
                port: "3389".into(),
                ..Default::default()
            },
            phase: Phase::Form,
            error: None,
            notice: None,
            alternate_shell: None,
            work_dir: None,
            size: (1280, 800),
            shared: Default::default(),
            runtime: None,
            texture: None,
            frame_size: None,
            focus: false,
            sent_modifiers: [false; 3],
            scroll: [0.; 2],
            share_clipboard: true,
            board: MacPasteboard,
            board_count: 0,
            board_polled: None,
            picker: None,
        }
    }

    /// A session is connecting or running, so another `.rdp` file needs its own window.
    pub fn is_busy(&self) -> bool {
        self.phase != Phase::Form
    }

    pub fn is_remote(&self) -> bool {
        self.phase != Phase::Form
    }

    /// Reads a `.rdp` file, removes it from disk (PAM files carry one-time tokens, so they
    /// should not pile up in Downloads) and connects, asking for a password only if needed.
    pub fn open_file(&mut self, ctx: &egui::Context, path: &Path) {
        // PAM tokens expire quickly: record how old the file was when we got to it.
        let age = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        binachicken_rdp::log::log(format!(
            "opening .rdp file, age {}",
            age.map_or("unknown".into(), |a| format!("{:.1}s", a.as_secs_f32()))
        ));
        match load_file(path) {
            Ok(file) => {
                self.form = Form {
                    host: file.host.clone(),
                    port: file.port.to_string(),
                    username: file.username.clone().unwrap_or_default(),
                    password: String::new(),
                    domain: file.domain.clone().unwrap_or_default(),
                };
                self.alternate_shell = file.alternate_shell.clone();
                self.work_dir = file.shell_working_directory.clone();
                self.size = (file.width, file.height);
                self.share_clipboard = file.redirect_clipboard;
                self.error = None;
                self.notice = Some(match remove_file(path) {
                    Ok(()) => "The .rdp file was deleted after loading.".into(),
                    Err(e) => format!("Could not delete the .rdp file: {e}"),
                });
                self.connect(ctx);
            }
            Err(e) => {
                self.error = Some(e);
                self.phase = Phase::Form;
            }
        }
    }

    fn params(&self, ctx: &egui::Context) -> Result<ConnectParams, String> {
        let host = self.form.host.trim().to_owned();
        let port: u16 = self
            .form
            .port
            .trim()
            .parse()
            .map_err(|_| "Port must be 1-65535")?;
        if host.is_empty() || port == 0 {
            return Err("Enter a host and port".into());
        }
        let known_host = host.clone();
        // Certificate checks are bypassed on request: every certificate is accepted (jump hosts
        // are self-signed and re-issued). The fingerprint is still recorded for reference.
        let decide: binachicken_rdp::session::CertDecider = Arc::new(move |prompt| {
            trust::remember(&known_host, port, &prompt.fingerprint);
            true
        });
        Ok(ConnectParams {
            trusted: trust::known(&host, port),
            host,
            port,
            username: self.form.username.trim().to_owned(),
            password: Secret(self.form.password.clone()),
            domain: Some(self.form.domain.trim().to_owned()).filter(|d| !d.is_empty()),
            alternate_shell: self.alternate_shell.clone(),
            work_dir: self.work_dir.clone(),
            width: self.size.0,
            height: self.size.1,
            decide,
            clipboard: self.share_clipboard.then(|| {
                let (shared, ctx) = (self.shared.clone(), ctx.clone());
                Arc::new(move |text: String| {
                    shared.lock().unwrap().remote_text = Some(text);
                    ctx.request_repaint();
                }) as binachicken_rdp::clipboard::ClipboardSink
            }),
            files: self.share_clipboard.then(|| {
                let (shared, ctx) = (self.shared.clone(), ctx.clone());
                Arc::new(move |event: FileEvent| {
                    let mut inner = shared.lock().unwrap();
                    match event {
                        FileEvent::Offered { entries, bytes } => {
                            inner.offer = Some((entries, bytes))
                        }
                        FileEvent::Progress { done, total } => {
                            inner.transfer = Some(Transfer::Running { done, total });
                        }
                        FileEvent::Done(dir) => inner.transfer = Some(Transfer::Done(dir)),
                        FileEvent::Failed(e) => inner.transfer = Some(Transfer::Failed(e)),
                    }
                    ctx.request_repaint();
                }) as binachicken_rdp::FileSink
            }),
        })
    }

    fn connect(&mut self, ctx: &egui::Context) {
        let params = match self.params(ctx) {
            Ok(p) => p,
            Err(e) => {
                self.error = Some(e);
                self.phase = Phase::Form;
                return;
            }
        };
        self.disconnect();
        self.error = None;
        // Whatever is on the pasteboard now stays local; only later copies are sent.
        self.board_count = self.board.change_count();
        self.phase = Phase::Connecting;
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                self.error = Some(e.to_string());
                self.phase = Phase::Form;
                return;
            }
        };
        let (shared, c1, c2) = (self.shared.clone(), ctx.clone(), ctx.clone());
        let (frames, ends) = (shared.clone(), shared.clone());
        runtime.spawn(async move {
            // Run in its own task so a panic surfaces as an error instead of hanging the UI.
            let result = tokio::spawn(binachicken_rdp::connect(
                params,
                move |frame| {
                    frames.lock().unwrap().frame = Some(frame);
                    c1.request_repaint();
                },
                move |reason| {
                    ends.lock().unwrap().ended = Some(Ok(reason));
                    c2.request_repaint();
                },
            ))
            .await;
            let mut inner = shared.lock().unwrap();
            match result {
                Ok(Ok(session)) => {
                    inner.session = Some(session);
                    inner.connected = true;
                }
                Ok(Err(e)) => inner.ended = Some(Err(e.to_string())),
                Err(_) => inner.ended = Some(Err("internal error while connecting".into())),
            }
        });
        self.runtime = Some(runtime);
    }

    fn disconnect(&mut self) {
        {
            let mut inner = self.shared.lock().unwrap();
            if let Some(cert) = inner.cert.take() {
                let _ = cert.reply.send(false);
            }
            *inner = Inner::default();
        }
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
        self.texture = None;
        self.frame_size = None;
        self.focus = false;
        self.sent_modifiers = [false; 3];
        self.scroll = [0.; 2];
        self.board_polled = None;
        self.phase = Phase::Form;
    }

    fn send(&self, input: Input) {
        if let Some(s) = &self.shared.lock().unwrap().session {
            s.send(input);
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui) -> Action {
        let ctx = ui.ctx().clone();
        // Pick up results from the connection task.
        let (ended, connected) = {
            let mut inner = self.shared.lock().unwrap();
            (inner.ended.take(), inner.connected)
        };
        if let Some(result) = ended {
            self.disconnect();
            self.error = Some(match result {
                Ok(reason) => format!("Session ended: {reason}"),
                Err(e) => e,
            });
        } else if connected && self.phase == Phase::Connecting {
            self.phase = Phase::Connected;
        }
        self.cert_dialog(&ctx);
        match self.phase {
            Phase::Form => self.form_screen(ui, &ctx),
            Phase::Connecting => {
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() * 0.38).max(24.));
                    ui.spinner();
                    ui.add_space(12.);
                    ui.heading(format!("Connecting to {}", self.form.host));
                    if let Some(n) = &self.notice {
                        ui.label(n);
                    }
                    ui.add_space(12.);
                    if ui.button("Cancel").clicked() {
                        self.disconnect();
                    }
                });
                Action::None
            }
            Phase::Connected => self.remote_screen(ui, &ctx),
        }
    }

    fn cert_dialog(&mut self, ctx: &egui::Context) {
        let mut answer = None;
        {
            let inner = self.shared.lock().unwrap();
            if let Some(req) = &inner.cert {
                egui::Window::new("Untrusted server certificate")
                    .min_width(460.)
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0., 0.])
                    .show(ctx, |ui| {
                        ui.label(format!(
                            "{} presented a certificate that could not be verified.",
                            req.prompt.host
                        ));
                        ui.label(egui::RichText::new(&req.prompt.reason).weak());
                        ui.add_space(6.);
                        ui.label("SHA-256 fingerprint:");
                        ui.monospace(&req.prompt.fingerprint);
                        ui.add_space(8.);
                        ui.label(
                            "Trust it only if you expect this server (for example your PAM host).",
                        );
                        ui.horizontal(|ui| {
                            if ui.button("Trust and connect").clicked() {
                                answer = Some(true);
                            }
                            if ui.button("Cancel").clicked() {
                                answer = Some(false);
                            }
                        });
                    });
            }
        }
        if let Some(trusted) = answer {
            let mut inner = self.shared.lock().unwrap();
            if let Some(req) = inner.cert.take() {
                if trusted {
                    let port = self.form.port.trim().parse().unwrap_or(3389);
                    trust::remember(&req.prompt.host, port, &req.prompt.fingerprint);
                }
                let _ = req.reply.send(trusted);
            }
        }
    }

    /// Native chooser via AppleScript (no extra GUI crate); a cancelled dialog yields `None`.
    fn pick_file(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        self.picker = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let out = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "POSIX path of (choose file with prompt \"Choose a .rdp file\" of type {\"rdp\"})",
                ])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|p| !p.is_empty())
                .map(std::path::PathBuf::from);
            let _ = tx.send(out);
            ctx.request_repaint();
        });
    }

    fn form_screen(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Action {
        let mut action = Action::None;
        if let Some(rx) = &self.picker {
            match rx.try_recv() {
                Ok(choice) => {
                    self.picker = None;
                    if let Some(path) = choice {
                        self.open_file(ctx, &path);
                        return action;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.picker = None,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(200))
                }
            }
        }
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.12).max(16.));
            ui.heading("Remote Desktop (RDP)");
            ui.label(
                egui::RichText::new(
                    "Connect to a Windows host, open a .rdp file, or drop one on this window.",
                )
                .weak(),
            );
            ui.add_space(16.);
            egui::Frame::group(ui.style())
                .inner_margin(16)
                .show(ui, |ui| {
                    ui.set_width(380.);
                    egui::Grid::new("rdp-form")
                        .num_columns(2)
                        .spacing([10., 10.])
                        .show(ui, |ui| {
                            ui.label("Host");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.form.host)
                                        .desired_width(210.),
                                );
                                ui.label(":");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.form.port)
                                        .desired_width(64.),
                                );
                            });
                            ui.end_row();
                            ui.label("Username");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.form.username)
                                    .desired_width(280.),
                            );
                            ui.end_row();
                            ui.label("Domain");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.form.domain)
                                    .desired_width(280.),
                            );
                            ui.end_row();
                            ui.label("Password");
                            let pw = ui.add(
                                egui::TextEdit::singleline(&mut self.form.password)
                                    .password(true)
                                    .desired_width(280.),
                            );
                            if pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                self.connect(ctx);
                            }
                            ui.end_row();
                        });
                    if self.alternate_shell.is_some() {
                        ui.add_space(6.);
                        ui.label(
                            egui::RichText::new("Launch target from .rdp file is set.").weak(),
                        );
                    }
                    if let Some(e) = &self.error {
                        ui.add_space(8.);
                        ui.colored_label(egui::Color32::LIGHT_RED, e);
                    }
                    if let Some(n) = &self.notice {
                        ui.add_space(4.);
                        ui.label(egui::RichText::new(n).weak());
                    }
                    ui.add_space(12.);
                    ui.horizontal(|ui| {
                        if ui
                            .add_sized([120., 32.], egui::Button::new("Connect"))
                            .clicked()
                        {
                            self.connect(ctx);
                        }
                        if ui
                            .add_enabled(
                                self.picker.is_none(),
                                egui::Button::new("Open .rdp file…")
                                    .min_size(egui::vec2(130., 32.)),
                            )
                            .clicked()
                        {
                            self.pick_file(ctx);
                        }
                        if ui
                            .add_sized([80., 32.], egui::Button::new("Back"))
                            .clicked()
                        {
                            action = Action::Close;
                        }
                    });
                });
        });
        action
    }

    fn remote_screen(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> Action {
        if let Some(frame) = self.shared.lock().unwrap().frame.take() {
            let image = egui::ColorImage::from_rgba_premultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.rgba,
            );
            match self.texture.as_mut() {
                Some(t) => t.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("rdp-desktop", image, egui::TextureOptions::LINEAR))
                }
            }
            self.frame_size = Some((frame.width, frame.height));
        }
        self.sync_clipboard(ctx);
        let mut action = Action::None;
        egui::Area::new(egui::Id::unique("rdp-toolbar"))
            .anchor(egui::Align2::RIGHT_TOP, [-8., 8.])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    self.transfer_ui(ui);
                    ui.checkbox(&mut self.share_clipboard, "Clipboard");
                    if ui.small_button("Disconnect").clicked() {
                        action = Action::Close;
                    }
                });
            });
        if matches!(action, Action::Close) {
            self.disconnect();
            return Action::None;
        }
        let (Some(texture), Some((w, h))) = (self.texture.as_ref(), self.frame_size) else {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.38).max(24.));
                ui.spinner();
                ui.label("Waiting for the first frame…");
            });
            return Action::None;
        };
        let bounds = ui.available_rect_before_wrap();
        let scale = (bounds.width() / w as f32).min(bounds.height() / h as f32);
        let rect = egui::Rect::from_center_size(
            bounds.center(),
            egui::vec2(w as f32 * scale, h as f32 * scale),
        );
        let response = ui.interact(
            rect,
            ui.scope_id().with("rdp-desktop"),
            egui::Sense::click_and_drag(),
        );
        ui.painter().image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
            egui::Color32::WHITE,
        );
        let (events, modifiers, pointer, focused) = ctx.input(|i| {
            (
                i.events.clone(),
                i.modifiers,
                i.pointer.latest_pos(),
                i.focused,
            )
        });
        let click_outside = events
            .iter()
            .any(|e| matches!(e, egui::Event::PointerButton { pos, pressed: true, .. } if !rect.contains(*pos)));
        if self.focus && (!focused || click_outside) {
            self.release();
        }
        if response.is_pointer_button_down_on() || response.clicked() {
            self.focus = true;
            response.request_focus();
        }
        if self.focus && focused {
            ctx.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Normal,
                    rect,
                    cursor_rect: egui::Rect::from_min_size(
                        pointer.unwrap_or(rect.center()),
                        egui::vec2(1., 18.),
                    ),
                    should_interrupt_composition: false,
                });
            });
            self.forward(&events, modifiers, rect, (w, h));
        }
        Action::None
    }

    /// Mac pasteboard ⇄ remote clipboard (text only). Remote text is written first and its
    /// change count remembered so it is not echoed back.
    fn sync_clipboard(&mut self, ctx: &egui::Context) {
        if !self.share_clipboard {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let remote = self.shared.lock().unwrap().remote_text.take();
        if let Some(text) = remote
            && self.board.write_text(&text).is_ok()
        {
            self.board_count = self.board.change_count();
        }
        let due = self
            .board_polled
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
        if !due {
            return;
        }
        self.board_polled = Some(std::time::Instant::now());
        let count = self.board.change_count();
        if count != self.board_count {
            self.board_count = count;
            // `read` already skips items marked secret by password managers.
            match self.board.read() {
                Some(Content::Text(text)) => self.send(Input::ClipboardText(text)),
                Some(Content::Files(paths)) => self.send(Input::ClipboardFiles(paths)),
                None => {}
            }
        }
    }

    /// Receive button and transfer status. Remote files are only saved on an explicit click.
    fn transfer_ui(&mut self, ui: &mut egui::Ui) {
        let (offer, transfer) = {
            let inner = self.shared.lock().unwrap();
            let t = match &inner.transfer {
                Some(Transfer::Running { done, total }) => {
                    Some((Some((*done, *total)), None, None))
                }
                Some(Transfer::Done(p)) => Some((None, Some(p.clone()), None)),
                Some(Transfer::Failed(e)) => Some((None, None, Some(e.clone()))),
                None => None,
            };
            (inner.offer, t)
        };
        match transfer {
            Some((Some((done, total)), ..)) => {
                ui.add(
                    egui::ProgressBar::new(if total == 0 {
                        1.
                    } else {
                        done as f32 / total as f32
                    })
                    .desired_width(120.)
                    .text(format!("{} / {}", human(done), human(total))),
                );
                return;
            }
            Some((_, Some(dir), _)) => {
                ui.label("Saved");
                if ui.small_button("Show").clicked() {
                    let _ = std::process::Command::new("open")
                        .arg("-R")
                        .arg(&dir)
                        .spawn();
                }
                if ui.small_button("×").clicked() {
                    self.shared.lock().unwrap().transfer = None;
                }
            }
            Some((_, _, Some(e))) => {
                ui.colored_label(
                    egui::Color32::LIGHT_RED,
                    format!("File transfer failed: {e}"),
                );
                if ui.small_button("×").clicked() {
                    self.shared.lock().unwrap().transfer = None;
                }
            }
            _ => {}
        }
        if let Some((entries, bytes)) = offer
            && ui
                .small_button(format!("Receive {entries} item(s), {}", human(bytes)))
                .on_hover_text("Save what the remote copied into ~/Downloads")
                .clicked()
        {
            let dir = std::env::var_os("HOME")
                .map(|h| std::path::PathBuf::from(h).join("Downloads"))
                .unwrap_or_else(std::env::temp_dir);
            {
                let mut inner = self.shared.lock().unwrap();
                inner.offer = None;
                inner.transfer = Some(Transfer::Running {
                    done: 0,
                    total: bytes,
                });
            }
            self.send(Input::Download(dir));
        }
    }

    fn release(&mut self) {
        self.send(Input::ReleaseAll);
        self.sent_modifiers = [false; 3];
        self.focus = false;
    }

    fn to_remote(rect: egui::Rect, size: (u32, u32), p: egui::Pos2) -> Option<(u16, u16)> {
        if !rect.contains(p) {
            return None;
        }
        let x = ((p.x - rect.left()) / rect.width() * size.0 as f32).clamp(0., size.0 as f32 - 1.);
        let y = ((p.y - rect.top()) / rect.height() * size.1 as f32).clamp(0., size.1 as f32 - 1.);
        Some((x as u16, y as u16))
    }

    /// Cmd acts as Ctrl on the remote, like the Ubuntu sessions of this client.
    fn sync_modifiers(&mut self, m: egui::Modifiers) {
        let want = [m.ctrl || m.mac_cmd, m.shift, m.alt];
        for (i, (code, name)) in [(0x1d_u8, "ctrl"), (0x2a, "shift"), (0x38, "alt")]
            .into_iter()
            .enumerate()
        {
            let _ = name;
            if want[i] != self.sent_modifiers[i] {
                self.sent_modifiers[i] = want[i];
                self.send(Input::Key {
                    scancode: code,
                    extended: false,
                    pressed: want[i],
                });
            }
        }
    }

    fn forward(
        &mut self,
        events: &[egui::Event],
        modifiers: egui::Modifiers,
        rect: egui::Rect,
        size: (u32, u32),
    ) {
        for event in events {
            match event {
                egui::Event::WindowFocused(false) => self.release(),
                egui::Event::PointerMoved(p) => {
                    if let Some((x, y)) = Self::to_remote(rect, size, *p) {
                        self.send(Input::Pointer { x, y });
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    self.sync_modifiers(*modifiers);
                    let button = match button {
                        egui::PointerButton::Primary => Button::Left,
                        egui::PointerButton::Secondary => Button::Right,
                        egui::PointerButton::Middle => Button::Middle,
                        _ => continue,
                    };
                    // A release outside the view still has to reach the server.
                    if let Some((x, y)) = Self::to_remote(rect, size, *pos) {
                        self.send(Input::Pointer { x, y });
                    } else if *pressed {
                        continue;
                    }
                    self.send(Input::Button {
                        button,
                        pressed: *pressed,
                    });
                }
                egui::Event::MouseWheel { delta, unit, .. } => {
                    let k = match unit {
                        egui::MouseWheelUnit::Point => 3.,
                        egui::MouseWheelUnit::Line => 120.,
                        egui::MouseWheelUnit::Page => 600.,
                    };
                    for (axis, vertical) in [(1, true), (0, false)] {
                        let d = if vertical { delta.y } else { delta.x };
                        self.scroll[axis] += d * k;
                        let units = self.scroll[axis].trunc();
                        if units != 0. {
                            self.scroll[axis] -= units;
                            let units = units.clamp(-3600., 3600.) as i16;
                            // RDP: positive horizontal units scroll right; egui's are the reverse.
                            self.send(Input::Wheel {
                                vertical,
                                units: if vertical { units } else { -units },
                            });
                        }
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    self.sync_modifiers(*modifiers);
                    let shortcut = modifiers.ctrl || modifiers.mac_cmd || modifiers.alt;
                    if let Some((scancode, extended, printable)) = scancode(*key)
                        && (!printable || shortcut)
                    {
                        self.send(Input::Key {
                            scancode,
                            extended,
                            pressed: *pressed,
                        });
                    }
                }
                egui::Event::Text(text) | egui::Event::Ime(egui::ImeEvent::Commit(text)) => {
                    for ch in text.chars().filter(|c| !c.is_control()) {
                        self.send(Input::Unicode { ch, pressed: true });
                        self.send(Input::Unicode { ch, pressed: false });
                    }
                }
                egui::Event::ModifiersChanged(m) => self.sync_modifiers(*m),
                _ => {}
            }
        }
        self.sync_modifiers(modifiers);
    }
}

fn load_file(path: &Path) -> Result<RdpFile, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("Cannot open file: {e}"))?;
    if !meta.is_file() || meta.len() > binachicken_rdp::rdpfile::MAX_FILE_BYTES as u64 {
        return Err("Not a valid .rdp file".into());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("Cannot read file: {e}"))?;
    RdpFile::parse(&bytes).map_err(|e| e.to_string())
}

/// Only plain `.rdp` files (never symlinks or directories) are removed.
fn remove_file(path: &Path) -> std::io::Result<()> {
    let is_rdp = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rdp"));
    let is_plain = std::fs::symlink_metadata(path)?.is_file();
    if is_rdp && is_plain {
        std::fs::remove_file(path)
    } else {
        Ok(())
    }
}

pub fn is_rdp_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rdp"))
}

/// (scancode, extended, printable). Printable keys normally arrive as `Event::Text`.
fn scancode(key: egui::Key) -> Option<(u8, bool, bool)> {
    use egui::Key::*;
    let (code, ext, printable) = match key {
        A => (0x1e, false, true),
        B => (0x30, false, true),
        C => (0x2e, false, true),
        D => (0x20, false, true),
        E => (0x12, false, true),
        F => (0x21, false, true),
        G => (0x22, false, true),
        H => (0x23, false, true),
        I => (0x17, false, true),
        J => (0x24, false, true),
        K => (0x25, false, true),
        L => (0x26, false, true),
        M => (0x32, false, true),
        N => (0x31, false, true),
        O => (0x18, false, true),
        P => (0x19, false, true),
        Q => (0x10, false, true),
        R => (0x13, false, true),
        S => (0x1f, false, true),
        T => (0x14, false, true),
        U => (0x16, false, true),
        V => (0x2f, false, true),
        W => (0x11, false, true),
        X => (0x2d, false, true),
        Y => (0x15, false, true),
        Z => (0x2c, false, true),
        Num1 => (0x02, false, true),
        Num2 => (0x03, false, true),
        Num3 => (0x04, false, true),
        Num4 => (0x05, false, true),
        Num5 => (0x06, false, true),
        Num6 => (0x07, false, true),
        Num7 => (0x08, false, true),
        Num8 => (0x09, false, true),
        Num9 => (0x0a, false, true),
        Num0 => (0x0b, false, true),
        Minus => (0x0c, false, true),
        Equals => (0x0d, false, true),
        OpenBracket => (0x1a, false, true),
        CloseBracket => (0x1b, false, true),
        Semicolon => (0x27, false, true),
        Quote => (0x28, false, true),
        Backtick => (0x29, false, true),
        Backslash => (0x2b, false, true),
        Comma => (0x33, false, true),
        Period => (0x34, false, true),
        Slash => (0x35, false, true),
        Space => (0x39, false, true),
        Escape => (0x01, false, false),
        Backspace => (0x0e, false, false),
        Tab => (0x0f, false, false),
        Enter => (0x1c, false, false),
        F1 => (0x3b, false, false),
        F2 => (0x3c, false, false),
        F3 => (0x3d, false, false),
        F4 => (0x3e, false, false),
        F5 => (0x3f, false, false),
        F6 => (0x40, false, false),
        F7 => (0x41, false, false),
        F8 => (0x42, false, false),
        F9 => (0x43, false, false),
        F10 => (0x44, false, false),
        F11 => (0x57, false, false),
        F12 => (0x58, false, false),
        Insert => (0x52, true, false),
        Delete => (0x53, true, false),
        Home => (0x47, true, false),
        End => (0x4f, true, false),
        PageUp => (0x49, true, false),
        PageDown => (0x51, true, false),
        ArrowLeft => (0x4b, true, false),
        ArrowUp => (0x48, true, false),
        ArrowRight => (0x4d, true, false),
        ArrowDown => (0x50, true, false),
        _ => return None,
    };
    Some((code, ext, printable))
}

/// Remembers server certificate fingerprints the user trusted, per `host:port`.
mod trust {
    use std::{io::Write, path::PathBuf};

    fn path() -> Option<PathBuf> {
        Some(
            PathBuf::from(std::env::var_os("HOME")?)
                .join("Library/Application Support/BinaChicken/rdp-trusted"),
        )
    }
    pub fn known(host: &str, port: u16) -> Vec<String> {
        let key = format!("{}:{port}", host.to_ascii_lowercase());
        let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return vec![];
        };
        text.lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(k, _)| *k == key)
            .map(|(_, fp)| fp.trim().to_owned())
            .collect()
    }
    pub fn remember(host: &str, port: u16, fingerprint: &str) {
        let Some(path) = path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{}:{port} {fingerprint}", host.to_ascii_lowercase());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_only_plain_rdp_files() {
        let dir = tempfile::tempdir().unwrap();
        let rdp = dir.path().join("a.rdp");
        std::fs::write(&rdp, "full address:s:h\r\n").unwrap();
        assert!(load_file(&rdp).is_ok());
        remove_file(&rdp).unwrap();
        assert!(!rdp.exists());

        let other = dir.path().join("keep.txt");
        std::fs::write(&other, "x").unwrap();
        remove_file(&other).unwrap();
        assert!(other.exists());

        let link = dir.path().join("l.rdp");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        remove_file(&link).unwrap();
        assert!(link.exists() && other.exists());
    }

    #[test]
    fn rejects_bad_files_without_deleting() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.rdp");
        std::fs::write(&bad, "nothing useful").unwrap();
        assert!(load_file(&bad).is_err());
        assert!(bad.exists());
    }

    #[test]
    fn common_keys_have_scancodes() {
        assert_eq!(scancode(egui::Key::A), Some((0x1e, false, true)));
        assert_eq!(scancode(egui::Key::ArrowLeft), Some((0x4b, true, false)));
        assert_eq!(scancode(egui::Key::F11), Some((0x57, false, false)));
    }
}
