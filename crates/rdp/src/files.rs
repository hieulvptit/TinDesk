//! File transfer over CLIPRDR. Local files are offered to the server from a descriptor list and
//! read on demand; remote files are only fetched when the user asks, into a fresh folder.
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

/// Entries (files and folders) offered in one copy.
pub const MAX_ENTRIES: usize = 5000;
/// Refuse remote copies bigger than this; the size comes from the (untrusted) server.
pub const MAX_DOWNLOAD_BYTES: u64 = 2 << 30;
const MAX_DEPTH: usize = 16;
/// Wire names are 260 UTF-16 units including the terminator.
const MAX_NAME: usize = 259;
const CHUNK: u32 = 128 * 1024;
const MAX_READ: u32 = 4 << 20;

#[derive(Debug, Clone)]
pub enum FileEvent {
    /// The remote copied files; they can be fetched with `Input::Download`.
    Offered {
        entries: usize,
        bytes: u64,
    },
    Progress {
        done: u64,
        total: u64,
    },
    /// Everything was saved under this folder.
    Done(PathBuf),
    Failed(String),
}

pub type FileSink = Arc<dyn Fn(FileEvent) + Send + Sync>;

/// What we offer to the server: descriptors plus, per index, the local file (`None` = folder).
#[derive(Default)]
pub struct Local {
    pub descriptors: Vec<FileDescriptor>,
    pub paths: Vec<Option<PathBuf>>,
}

fn filetime(meta: &fs::Metadata) -> Option<u64> {
    let secs = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((secs + 11_644_473_600) * 10_000_000)
}

/// Collects `roots` (files and folders, recursively). Symlinks are skipped. Anything the
/// crate would drop (empty or over-long names) is dropped here too, so indexes stay aligned.
pub fn collect_local(roots: &[PathBuf]) -> Local {
    let mut out = Local::default();
    for root in roots {
        walk(root, None, 0, &mut out);
    }
    out
}

fn walk(path: &Path, rel: Option<&str>, depth: usize, out: &mut Local) {
    if out.descriptors.len() >= MAX_ENTRIES || depth > MAX_DEPTH {
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return;
    };
    let wire = rel.map_or(name.len(), |r| r.len() + 1 + name.len());
    if name.is_empty() || wire > MAX_NAME || name.contains(['\\', '/']) {
        return;
    }
    let mut d = FileDescriptor::new(&name);
    if let Some(r) = rel {
        d = d.with_relative_path(r);
    }
    if let Some(t) = filetime(&meta) {
        d = d.with_last_write_time(t);
    }
    if meta.is_dir() {
        out.descriptors
            .push(d.with_attributes(ClipboardFileAttributes::DIRECTORY));
        out.paths.push(None);
        let child_rel = rel.map_or(name.clone(), |r| format!("{r}\\{name}"));
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for c in children {
            walk(&c, Some(&child_rel), depth + 1, out);
        }
    } else if meta.is_file() {
        out.descriptors.push(
            d.with_attributes(ClipboardFileAttributes::NORMAL)
                .with_file_size(meta.len()),
        );
        out.paths.push(Some(path.to_path_buf()));
    }
}

/// Answers a server request for one of the files we offered.
pub fn serve(
    paths: &[Option<PathBuf>],
    req: &FileContentsRequest,
) -> FileContentsResponse<'static> {
    let err = || FileContentsResponse::new_error(req.stream_id);
    let Some(Some(path)) = usize::try_from(req.index).ok().and_then(|i| paths.get(i)) else {
        return err();
    };
    let Ok(mut file) = fs::File::open(path) else {
        return err();
    };
    let Ok(meta) = file.metadata() else {
        return err();
    };
    if !meta.is_file() {
        return err();
    }
    if req.flags.contains(FileContentsFlags::SIZE) {
        return FileContentsResponse::new_size_response(req.stream_id, meta.len());
    }
    if !req.flags.contains(FileContentsFlags::RANGE) {
        return err();
    }
    let want = req.requested_size.min(MAX_READ) as usize;
    let mut buf = vec![0; want];
    if file.seek(SeekFrom::Start(req.position)).is_err() {
        return err();
    }
    let mut got = 0;
    while got < want {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(_) => return err(),
        }
    }
    buf.truncate(got);
    FileContentsResponse::new_data_response(req.stream_id, buf)
}

/// A name or path component from the server: reject anything that could leave the target folder.
fn safe_component(c: &str) -> bool {
    !c.is_empty()
        && c != "."
        && c != ".."
        && !c.contains(['/', '\\', ':', '\0'])
        && Path::new(c)
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
}

fn dest(root: &Path, d: &FileDescriptor) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    if let Some(rel) = d.relative_path.as_deref().filter(|r| !r.is_empty()) {
        for c in rel.split('\\') {
            if !safe_component(c) {
                return None;
            }
            p.push(c);
        }
    }
    safe_component(&d.name).then(|| {
        p.push(&d.name);
        p
    })
}

fn is_dir(d: &FileDescriptor) -> bool {
    d.attributes
        .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY))
}

/// Sum of sizes and entry count of an offered list.
pub fn summarize(files: &[FileDescriptor]) -> (usize, u64) {
    let bytes = files
        .iter()
        .filter(|d| !is_dir(d))
        .map(|d| d.file_size.unwrap_or(0))
        .fold(0u64, u64::saturating_add);
    (files.len(), bytes)
}

pub enum Step {
    Request(FileContentsRequest),
    Finished,
}

/// What the outstanding request asked for.
#[derive(Clone, Copy)]
enum Pending {
    Size,
    Range(u32),
}

/// Pulls a remote file list one range at a time into a new folder.
///
/// Like mstsc and FreeRDP, each file gets one stream id: a SIZE request opens it, then RANGE
/// requests reuse that id. Windows (rdpclip) opens the file's stream on SIZE and refuses RANGE
/// requests on a stream id it has never seen.
pub struct Download {
    root: PathBuf,
    files: Vec<FileDescriptor>,
    idx: usize,
    pos: u64,
    out: Option<fs::File>,
    stream: u32,
    sized: bool,
    pending: Option<(u32, Pending)>,
    done: u64,
    total: u64,
}

impl Download {
    /// Validates the list and creates the destination folder under `base`.
    pub fn new(base: &Path, files: Vec<FileDescriptor>) -> Result<Self, String> {
        let (entries, total) = summarize(&files);
        if entries == 0 {
            return Err("the remote clipboard has no files".into());
        }
        if entries > MAX_ENTRIES {
            return Err(format!("too many entries ({entries})"));
        }
        if total > MAX_DOWNLOAD_BYTES {
            return Err(format!("too large ({total} bytes)"));
        }
        fs::create_dir_all(base).map_err(|e| e.to_string())?;
        let stamp = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let root = (0..100)
            .map(|n| {
                base.join(format!(
                    "remote-files-{stamp}{}",
                    if n == 0 {
                        String::new()
                    } else {
                        format!("-{n}")
                    }
                ))
            })
            .find(|p| fs::create_dir(p).is_ok())
            .ok_or("could not create the destination folder")?;
        let dl = Self {
            root,
            files,
            idx: 0,
            pos: 0,
            out: None,
            stream: 0,
            sized: false,
            pending: None,
            done: 0,
            total,
        };
        for d in &dl.files {
            if dest(&dl.root, d).is_none() || (!is_dir(d) && d.file_size.is_none()) {
                let _ = fs::remove_dir_all(&dl.root);
                return Err("the server sent an unsafe or incomplete file list".into());
            }
        }
        Ok(dl)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn progress(&self) -> (u64, u64) {
        (self.done, self.total)
    }

    /// The next request to send, or `Finished`.
    pub fn next_step(&mut self) -> Result<Step, String> {
        loop {
            let Some(d) = self.files.get(self.idx) else {
                return Ok(Step::Finished);
            };
            let path = dest(&self.root, d).ok_or("unsafe path")?;
            let size = d.file_size.unwrap_or(0);
            if self.out.is_none() {
                if is_dir(d) {
                    fs::create_dir_all(&path).map_err(|e| e.to_string())?;
                    self.idx += 1;
                    continue;
                }
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let file = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| e.to_string())?;
                if size == 0 {
                    self.idx += 1;
                    continue;
                }
                self.out = Some(file);
                self.pos = 0;
                self.stream = self.stream.wrapping_add(1);
                self.sized = false;
            }
            let index = i32::try_from(self.idx).map_err(|_| "too many entries")?;
            if !self.sized {
                self.pending = Some((self.stream, Pending::Size));
                return Ok(Step::Request(FileContentsRequest {
                    stream_id: self.stream,
                    index,
                    flags: FileContentsFlags::SIZE,
                    position: 0,
                    requested_size: 8,
                    data_id: None,
                }));
            }
            let len = u32::try_from((size - self.pos).min(u64::from(CHUNK))).unwrap_or(CHUNK);
            self.pending = Some((self.stream, Pending::Range(len)));
            return Ok(Step::Request(FileContentsRequest {
                stream_id: self.stream,
                index,
                flags: FileContentsFlags::RANGE,
                position: self.pos,
                requested_size: len,
                data_id: None,
            }));
        }
    }

    /// Feeds the server's answer for `stream`. `None` data means the server refused.
    pub fn chunk(&mut self, stream: u32, data: Option<&[u8]>) -> Result<(), String> {
        let Some((want_stream, want)) = self.pending else {
            return Ok(());
        };
        if stream != want_stream {
            return Ok(());
        }
        self.pending = None;
        let want = match want {
            Pending::Size => {
                // Only opens the stream; the list's size stays authoritative (it was checked
                // against the limits). A refused SIZE still lets RANGE try.
                let reported = data
                    .and_then(|d| <[u8; 8]>::try_from(d).ok())
                    .map(u64::from_le_bytes);
                crate::log::log(format!(
                    "files: size answer for entry {}: {}",
                    self.idx,
                    match reported {
                        Some(n) => format!(
                            "{n} bytes (list says {})",
                            self.files[self.idx].file_size.unwrap_or(0)
                        ),
                        None => "refused".into(),
                    }
                ));
                self.sized = true;
                return Ok(());
            }
            Pending::Range(len) => len,
        };
        let Some(data) = data else {
            crate::log::log(format!(
                "files: range refused for entry {} at {}",
                self.idx, self.pos
            ));
            return Err("the remote refused to send a file".into());
        };
        if data.is_empty() || data.len() > want as usize {
            return Err("the remote sent an unexpected amount of data".into());
        }
        let out = self.out.as_mut().ok_or("no open file")?;
        out.write_all(data).map_err(|e| e.to_string())?;
        self.pos += data.len() as u64;
        self.done += data.len() as u64;
        let size = self.files[self.idx].file_size.unwrap_or(0);
        if self.pos >= size {
            self.out = None;
            self.idx += 1;
        }
        Ok(())
    }

    /// Removes what was written so far after a failure.
    pub fn discard(self) {
        drop(self.out);
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("bc-rdp-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn collects_files_and_folders_with_relative_paths() {
        let t = tmp("collect");
        fs::create_dir_all(t.join("d/sub")).unwrap();
        fs::write(t.join("d/a.txt"), b"hello").unwrap();
        fs::write(t.join("d/sub/b.txt"), b"x").unwrap();
        fs::write(t.join("top.txt"), b"abc").unwrap();
        let l = collect_local(&[t.join("d"), t.join("top.txt")]);
        let names: Vec<_> = l
            .descriptors
            .iter()
            .map(|d| (d.relative_path.clone().unwrap_or_default(), d.name.clone()))
            .collect();
        assert_eq!(
            names,
            vec![
                ("".into(), "d".into()),
                ("d".into(), "a.txt".into()),
                ("d".into(), "sub".into()),
                ("d\\sub".into(), "b.txt".into()),
                ("".into(), "top.txt".into()),
            ]
        );
        assert_eq!(l.paths.len(), l.descriptors.len());
        assert!(l.paths[0].is_none() && l.paths[1].is_some());
        let _ = fs::remove_dir_all(t);
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_not_offered() {
        let t = tmp("symlink");
        fs::write(t.join("real"), b"x").unwrap();
        std::os::unix::fs::symlink(t.join("real"), t.join("link")).unwrap();
        let l = collect_local(&[t.join("link")]);
        assert!(l.descriptors.is_empty());
        let _ = fs::remove_dir_all(t);
    }

    #[test]
    fn serves_size_and_ranges_and_refuses_the_rest() {
        let t = tmp("serve");
        fs::write(t.join("f"), b"0123456789").unwrap();
        let paths = vec![Some(t.join("f")), None];
        let req = |index, flags, position, requested_size| FileContentsRequest {
            stream_id: 7,
            index,
            flags,
            position,
            requested_size,
            data_id: None,
        };
        let size = serve(&paths, &req(0, FileContentsFlags::SIZE, 0, 8));
        assert_eq!(size.data_as_size().unwrap(), 10);
        let part = serve(&paths, &req(0, FileContentsFlags::RANGE, 2, 4));
        assert_eq!(part.data(), b"2345");
        let tail = serve(&paths, &req(0, FileContentsFlags::RANGE, 8, 100));
        assert_eq!(tail.data(), b"89");
        assert!(serve(&paths, &req(1, FileContentsFlags::RANGE, 0, 1)).is_error());
        assert!(serve(&paths, &req(9, FileContentsFlags::RANGE, 0, 1)).is_error());
        assert!(serve(&paths, &req(-1, FileContentsFlags::RANGE, 0, 1)).is_error());
        let _ = fs::remove_dir_all(t);
    }

    fn remote(name: &str, rel: Option<&str>, size: u64) -> FileDescriptor {
        let mut d = FileDescriptor::new(name)
            .with_attributes(ClipboardFileAttributes::NORMAL)
            .with_file_size(size);
        if let Some(r) = rel {
            d = d.with_relative_path(r);
        }
        d
    }

    #[test]
    fn rejects_path_traversal_from_the_server() {
        let t = tmp("unsafe");
        for bad in [
            remote("..", None, 1),
            remote("a", Some("..\\x"), 1),
            remote("c:evil", None, 1),
            remote("a/b", None, 1),
            remote("a", Some("x\\\\y"), 1),
        ] {
            assert!(Download::new(&t, vec![bad]).is_err());
        }
        // Nothing was left behind by the rejected lists.
        assert_eq!(fs::read_dir(&t).unwrap().count(), 0);
        let _ = fs::remove_dir_all(t);
    }

    #[test]
    fn rejects_oversized_lists() {
        let t = tmp("big");
        assert!(Download::new(&t, vec![remote("a", None, MAX_DOWNLOAD_BYTES + 1)]).is_err());
        assert!(Download::new(&t, vec![]).is_err());
        let _ = fs::remove_dir_all(t);
    }

    #[test]
    fn downloads_in_chunks_and_never_overwrites() {
        let t = tmp("download");
        let size = u64::from(CHUNK) + 10;
        let mut dir = FileDescriptor::new("d").with_attributes(ClipboardFileAttributes::DIRECTORY);
        dir = dir.with_file_size(0);
        let mut dl = Download::new(
            &t,
            vec![
                dir,
                remote("big.bin", Some("d"), size),
                remote("empty", Some("d"), 0),
            ],
        )
        .unwrap();
        let mut got = 0u64;
        let mut sizes = vec![];
        loop {
            match dl.next_step().unwrap() {
                Step::Finished => break,
                Step::Request(r) if r.flags.contains(FileContentsFlags::SIZE) => {
                    assert_eq!(r.requested_size, 8);
                    sizes.push(r.stream_id);
                    dl.chunk(r.stream_id, Some(&size.to_le_bytes())).unwrap();
                }
                Step::Request(r) => {
                    // RANGE requests reuse the stream id the SIZE request opened.
                    assert_eq!(Some(&r.stream_id), sizes.last());
                    assert_eq!(r.position, got);
                    // A stale answer for another stream is ignored.
                    dl.chunk(r.stream_id + 100, Some(b"junk")).unwrap();
                    let data = vec![7u8; r.requested_size as usize];
                    dl.chunk(r.stream_id, Some(&data)).unwrap();
                    got += u64::from(r.requested_size);
                }
            }
        }
        assert_eq!(got, size);
        assert_eq!(sizes.len(), 1, "one SIZE per non-empty file");
        assert_eq!(dl.progress(), (size, size));
        assert_eq!(
            fs::metadata(dl.root().join("d/big.bin")).unwrap().len(),
            size
        );
        assert_eq!(fs::metadata(dl.root().join("d/empty")).unwrap().len(), 0);
        let _ = fs::remove_dir_all(t);
    }

    #[test]
    fn failures_and_oversized_answers_abort() {
        let t = tmp("fail");
        // A refused SIZE does not abort; the RANGE that follows decides.
        let range = |dl: &mut Download| {
            let Step::Request(r) = dl.next_step().unwrap() else {
                panic!("expected a request")
            };
            assert!(r.flags.contains(FileContentsFlags::SIZE));
            dl.chunk(r.stream_id, None).unwrap();
            let Step::Request(r) = dl.next_step().unwrap() else {
                panic!("expected a request")
            };
            assert!(r.flags.contains(FileContentsFlags::RANGE));
            r
        };
        let mut dl = Download::new(&t, vec![remote("a", None, 10)]).unwrap();
        let r = range(&mut dl);
        assert!(dl.chunk(r.stream_id, Some(&[0; 11])).is_err());
        let mut dl2 = Download::new(&t, vec![remote("a", None, 10)]).unwrap();
        let r = range(&mut dl2);
        assert!(dl2.chunk(r.stream_id, None).is_err());
        let root = dl2.root().to_path_buf();
        dl2.discard();
        assert!(!root.exists());
        let _ = fs::remove_dir_all(t);
    }
}
