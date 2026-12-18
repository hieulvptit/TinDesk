//! `binachicken-desktop setup`: writes the per-user configuration and the autostart entry.
use crate::paths;
use binachicken_agent::{Result, config::Config};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
};

pub fn run(args: Vec<String>) -> Result<()> {
    let mut backend = None;
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--backend" => backend = Some(it.next().ok_or("missing --backend value")?),
            _ => return Err("usage: binachicken-desktop setup [--backend URL]".into()),
        }
    }
    // Reuse the origin of an earlier system install when it is readable.
    let backend_origin = match backend {
        Some(v) => v,
        None => fs::read("/etc/binachicken/agent.json")
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["backend_origin"].as_str().map(str::to_owned))
            .ok_or("pass --backend https://your-backend (no system install to copy it from)")?,
    };
    let runtime = paths::runtime_dir();
    let config = Config {
        backend_origin,
        identity_path: paths::identity_dir(),
        helper_socket: runtime.join("helper.sock"),
        seat: "seat0".into(),
        relay_only: false,
        sync_socket: Some(runtime.join("sync.sock")),
        ssh_port: None,
    };
    config.validate()?;
    let file = paths::config_file();
    let dir = file.parent().ok_or("config path has no parent")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    write_private(&file, &serde_json::to_vec_pretty(&config)?)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config.identity_path)?;

    let exe = std::env::current_exe()?;
    let exe = exe.to_str().ok_or("binary path is not UTF-8")?;
    if exe.contains(['\n', '"', '\\']) {
        return Err("binary path has characters that cannot go in an autostart entry".into());
    }
    let autostart = paths::autostart_file();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(autostart.parent().ok_or("autostart path has no parent")?)?;
    fs::write(
        &autostart,
        format!(
            "[Desktop Entry]\nType=Application\nName=BinaChicken remote desktop\n\
             Exec=\"{exe}\" run\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"
        ),
    )?;
    println!("Config:    {}", file.display());
    println!("Autostart: {}", autostart.display());
    println!(
        "Next: `{exe} enroll` once (sign in with Google), then log out and in, or run `{exe} run`."
    );
    Ok(())
}

/// Private file, replaced atomically enough for a small config (never follows a symlink).
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(bytes)
}
