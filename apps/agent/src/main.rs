#[tokio::main]
async fn main() {
    binachicken_agent::cli::main("binachicken-agent", default_config_path(), |_| Ok(())).await
}

#[cfg(target_os = "macos")]
fn default_config_path() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default()
        .join("Library/Application Support/BinaChicken/agent.json")
}
#[cfg(not(target_os = "macos"))]
fn default_config_path() -> std::path::PathBuf {
    std::path::PathBuf::from("/etc/binachicken/agent.json")
}
