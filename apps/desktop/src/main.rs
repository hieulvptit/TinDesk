//! One per-user app for an Ubuntu desktop (X11): the remote-control agent, screen capture,
//! input and clipboard/file sync in a single process started from the user's session.
//!
//! No root and no system service. The agent logic is the same code as `binachicken-agent`;
//! the display helper and the clipboard run as threads of this process and reach the agent
//! through private sockets under `$XDG_RUNTIME_DIR` (mode 0700, same user).
mod setup;
use binachicken_desktop::{embedded, paths};

fn main() {
    // Screen capture re-executes this binary as an isolated worker.
    if std::env::args().nth(1).as_deref() == Some("--capture-worker") {
        if binachicken_seat_helper::capture::worker_main().is_err() {
            std::process::exit(1);
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("setup") {
        if let Err(error) = setup::run(std::env::args().skip(2).collect()) {
            eprintln!("binachicken-desktop: {error}");
            std::process::exit(1);
        }
        return;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(binachicken_agent::cli::main(
        "binachicken-desktop",
        paths::config_file(),
        embedded::start,
    ));
}
