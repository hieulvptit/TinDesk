//! Per-user locations (XDG), never shared with other users.
use std::path::PathBuf;

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}
fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}
pub fn config_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("binachicken/desktop.json")
}
pub fn identity_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("binachicken")
}
pub fn staging_dir() -> PathBuf {
    xdg("XDG_CACHE_HOME", ".cache").join("binachicken/clipboard-files")
}
pub fn autostart_file() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("autostart/binachicken-desktop.desktop")
}
/// `/run/user/<uid>/binachicken`: created by logind for this user only.
pub fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
        .join("binachicken")
}
