//! Needs an X server: run through `xvfb-run -a cargo test -p binachicken-desktop -- --ignored`.
use binachicken_agent::{config::Config, helper::Helper};
use binachicken_protocol::HelperEvent;
use std::time::Duration;

#[tokio::test]
#[ignore = "requires an X11 display (xvfb-run)"]
async fn embedded_helper_serves_the_agent_and_sees_the_user_display() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: single test in this process, set before any thread reads them.
    unsafe {
        std::env::set_var("XDG_RUNTIME_DIR", dir.path());
        std::env::set_var("XDG_SESSION_TYPE", "x11");
        if std::env::var_os("XAUTHORITY").is_none() {
            std::env::set_var("XAUTHORITY", dir.path().join("none"));
        }
    }
    let runtime = binachicken_desktop::paths::runtime_dir();
    let config = Config {
        backend_origin: "https://example.com".into(),
        identity_path: dir.path().join("id"),
        helper_socket: runtime.join("helper.sock"),
        seat: "seat0".into(),
        relay_only: false,
        sync_socket: None,
        ssh_port: None,
    };
    binachicken_desktop::embedded::start(&config).expect("embedded start");
    let mut helper = Helper::connect(&config.helper_socket).expect("connect");
    let first = tokio::time::timeout(Duration::from_secs(5), helper.events.recv())
        .await
        .expect("ready in time");
    assert!(
        matches!(first, Some(HelperEvent::Ready)),
        "helper did not say Ready"
    );
    let mut display = None;
    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_millis(250), helper.events.recv()).await {
            Ok(Some(HelperEvent::DisplayChanged(info))) => {
                display = Some(info);
                break;
            }
            _ => {}
        }
    }
    let info = display.expect("helper reported the user's display");
    assert_eq!((info.width, info.height), (1920, 1080));
}
