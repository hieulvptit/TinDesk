//! Parser for the subset of `.rdp` files this client understands. Everything else is ignored.
use crate::Error;
use std::fmt;

/// Upper bound on what we read; real files are about 1 KiB.
pub const MAX_FILE_BYTES: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct RdpFile {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub domain: Option<String>,
    /// PAM jump hosts put the real target here; it must reach the server in ClientInfo.
    pub alternate_shell: Option<String>,
    pub shell_working_directory: Option<String>,
    pub width: u16,
    pub height: u16,
    /// `authentication level`: 0 connect anyway, 1 refuse, 2 warn, 3 (not enforced here).
    pub authentication_level: u8,
    pub redirect_clipboard: bool,
    pub prompt_for_credentials: bool,
}

// The username and alternate shell are single-use PAM tokens: never print them.
impl fmt::Debug for RdpFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RdpFile")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username.as_ref().map(|_| "<redacted>"))
            .field(
                "alternate_shell",
                &self.alternate_shell.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

impl RdpFile {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err(Error::RdpFile("file too large".into()));
        }
        let text = decode(bytes);
        let mut file = Self {
            host: String::new(),
            port: 3389,
            username: None,
            domain: None,
            alternate_shell: None,
            shell_working_directory: None,
            width: 1280,
            height: 800,
            authentication_level: 2,
            redirect_clipboard: true,
            prompt_for_credentials: false,
        };
        let mut address = None;
        for line in text.lines() {
            let mut parts = line.trim_start_matches('\u{feff}').splitn(3, ':');
            let (Some(key), Some(kind), Some(value)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let value = value.trim_end_matches('\r');
            let number = || value.trim().parse::<u32>().ok();
            match (key.trim().to_ascii_lowercase().as_str(), kind.trim()) {
                ("full address", "s") => address = Some(value.trim().to_owned()),
                ("server port", "i") => {
                    if let Some(p) = number().and_then(|n| u16::try_from(n).ok()) {
                        file.port = p;
                    }
                }
                ("username", "s") => file.username = non_empty(value),
                ("domain", "s") => file.domain = non_empty(value),
                ("alternate shell", "s") => file.alternate_shell = non_empty(value),
                ("shell working directory", "s") => file.shell_working_directory = non_empty(value),
                ("desktopwidth", "i") => file.width = number().map_or(file.width, clamp_dim),
                ("desktopheight", "i") => file.height = number().map_or(file.height, clamp_dim),
                ("authentication level", "i") => {
                    file.authentication_level = number().unwrap_or(2).min(255) as u8
                }
                ("redirectclipboard", "i") => file.redirect_clipboard = number() == Some(1),
                ("prompt for credentials", "i") => {
                    file.prompt_for_credentials = number() == Some(1)
                }
                _ => {}
            }
        }
        let address = address.ok_or_else(|| Error::RdpFile("missing full address".into()))?;
        let (host, port) = split_address(&address, file.port)?;
        file.host = host;
        file.port = port;
        Ok(file)
    }
}

fn non_empty(value: &str) -> Option<String> {
    let v = value.trim();
    (!v.is_empty()).then(|| v.to_owned())
}

fn clamp_dim(n: u32) -> u16 {
    n.clamp(200, 8192) as u16
}

/// `.rdp` files from Windows are often UTF-16LE with a BOM.
fn decode(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Accepts `host`, `host:port`, `[v6]` and `[v6]:port`.
pub fn split_address(address: &str, default_port: u16) -> Result<(String, u16), Error> {
    let bad = || Error::RdpFile("invalid address".into());
    let (host, port) = if let Some(rest) = address.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(bad)?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad())?,
            None if tail.is_empty() => default_port,
            None => return Err(bad()),
        };
        (host, port)
    } else if let Some((host, port)) = address.rsplit_once(':') {
        if host.contains(':') {
            (address, default_port) // bare IPv6
        } else {
            (host, port.parse().map_err(|_| bad())?)
        }
    } else {
        (address, default_port)
    };
    if host.is_empty() || port == 0 || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad());
    }
    Ok((host.to_owned(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "screen mode id:i:1\r\ndesktopwidth:i:1024\r\ndesktopheight:i:768\r\n\
redirectclipboard:i:1\r\nauthentication level:i:2\r\nprompt for credentials:i:0\r\n\
alternate shell:s:target-token\r\ngatewayhostname:s:\r\nfull address:s:pam.example.local:4489\r\n\
username:s:tok\r\n";

    #[test]
    fn parses_pam_file() {
        let f = RdpFile::parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!((f.host.as_str(), f.port), ("pam.example.local", 4489));
        assert_eq!((f.width, f.height), (1024, 768));
        assert_eq!(f.alternate_shell.as_deref(), Some("target-token"));
        assert_eq!(f.username.as_deref(), Some("tok"));
        assert!(f.redirect_clipboard && !f.prompt_for_credentials);
    }

    #[test]
    fn defaults_port_and_handles_ipv6() {
        assert_eq!(split_address("host", 3389).unwrap(), ("host".into(), 3389));
        assert_eq!(
            split_address("[::1]:3390", 3389).unwrap(),
            ("::1".into(), 3390)
        );
        assert_eq!(
            split_address("fe80::1", 3389).unwrap(),
            ("fe80::1".into(), 3389)
        );
        assert!(split_address("host:0", 3389).is_err());
        assert!(split_address("host:x", 3389).is_err());
        assert!(split_address(":3389", 3389).is_err());
    }

    #[test]
    fn rejects_missing_address_and_oversize() {
        assert!(RdpFile::parse(b"username:s:a\r\n").is_err());
        assert!(RdpFile::parse(&vec![b'a'; MAX_FILE_BYTES + 1]).is_err());
    }

    #[test]
    fn reads_utf16_with_bom() {
        let mut bytes = vec![0xff, 0xfe];
        for u in "full address:s:h:1\r\n".encode_utf16() {
            bytes.extend(u.to_le_bytes());
        }
        assert_eq!(RdpFile::parse(&bytes).unwrap().port, 1);
    }

    #[test]
    fn debug_hides_tokens() {
        let f = RdpFile::parse(SAMPLE.as_bytes()).unwrap();
        let s = format!("{f:?}");
        assert!(!s.contains("tok") && !s.contains("target-token"));
    }

    #[test]
    fn clamps_bad_dimensions() {
        let f = RdpFile::parse(b"full address:s:h\r\ndesktopwidth:i:99999999\r\n").unwrap();
        assert_eq!(f.width, 8192);
    }
}
