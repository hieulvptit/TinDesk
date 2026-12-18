# Direct RDP

The macOS client can open Windows hosts over RDP without signing in to BinaChicken.

## Ways to connect
- **Form**: sign-in screen → "Remote Desktop (RDP)" (or "RDP" on the devices screen): host, port, username, domain, password.
- **`.rdp` file**: double-click in Finder, drop it on the window, or `binachicken-client FILE.rdp`.
  The file is **deleted once it is read** (PAM files carry one-time tokens). Only plain files with an
  `.rdp` extension are removed; symlinks and anything else are left alone.

## `.rdp` keys used
`full address`, `server port`, `username`, `domain`, `alternate shell` (the PAM/CyberArk target, sent to the
server as-is), `shell working directory`, `desktopwidth/height`. Everything else is ignored. UTF-8 and UTF-16 files work.

## Clipboard
Text is shared both ways (CLIPRDR, up to 1 MiB). The Mac pasteboard is polled every 250 ms; items marked
secret by password managers are never sent, and what was already on the pasteboard at connect time stays local.
The toolbar "Clipboard" checkbox pauses sharing; a `.rdp` with `redirectclipboard:i:0` disables the channel.

## Security
- Passwords and the PAM token/alternate shell are never logged or shown in `Debug` output.
- A certificate the system does not trust (internal PAM CA) opens a prompt with its SHA-256 fingerprint.
  "Trust and connect" stores `host:port fingerprint` in
  `~/Library/Application Support/BinaChicken/rdp-trusted`; a different certificate prompts again.
- NLA/CredSSP with NTLM. Kerberos is not supported.

## File transfer
Uses the same clipboard channel, no drive redirection.
- **Mac → remote**: copy files or folders in Finder (Cmd+C), then paste in Explorer on the remote.
  Content is read on demand; symlinks are skipped; up to 5000 entries.
- **Remote → Mac**: copy files in Explorer. The toolbar shows "Receive N item(s)"; clicking it saves
  them into a new `~/Downloads/remote-files-<time>` folder (never overwrites; limit 2 GiB). Nothing is
  written without that click, and path components from the server (`..`, `:`, separators) are rejected.
- Pausing the "Clipboard" checkbox also pauses file transfer.

## Not yet
Window resize, server redirection, audio. (Reactivation is handled: the session continues after the
server re-sends its capabilities.) File transfer is untested against a real Windows server.

## Probe
`RDP_PASSWORD=… cargo run -p binachicken-rdp --example probe -- FILE.rdp|HOST[:PORT] [USER]`
connects, prints how far it got and exits (it does not delete the file and auto-accepts the certificate).
