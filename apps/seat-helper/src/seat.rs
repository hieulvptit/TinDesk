//! Discover the active local Xorg server; never trust DISPLAY from the service environment.
#[cfg(target_os = "linux")]
use crate::x11;
use crate::{Result, error};
use std::{
    collections::BTreeMap,
    io::Read,
    os::fd::AsRawFd,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
#[cfg(target_os = "linux")]
use std::{fs, os::unix::fs::MetadataExt};

#[derive(Default)]
pub struct SessionProperties(BTreeMap<String, String>);
impl SessionProperties {
    pub fn parse(text: &str) -> Self {
        Self(
            text.lines()
                .filter_map(|l| l.split_once('=').map(|(k, v)| (k.into(), v.into())))
                .collect(),
        )
    }
    fn get(&self, key: &str) -> &str {
        self.0.get(key).map(String::as_str).unwrap_or("")
    }
}
pub fn display_number(display: &str) -> Option<u16> {
    let number = display.strip_prefix(':')?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}
pub fn physical_session(s: &SessionProperties) -> bool {
    s.get("Seat") == "seat0"
        && s.get("Type") == "x11"
        && s.get("Remote") == "no"
        && s.get("Active") == "yes"
        && s.get("VTNr").parse::<u32>().is_ok_and(|v| v > 0)
        && display_number(s.get("Display")).is_some()
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ServerIdentity {
    pub process_start: String,
    pub socket_inode: u64,
    pub authority_inode: u64,
    pub authority_modified_ns: i128,
    /// A persistent probe is lost on reset, even if the PID/socket have not changed.
    pub connection_epoch: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DisplayTarget {
    pub seat: String,
    pub display: String,
    pub authority: PathBuf,
    pub identity: ServerIdentity,
    pub width: u32,
    pub height: u32,
    pub output: String,
    pub origin_x: u32,
    pub origin_y: u32,
}
impl DisplayTarget {
    pub fn socket_path(&self) -> Result<PathBuf> {
        let number = display_number(&self.display).ok_or_else(|| error("invalid local display"))?;
        Ok(PathBuf::from(format!("/tmp/.X11-unix/X{number}")))
    }
}
#[derive(Default)]
pub struct SeatMonitor {
    output_selector: Option<String>,
    /// Set for a per-user desktop app: the user's own X display and cookie, used as given
    /// instead of discovering the physical seat's Xorg through logind and /proc.
    user_session: Option<(String, PathBuf)>,
    #[cfg(target_os = "linux")]
    probe: x11::ServerProbe,
}
/// Execute a trusted discovery query with bounded output and cancellable waiting.
/// Production callers use fixed loginctl arguments, never IPC-provided commands.
pub fn command_output(
    command: &mut Command,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    if cancelled() {
        return Err(error("seat discovery cancelled"));
    }
    struct QueryChild(Child);
    impl Drop for QueryChild {
        fn drop(&mut self) {
            // Reap even when parsing, timeout or cancellation fails.
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = QueryChild(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut stdout = child
        .0
        .stdout
        .take()
        .ok_or_else(|| error("missing discovery output"))?;
    let fd = stdout.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    let started = Instant::now();
    let mut output = Vec::new();
    const LIMIT: usize = 64 * 1024;
    loop {
        if cancelled() {
            return Err(error("seat discovery cancelled"));
        }
        if started.elapsed() >= timeout {
            return Err(error("seat discovery timed out"));
        }
        let status = child.0.try_wait()?;
        // Nonblocking reads also avoid waiting for descendants inheriting stdout.
        match stdout
            .by_ref()
            .take((LIMIT + 1 - output.len()) as u64)
            .read_to_end(&mut output)
        {
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e.into()),
        }
        if output.len() > LIMIT {
            return Err(error("seat discovery output exceeds limit"));
        }
        if let Some(status) = status {
            if !status.success() {
                return Err(error("logind query failed"));
            }
            return Ok(String::from_utf8(output)?);
        }
        thread::sleep(Duration::from_millis(5));
    }
}
#[cfg(target_os = "linux")]
fn loginctl(args: &[&str], cancelled: &dyn Fn() -> bool) -> Result<String> {
    command_output(
        Command::new("/usr/bin/loginctl").args(args),
        Duration::from_secs(1),
        cancelled,
    )
}
impl SeatMonitor {
    /// A monitor for the X display of the user's own graphical session (`$DISPLAY`,
    /// `$XAUTHORITY`). The lock screen of an Xorg session lives on this same display.
    pub fn for_user_session(
        display: String,
        authority: PathBuf,
        output_selector: Option<String>,
    ) -> Result<Self> {
        if display_number(&display).is_none() {
            return Err(error("DISPLAY must be a local display such as :0"));
        }
        if !authority.is_absolute() {
            return Err(error("X authority path must be absolute"));
        }
        let mut monitor = Self::with_output(output_selector);
        monitor.user_session = Some((display, authority));
        Ok(monitor)
    }
    pub fn with_output(output_selector: Option<String>) -> Self {
        Self {
            output_selector,
            user_session: None,
            #[cfg(target_os = "linux")]
            probe: Default::default(),
        }
    }
    pub fn current(&mut self) -> Result<Option<DisplayTarget>> {
        self.current_with_cancel(&|| false)
    }
    pub fn current_with_cancel(
        &mut self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<DisplayTarget>> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (cancelled, &self.output_selector);
            Err(error("physical seat discovery requires Linux/logind"))
        }
        #[cfg(target_os = "linux")]
        self.current_linux(cancelled)
    }
    #[cfg(target_os = "linux")]
    fn current_linux(&mut self, cancelled: &dyn Fn() -> bool) -> Result<Option<DisplayTarget>> {
        if let Some((display, authority)) = self.user_session.clone() {
            return self.current_user(&display, &authority);
        }
        let session = loginctl(
            &["show-seat", "seat0", "-p", "ActiveSession", "--value"],
            cancelled,
        )?;
        let session = session.trim();
        if session.is_empty() {
            self.probe.invalidate();
            return Ok(None);
        }
        // Session IDs come from logind and are separate arguments, never shell fragments.
        let props = SessionProperties::parse(&loginctl(&["show-session", session], cancelled)?);
        if !physical_session(&props) {
            self.probe.invalidate();
            return Ok(None);
        }
        let mut found = None;
        for entry in fs::read_dir("/proc")? {
            if cancelled() {
                return Err(error("seat discovery cancelled"));
            }
            let entry = entry?;
            if !entry
                .file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
            {
                continue;
            }
            let dir = entry.path();
            let Ok(cmd) = fs::read(dir.join("cmdline")) else {
                continue;
            };
            let args: Vec<_> = cmd
                .split(|b| *b == 0)
                .filter_map(|v| std::str::from_utf8(v).ok())
                .collect();
            let Some(_) = args.first() else {
                continue;
            };
            // argv[0] alone is forgeable by an unrelated local process.
            let Ok(executable) = fs::read_link(dir.join("exe")) else {
                continue;
            };
            let Ok(executable_metadata) = fs::metadata(&executable) else {
                continue;
            };
            if executable_metadata.uid() != 0 || executable_metadata.mode() & 0o022 != 0 {
                continue;
            }
            let base = executable.file_name().unwrap_or_default();
            if base != "Xorg" && base != "X" {
                continue;
            }
            if !args.contains(&props.get("Display"))
                || !args.contains(&format!("vt{}", props.get("VTNr")).as_str())
            {
                continue;
            }
            if !args.windows(2).any(|v| v == ["-seat", "seat0"]) {
                continue;
            }
            let Some(auth) = args
                .windows(2)
                .find(|v| v[0] == "-auth")
                .map(|v| PathBuf::from(v[1]))
            else {
                continue;
            };
            if !auth.is_absolute() {
                continue;
            }
            let stat = fs::read_to_string(dir.join("stat"))?;
            let start = stat
                .rsplit_once(')')
                .ok_or_else(|| error("invalid process identity"))?
                .1
                .split_whitespace()
                .nth(19)
                .ok_or_else(|| error("missing process start time"))?;
            let mut target = DisplayTarget {
                seat: "seat0".into(),
                display: props.get("Display").into(),
                authority: auth,
                identity: ServerIdentity {
                    process_start: format!(
                        "{}:{}:{start}",
                        fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
                        entry.file_name().to_string_lossy()
                    ),
                    socket_inode: 0,
                    authority_inode: 0,
                    authority_modified_ns: 0,
                    connection_epoch: 0,
                },
                output: String::new(),
                origin_x: 0,
                origin_y: 0,
                width: 0,
                height: 0,
            };
            let socket = fs::metadata(target.socket_path()?)?;
            let authority = fs::metadata(&target.authority)?;
            target.identity.socket_inode = socket.ino();
            target.identity.authority_inode = authority.ino();
            target.identity.authority_modified_ns =
                i128::from(authority.mtime()) * 1_000_000_000 + i128::from(authority.mtime_nsec());
            if found.is_some() {
                return Err(error("ambiguous physical Xorg server"));
            }
            found = Some(target);
        }
        let Some(target) = found else {
            self.probe.invalidate();
            return Ok(None);
        };
        if cancelled() {
            return Err(error("seat discovery cancelled"));
        }
        self.finish(target).map(Some)
    }
    /// The user's own session display. `None` while the X server is not reachable (the session
    /// is ending or has not started), so callers wait instead of failing.
    #[cfg(target_os = "linux")]
    fn current_user(
        &mut self,
        display: &str,
        authority: &std::path::Path,
    ) -> Result<Option<DisplayTarget>> {
        let mut target = DisplayTarget {
            seat: "seat0".into(),
            display: display.into(),
            authority: authority.to_path_buf(),
            identity: ServerIdentity {
                process_start: String::new(),
                socket_inode: 0,
                authority_inode: 0,
                authority_modified_ns: 0,
                connection_epoch: 0,
            },
            output: String::new(),
            origin_x: 0,
            origin_y: 0,
            width: 0,
            height: 0,
        };
        let (Ok(socket), Ok(authority)) = (
            fs::metadata(target.socket_path()?),
            fs::metadata(&target.authority),
        ) else {
            self.probe.invalidate();
            return Ok(None);
        };
        target.identity.process_start = format!(
            "{}:{display}:{}",
            fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim(),
            socket.ino()
        );
        target.identity.socket_inode = socket.ino();
        target.identity.authority_inode = authority.ino();
        target.identity.authority_modified_ns =
            i128::from(authority.mtime()) * 1_000_000_000 + i128::from(authority.mtime_nsec());
        match self.finish(target) {
            Ok(target) => Ok(Some(target)),
            // Connection refused/closed: the server is gone or restarting.
            Err(_) => {
                self.probe.invalidate();
                Ok(None)
            }
        }
    }
    #[cfg(target_os = "linux")]
    fn finish(&mut self, mut target: DisplayTarget) -> Result<DisplayTarget> {
        let (epoch, _, _) = self.probe.refresh(&target)?;
        target.identity.connection_epoch = epoch;
        let output = x11::selected_output(&target, self.output_selector.as_deref())?;
        target.width = output.width;
        target.height = output.height;
        target.output = output.name;
        target.origin_x = output.x;
        target.origin_y = output.y;
        Ok(target)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputGeometry {
    pub name: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}
impl OutputGeometry {
    pub fn root_position(&self, x: u32, y: u32) -> Result<(i16, i16)> {
        if x >= self.width || y >= self.height {
            return Err(error("pointer outside selected output"));
        }
        Ok((
            i16::try_from(self.x.checked_add(x).ok_or("pointer overflow")?)?,
            i16::try_from(self.y.checked_add(y).ok_or("pointer overflow")?)?,
        ))
    }
}
pub fn select_output(outputs: &[OutputGeometry], name: Option<&str>) -> Result<OutputGeometry> {
    let selected = if let Some(name) = name {
        outputs.iter().find(|o| o.name == name)
    } else {
        outputs
            .iter()
            .find(|o| o.primary)
            .or_else(|| outputs.first())
    };
    selected
        .cloned()
        .ok_or_else(|| error("selected physical RandR output unavailable"))
}
