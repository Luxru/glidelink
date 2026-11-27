use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Cursor, Read, Write};
use std::path::PathBuf;
use tempfile::TempDir;

pub const MAX_BYTES: u64 = 1_000_000_000;
pub const MAX_META: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
const MAX_IMAGE: u64 = 128 * 1024 * 1024;
const MAX_TEXT: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Content {
    Text(String),
    Image {
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
    Files(Vec<PathBuf>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Entry {
    pub path: String,
    pub size: u64,
    pub directory: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) enum Kind {
    Text,
    Image {
        width: usize,
        height: usize,
    },
    Files {
        roots: Vec<String>,
        entries: Vec<Entry>,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Manifest {
    pub kind: Kind,
    pub size: u64,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

// Accept the common Windows/macOS filename subset. Reject rather than silently
// rename colliding or unrepresentable files, including Windows device names.
fn safe_component(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !(stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        && name.len() <= 240
}

fn safe_path(path: &str) -> bool {
    path.len() <= 4096 && path.split('/').count() <= 64 && path.split('/').all(safe_component)
}

impl Manifest {
    pub fn validate(&self) -> io::Result<()> {
        if self.size > MAX_BYTES {
            return Err(invalid("clipboard batch exceeds 1 GB"));
        }
        match &self.kind {
            Kind::Text if self.size > MAX_TEXT => return Err(invalid("text exceeds 16 MiB")),
            Kind::Image { width, height } => {
                let size = width.checked_mul(*height).and_then(|n| n.checked_mul(4));
                if *width == 0
                    || *height == 0
                    || size.map(|n| n as u64) != Some(self.size)
                    || self.size > MAX_IMAGE
                {
                    return Err(invalid("invalid image dimensions or image exceeds 128 MiB"));
                }
            }
            Kind::Files { roots, entries } => {
                if roots.is_empty() || entries.len() > MAX_ENTRIES {
                    return Err(invalid("invalid file count"));
                }
                let mut names = HashSet::new();
                let mut directories = HashSet::new();
                let mut root_names = HashSet::new();
                for root in roots {
                    if !safe_component(root) || !root_names.insert(root.to_lowercase()) {
                        return Err(invalid("duplicate or unsupported file name"));
                    }
                }
                let mut total = 0u64;
                for entry in entries {
                    if !safe_path(&entry.path) || !names.insert(entry.path.to_lowercase()) {
                        return Err(invalid("unsafe or duplicate file path"));
                    }
                    if let Some((parent, _)) = entry.path.rsplit_once('/') {
                        if !directories.contains(parent) {
                            return Err(invalid("missing parent directory"));
                        }
                    } else if !roots.contains(&entry.path) {
                        return Err(invalid("undeclared file root"));
                    }
                    if entry.directory {
                        if entry.size != 0 {
                            return Err(invalid("directory with data"));
                        }
                        directories.insert(entry.path.clone());
                    } else {
                        total = total
                            .checked_add(entry.size)
                            .ok_or_else(|| invalid("file size overflow"))?;
                    }
                }
                if total != self.size
                    || roots
                        .iter()
                        .any(|root| !names.contains(&root.to_lowercase()))
                {
                    return Err(invalid("inconsistent file manifest"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) struct Prepared {
    pub manifest: Manifest,
    pub metadata: Vec<u8>,
    pub source: Box<dyn Read + Send>,
}

struct FilesReader {
    files: VecDeque<(PathBuf, u64)>,
    current: Option<io::Take<File>>,
}

impl Read for FilesReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(file) = &mut self.current {
                let n = file.read(out)?;
                if n != 0 {
                    return Ok(n);
                }
                if file.limit() != 0 {
                    return Err(invalid("source file changed during transfer"));
                }
                self.current = None;
            }
            let Some((path, size)) = self.files.pop_front() else {
                return Ok(0);
            };
            let metadata = fs::symlink_metadata(&path)?;
            if !metadata.is_file() || metadata.len() != size {
                return Err(invalid("source file changed during transfer"));
            }
            self.current = Some(File::open(path)?.take(size));
        }
    }
}

pub(super) fn prepare(content: Content, cancelled: impl Fn() -> bool) -> io::Result<Prepared> {
    let (manifest, source): (_, Box<dyn Read + Send>) = match content {
        Content::Text(text) => (
            Manifest {
                size: text.len() as u64,
                kind: Kind::Text,
            },
            Box::new(Cursor::new(text.into_bytes())),
        ),
        Content::Image {
            width,
            height,
            rgba,
        } => (
            Manifest {
                size: rgba.len() as u64,
                kind: Kind::Image { width, height },
            },
            Box::new(Cursor::new(rgba)),
        ),
        Content::Files(paths) => {
            let mut roots = Vec::new();
            let mut entries = Vec::new();
            let mut files = VecDeque::new();
            let mut stack = Vec::new();
            for path in paths.into_iter().rev() {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| invalid("unsupported file name"))?
                    .to_string();
                roots.insert(0, name.clone());
                stack.push((path, name));
            }
            let mut size = 0u64;
            while let Some((path, relative)) = stack.pop() {
                if cancelled() {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                if entries.len() >= MAX_ENTRIES || !safe_path(&relative) {
                    return Err(invalid("too many files or unsupported file name"));
                }
                let metadata = fs::symlink_metadata(&path)?;
                if metadata.is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
                    return Err(invalid(
                        "symbolic links and special files are not supported",
                    ));
                }
                let directory = metadata.is_dir();
                let length = if directory { 0 } else { metadata.len() };
                size = size
                    .checked_add(length)
                    .filter(|n| *n <= MAX_BYTES)
                    .ok_or_else(|| invalid("clipboard batch exceeds 1 GB"))?;
                entries.push(Entry {
                    path: relative.clone(),
                    size: length,
                    directory,
                });
                if directory {
                    let mut children = Vec::new();
                    for child in fs::read_dir(&path)? {
                        if entries.len() + stack.len() + children.len() >= MAX_ENTRIES {
                            return Err(invalid("too many files"));
                        }
                        children.push(child?);
                    }
                    children.sort_by_key(|entry| entry.file_name());
                    for child in children.into_iter().rev() {
                        let name = child
                            .file_name()
                            .into_string()
                            .map_err(|_| invalid("unsupported file name"))?;
                        stack.push((child.path(), format!("{relative}/{name}")));
                    }
                } else {
                    files.push_back((path, length));
                }
            }
            (
                Manifest {
                    kind: Kind::Files { roots, entries },
                    size,
                },
                Box::new(FilesReader {
                    files,
                    current: None,
                }),
            )
        }
    };
    manifest.validate()?;
    let metadata = serde_json::to_vec(&manifest)?;
    if metadata.len() > MAX_META {
        return Err(invalid("file manifest is too large"));
    }
    Ok(Prepared {
        manifest,
        metadata,
        source,
    })
}

pub(super) struct Sink {
    manifest: Manifest,
    bytes: Vec<u8>,
    directory: Option<TempDir>,
    file: Option<(File, u64)>,
    files: VecDeque<(PathBuf, u64)>,
    received: u64,
}

impl Sink {
    pub fn new(manifest: Manifest) -> io::Result<Self> {
        manifest.validate()?;
        let mut directory = None;
        let mut files = VecDeque::new();
        if let Kind::Files { entries, .. } = &manifest.kind {
            let temp = tempfile::Builder::new()
                .prefix("rx-switch-clipboard-")
                .tempdir()?;
            for entry in entries {
                let path = temp.path().join(&entry.path);
                if entry.directory {
                    fs::create_dir(&path)?;
                } else {
                    // The fresh private directory has no symlinks; all paths
                    // and their ordered parents were validated before creation.
                    File::options().write(true).create_new(true).open(&path)?;
                    files.push_back((path, entry.size));
                }
            }
            directory = Some(temp);
        }
        Ok(Self {
            manifest,
            bytes: Vec::new(),
            directory,
            file: None,
            files,
            received: 0,
        })
    }

    pub fn write(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        if self.received + bytes.len() as u64 > self.manifest.size {
            return Err(invalid("excess clipboard data"));
        }
        self.received += bytes.len() as u64;
        if self.directory.is_none() {
            self.bytes.extend_from_slice(bytes);
            return Ok(());
        }
        while !bytes.is_empty() {
            if self.file.is_none() {
                let (path, size) = self
                    .files
                    .pop_front()
                    .ok_or_else(|| invalid("excess file data"))?;
                self.file = Some((File::options().write(true).open(path)?, size));
            }
            let (file, remaining) = self.file.as_mut().unwrap();
            let length = bytes.len().min(*remaining as usize);
            file.write_all(&bytes[..length])?;
            *remaining -= length as u64;
            bytes = &bytes[length..];
            if *remaining == 0 {
                self.file = None;
            }
        }
        Ok(())
    }

    pub fn finish(self) -> io::Result<(Content, Option<TempDir>)> {
        if self.received != self.manifest.size {
            return Err(invalid("incomplete clipboard transfer"));
        }
        let content = match self.manifest.kind {
            Kind::Text => Content::Text(
                String::from_utf8(self.bytes).map_err(|_| invalid("invalid clipboard UTF-8"))?,
            ),
            Kind::Image { width, height } => Content::Image {
                width,
                height,
                rgba: self.bytes,
            },
            Kind::Files { roots, .. } => Content::Files(
                roots
                    .iter()
                    .map(|root| self.directory.as_ref().unwrap().path().join(root))
                    .collect(),
            ),
        };
        Ok((content, self.directory))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfers_nested_files_empty_directories_and_unicode() {
        let source = tempfile::tempdir().unwrap();
        let root = source.path().join("中文目录");
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("a.txt"), "你好\nclipboard").unwrap();
        fs::write(source.path().join("zero"), []).unwrap();
        let mut prepared = prepare(
            Content::Files(vec![root, source.path().join("zero")]),
            || false,
        )
        .unwrap();
        let mut sink = Sink::new(prepared.manifest).unwrap();
        let mut chunk = [0; 3];
        loop {
            let n = prepared.source.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            sink.write(&chunk[..n]).unwrap();
        }
        let (Content::Files(paths), cache) = sink.finish().unwrap() else {
            panic!()
        };
        assert_eq!(
            fs::read_to_string(paths[0].join("a.txt")).unwrap(),
            "你好\nclipboard"
        );
        assert!(paths[0].join("empty").is_dir());
        assert_eq!(fs::metadata(&paths[1]).unwrap().len(), 0);
        let path = cache.as_ref().unwrap().path().to_path_buf();
        drop(cache);
        assert!(!path.exists());
    }

    #[test]
    fn rejects_traversal_collisions_oversize_and_incomplete_transfers() {
        for path in [
            "../escape",
            "/absolute",
            "C:/escape",
            "a/../../escape",
            "NUL.txt",
            "a\\escape",
        ] {
            let manifest = Manifest {
                size: 0,
                kind: Kind::Files {
                    roots: vec![path.into()],
                    entries: vec![Entry {
                        path: path.into(),
                        size: 0,
                        directory: false,
                    }],
                },
            };
            assert!(Sink::new(manifest).is_err(), "{path}");
        }
        let manifest = Manifest {
            size: 0,
            kind: Kind::Files {
                roots: vec!["a".into(), "A".into()],
                entries: vec![],
            },
        };
        assert!(Sink::new(manifest).is_err());
        let manifest = Manifest {
            size: MAX_BYTES + 1,
            kind: Kind::Text,
        };
        assert!(Sink::new(manifest).is_err());
        let sink = Sink::new(Manifest {
            size: 3,
            kind: Kind::Text,
        })
        .unwrap();
        assert!(sink.finish().is_err());
    }

    #[test]
    fn validates_image_dimensions_and_utf8() {
        assert!(Sink::new(Manifest {
            kind: Kind::Image {
                width: usize::MAX,
                height: 2
            },
            size: 8
        })
        .is_err());
        let mut sink = Sink::new(Manifest {
            kind: Kind::Text,
            size: 1,
        })
        .unwrap();
        sink.write(&[0xff]).unwrap();
        assert!(sink.finish().is_err());
    }
}
