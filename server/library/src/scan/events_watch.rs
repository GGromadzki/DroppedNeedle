//! Event-driven change watching: inotify watches over a root's folders.
//!
//! The folder watcher in [`super::watcher`] polls the tree and keeps
//! digests. This module adds what the kernel offers for free: one watch
//! per folder, added from the folder list already on record, and the
//! relative folders that changed since the last read. It never reads
//! files and keeps no digest; the poller stays the source of truth for
//! what a folder holds, this only says which folders to re-read. A root
//! whose watches cannot be kept (watch limit, overflow, a filesystem
//! that reports nothing) falls back to the poller.
//!
//! Watches are directory watches, added recursively from the known tree
//! and on every folder the kernel reports created or moved in. A folder
//! deleted or moved out loses its watches with everything below it.

#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

/// What a watch reports: structural changes, metadata, and finished
/// writes (a tagger saving a file). Plain `IN_MODIFY` is left out: a copy
/// fires it constantly and `IN_CLOSE_WRITE` already marks the end.
const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE;

/// Folders that changed since the last read, plus whether the kernel
/// dropped events (the queue overflowed), in which case the caller must
/// treat the whole root as changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changed {
    pub folders: Vec<String>,
    pub overflow: bool,
}

impl Changed {
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty() && !self.overflow
    }
}

/// The watches of one root: the inotify queue and the folders held.
#[derive(Debug)]
pub struct EventsWatch {
    fd: OwnedFd,
    root: PathBuf,
    /// Relative folder path (`""` for the root itself) to its watch.
    folders: HashMap<PathBuf, i32>,
    /// Watch to the folder it was added for.
    watches: HashMap<i32, PathBuf>,
}

impl EventsWatch {
    /// Add a watch for the root and every `folders` entry (relative paths)
    /// that is a real folder. Unreachable folders are skipped: the poller
    /// still sees them.
    pub fn open<'a>(
        root: &Path,
        folders: impl IntoIterator<Item = &'a Path>,
    ) -> io::Result<Self> {
        // SAFETY: inotify_init1 takes flags only; the fd is owned from here.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a fresh fd owned by nobody else.
        let mut watch = Self {
            fd: unsafe { OwnedFd::from_raw_fd(raw) },
            root: root.to_owned(),
            folders: HashMap::new(),
            watches: HashMap::new(),
        };
        watch.add(Path::new(""));
        for folder in folders {
            watch.add(folder);
        }
        Ok(watch)
    }

    /// The inotify fd, to wait on it together with other work.
    pub fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }

    /// Folders currently watched.
    pub fn len(&self) -> usize {
        self.folders.len()
    }

    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }

    /// A folder found new is watched together with what it already holds:
    /// a folder moved in carries its tree, and the kernel queues no events
    /// for folders that had no watch when they were made.
    fn add(&mut self, relative: &Path) {
        if self.folders.contains_key(relative) {
            return;
        }
        let path = self.root.join(relative);
        let Ok(folder) = std::fs::symlink_metadata(&path) else {
            return;
        };
        if !folder.is_dir() {
            return;
        }
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
            return;
        };
        // SAFETY: c is a valid NUL-terminated path and fd is open.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), MASK) };
        if wd < 0 {
            return;
        }
        self.folders.insert(relative.to_owned(), wd);
        self.watches.insert(wd, relative.to_owned());
        let Ok(entries) = std::fs::read_dir(&path) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            // Never follows a link: a linked folder is not walked either.
            if file_type.is_dir() {
                self.add(&relative.join(entry.file_name()));
            }
        }
    }

    fn drop_below(&mut self, relative: &Path) {
        let gone: Vec<PathBuf> = self
            .folders
            .keys()
            .filter(|folder| folder.starts_with(relative))
            .cloned()
            .collect();
        for folder in gone {
            if let Some(wd) = self.folders.remove(&folder) {
                self.watches.remove(&wd);
                // SAFETY: wd came from this fd; removing twice is harmless
                // (the second call reports EINVAL, ignored).
                unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
            }
        }
    }

    /// Read every queued event and report the folders they touched.
    /// `EAGAIN` ends the read; an overflow is reported for the caller to
    /// fall back to a whole-root walk.
    pub fn read(&mut self) -> io::Result<Changed> {
        let mut changed = Changed::default();
        let mut touched: HashSet<PathBuf> = HashSet::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            // SAFETY: buf is a valid writable buffer of its length.
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                return Err(error);
            }
            if n == 0 {
                break;
            }
            let mut offset = 0usize;
            let n = n as usize;
            while offset + std::mem::size_of::<libc::inotify_event>() <= n {
                // SAFETY: the kernel wrote a header plus its name inside buf.
                let event = unsafe {
                    (buf.as_ptr().add(offset) as *const libc::inotify_event)
                        .read_unaligned()
                };
                let name_len = event.len as usize;
                let name = &buf[offset + std::mem::size_of::<libc::inotify_event>()
                    ..offset + std::mem::size_of::<libc::inotify_event>() + name_len];
                let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
                offset += std::mem::size_of::<libc::inotify_event>() + name_len;

                if event.mask & libc::IN_Q_OVERFLOW != 0 {
                    changed.overflow = true;
                    continue;
                }
                let Some(parent) = self.watches.get(&event.wd).cloned() else {
                    continue;
                };
                touched.insert(parent.clone());
                if event.mask & libc::IN_IGNORED != 0 {
                    self.watches.remove(&event.wd);
                    self.folders.remove(&parent);
                    continue;
                }
                let is_dir = event.mask & libc::IN_ISDIR != 0;
                if name.is_empty() {
                    continue;
                }
                let child = parent.join(std::ffi::OsStr::from_bytes(name));
                if is_dir
                    && event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0
                {
                    self.add(&child);
                }
                if is_dir
                    && event.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0
                {
                    self.drop_below(&child);
                }
            }
        }
        let mut folders: Vec<String> = touched
            .into_iter()
            .map(|folder| folder.to_string_lossy().replace('\\', "/"))
            .collect();
        folders.sort();
        changed.folders = folders;
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn drain(watch: &mut EventsWatch) -> Changed {
        // Events are queued by the kernel before the syscall returns, but
        // give a slow filesystem a moment.
        for _ in 0..50 {
            let changed = watch.read().expect("read");
            if !changed.is_empty() {
                return changed;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Changed::default()
    }

    #[test]
    fn a_new_file_marks_its_folder() {
        let base = droppedneedle_kernel::test_support::ScratchDir::new("events-new-file")
            .expect("scratch");
        let root = base.join("music");
        std::fs::create_dir_all(root.join("A/B")).expect("mkdir");
        let mut watch = EventsWatch::open(&root, [Path::new("A"), Path::new("A/B")]).expect("open");
        assert_eq!(watch.len(), 3);
        std::fs::write(root.join("A/B/1.flac"), b"x").expect("write");
        let changed = drain(&mut watch);
        assert_eq!(changed.folders, ["A/B"], "the direct parent only");
        assert!(!changed.overflow);
    }

    #[test]
    fn a_new_folder_is_watched_so_its_files_are_seen_too() {
        let base = droppedneedle_kernel::test_support::ScratchDir::new("events-new-dir")
            .expect("scratch");
        let root = base.join("music");
        std::fs::create_dir_all(root.join("A")).expect("mkdir");
        let mut watch = EventsWatch::open(&root, [Path::new("A")]).expect("open");
        std::fs::create_dir_all(root.join("A/New/CD1")).expect("mkdir");
        let changed = drain(&mut watch);
        assert_eq!(changed.folders, ["A"], "the parent reports the new folder");
        assert!(watch.folders.contains_key(Path::new("A/New")), "watch added");
        assert!(watch.folders.contains_key(Path::new("A/New/CD1")), "recursive");
        std::fs::write(root.join("A/New/CD1/2.flac"), b"x").expect("write");
        let changed = drain(&mut watch);
        assert_eq!(changed.folders, ["A/New/CD1"]);
    }

    #[test]
    fn a_removed_folder_loses_its_watches() {
        let base = droppedneedle_kernel::test_support::ScratchDir::new("events-remove")
            .expect("scratch");
        let root = base.join("music");
        std::fs::create_dir_all(root.join("A/Gone/In")).expect("mkdir");
        let mut watch = EventsWatch::open(
            &root,
            [Path::new("A"), Path::new("A/Gone"), Path::new("A/Gone/In")],
        )
        .expect("open");
        std::fs::remove_dir_all(root.join("A/Gone")).expect("remove");
        let changed = drain(&mut watch);
        assert!(changed.folders.iter().any(|folder| folder == "A"));
        assert!(!watch.folders.contains_key(Path::new("A/Gone")));
        assert!(!watch.folders.contains_key(Path::new("A/Gone/In")));
    }

    #[test]
    fn a_missing_folder_is_skipped_not_fatal() {
        let base = droppedneedle_kernel::test_support::ScratchDir::new("events-missing")
            .expect("scratch");
        let root = base.join("music");
        std::fs::create_dir_all(&root).expect("mkdir");
        let watch = EventsWatch::open(&root, [Path::new("Nope")]).expect("open");
        assert_eq!(watch.len(), 1, "only the root");
    }
}
