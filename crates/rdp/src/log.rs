//! Connection log at `~/Library/Logs/BinaChicken/rdp.log` (`$HOME/.binachicken/rdp.log` elsewhere).
//! Only stages, timings and error text go here: never usernames, tokens, passwords or clipboard data.
use std::{io::Write, path::PathBuf, time::SystemTime};

const MAX_BYTES: u64 = 1 << 20;

fn path() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Logs/BinaChicken/rdp.log")
    } else {
        home.join(".binachicken/rdp.log")
    })
}

pub fn log(line: impl AsRef<str>) {
    // Unit tests must not write into the user's real log.
    if cfg!(test) {
        return;
    }
    let Some(path) = path() else { return };
    let _ = write(&path, line.as_ref());
}

fn write(path: &std::path::Path, line: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or(path))?;
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // Keep one entry per line even if the message contains newlines.
    writeln!(f, "{secs} {}", line.replace('\n', " | "))
}

#[cfg(test)]
mod tests {
    #[test]
    fn appends_single_lines_and_rotates() {
        let dir = std::env::temp_dir().join(format!("bc-rdp-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("x.log");
        super::write(&p, "a\nb").unwrap();
        super::write(&p, "c").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().unwrap().ends_with("a | b"));
        std::fs::write(&p, vec![b'x'; (super::MAX_BYTES + 1) as usize]).unwrap();
        super::write(&p, "new").unwrap();
        assert!(p.with_extension("log.1").exists());
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
