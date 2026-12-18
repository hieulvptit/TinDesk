use binachicken_client::app::{ClientApp, Config};
fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Both ring and aws-lc-rs are linked; without a default every TLS client (sign-in, relay) panics.
    let _ = rustls::crypto::ring::default_provider().install_default();
    binachicken_client::open_files::install();
    let mut backend = std::env::var("BINACHICKEN_BACKEND")
        .unwrap_or_else(|_| "https://amio.vnoffice.io.vn".into());
    let mut relay = false;
    let mut rdp_file = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--backend" => backend = args.next().ok_or("--backend requires an HTTPS origin")?,
            "--relay-only" => relay = true,
            "--help" => {
                println!(
                    "binachicken-client [--backend HTTPS_ORIGIN] [--relay-only] [FILE.rdp]\nBINACHICKEN_BACKEND supplies the default origin. Credentials use macOS Keychain."
                );
                return Ok(());
            }
            path if !path.starts_with('-') => rdp_file = Some(path.into()),
            _ => return Err("unknown argument; use --help".into()),
        }
    }
    #[cfg(target_os = "macos")]
    binachicken_client::media_runtime::initialize_bundled()?;
    let mut config = Config::new(&backend)?;
    config.relay_only = relay;
    let options = eframe::NativeOptions {
        clipboard_shortcuts: false,
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("BinaChicken")
            .with_inner_size([1100., 760.]),
        ..Default::default()
    };
    eframe::run_native(
        "BinaChicken",
        options,
        Box::new(move |_| {
            let mut app = ClientApp::new(config);
            if let Some(path) = rdp_file {
                app.open_rdp_file(path);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string().into())
}
