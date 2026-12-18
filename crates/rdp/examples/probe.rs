//! `cargo run -p binachicken-rdp --example probe -- FILE.rdp|HOST[:PORT] [USER]` (password in RDP_PASSWORD).
//! Connects, prints how far it got, waits for the first frame, then exits. Never prints secrets.
use binachicken_rdp::{ConnectParams, RdpFile, Secret, connect, rdpfile::split_address};
use std::{sync::Arc, time::Duration};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let target = args.next().expect("FILE.rdp or HOST[:PORT]");
    let (host, port, user, shell, size) = if target.ends_with(".rdp") {
        let f = RdpFile::parse(&std::fs::read(&target).unwrap()).unwrap();
        (
            f.host,
            f.port,
            f.username.unwrap_or_default(),
            f.alternate_shell,
            (f.width, f.height),
        )
    } else {
        let (h, p) = split_address(&target, 3389).unwrap();
        (h, p, args.next().unwrap_or_default(), None, (1280, 800))
    };
    println!("connecting to {host}:{port}");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (ftx, end_tx) = (tx.clone(), tx.clone());
    let params = ConnectParams {
        host,
        port,
        username: user,
        password: Secret(std::env::var("RDP_PASSWORD").unwrap_or_default()),
        domain: None,
        alternate_shell: shell,
        work_dir: None,
        width: size.0,
        height: size.1,
        trusted: vec![],
        clipboard: None,
        files: None,
        decide: Arc::new(|p| {
            println!(
                "certificate not trusted ({}): sha256={} -> accepting for probe",
                p.reason, p.fingerprint
            );
            true
        }),
    };
    let session = match connect(
        params,
        move |f| {
            let _ = ftx.send(format!("frame {}x{}", f.width, f.height));
        },
        move |r| {
            let _ = end_tx.send(format!("ended: {r}"));
        },
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            println!("FAILED: {e}");
            return;
        }
    };
    println!("connected");
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
        println!("{m}");
        if m.starts_with("frame") || m.starts_with("ended") {
            break;
        }
    }
    drop(session);
}
