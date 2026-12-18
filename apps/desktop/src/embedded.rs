//! The display helper and the clipboard, as threads of this process.
use crate::paths;
use binachicken_agent::{Result, config::Config};
use binachicken_seat_helper::{
    ipc::{authorize_uid, peer_uid, serve_unguarded},
    recovery::boot_time_ms,
    seat::SeatMonitor,
};
use binachicken_sync_helper::{bridge, x11clip};
use std::{
    io::ErrorKind,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};

/// Called once, before the agent starts.
pub fn start(config: &Config) -> Result<()> {
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    if session == "wayland" {
        return Err("this app needs an X11 session: log out and choose \"Ubuntu on Xorg\" on the login screen".into());
    }
    let display = std::env::var("DISPLAY")
        .map_err(|_| "DISPLAY is not set: start this inside your graphical session")?;
    let authority = std::env::var_os("XAUTHORITY")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".Xauthority")
        });
    let monitor = SeatMonitor::for_user_session(display, authority, None)?;
    private_dir(&paths::runtime_dir())?;
    start_display_helper(&config.helper_socket, monitor)?;
    if let Some(sync_socket) = config.sync_socket.clone() {
        start_clipboard(sync_socket);
    }
    Ok(())
}

/// The directory must be ours and closed to others, or another user could swap the sockets.
fn private_dir(path: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a private directory of this user",
            path.display()
        )
        .into());
    }
    Ok(())
}

fn start_display_helper(socket: &Path, mut monitor: SeatMonitor) -> Result<()> {
    if let Some(parent) = socket.parent() {
        private_dir(parent)?;
    }
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    let owner = unsafe { libc::geteuid() };
    thread::Builder::new()
        .name("binachicken-display".into())
        .spawn(move || {
            let stop = AtomicBool::new(false);
            let mut generation = 0u64;
            loop {
                match listener.accept() {
                    Ok((mut peer, _)) => {
                        if peer_uid(&peer)
                            .and_then(|u| authorize_uid(u, owner))
                            .is_err()
                        {
                            continue;
                        }
                        let _ = peer.set_read_timeout(Some(Duration::from_millis(100)));
                        let _ = peer.set_write_timeout(Some(Duration::from_millis(100)));
                        if let Err(e) = serve_unguarded(
                            &mut peer,
                            &mut |cancelled| monitor.current_with_cancel(cancelled),
                            &mut generation,
                            || boot_time_ms().unwrap_or(u64::MAX),
                            &stop,
                        ) {
                            eprintln!("binachicken-desktop: display session ended: {e}");
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50))
                    }
                    Err(e) => {
                        eprintln!("binachicken-desktop: display helper stopped: {e}");
                        return;
                    }
                }
            }
        })?;
    Ok(())
}

/// Clipboard text and files over the agent's sync socket (listening only during a session).
fn start_clipboard(socket: PathBuf) {
    let _ = thread::Builder::new()
        .name("binachicken-clipboard".into())
        .spawn(move || {
            let staging = paths::staging_dir();
            binachicken_sync::purge_older_than(&staging, Duration::from_secs(24 * 3600));
            let (clipboard, events) = loop {
                match x11clip::start() {
                    Ok(v) => break v,
                    Err(e) => {
                        eprintln!("binachicken-desktop: no usable X11 clipboard: {e}");
                        thread::sleep(Duration::from_secs(5));
                    }
                }
            };
            loop {
                if let Ok(stream) = UnixStream::connect(&socket) {
                    if let Err(e) =
                        bridge::run_session(stream, clipboard.clone(), &events, &staging)
                    {
                        eprintln!("binachicken-desktop: clipboard session ended: {e}");
                    }
                } else {
                    // Nothing is listening, so nothing may pile up for the next session.
                    while events.try_recv().is_ok() {}
                }
                thread::sleep(Duration::from_secs(2));
            }
        });
}
