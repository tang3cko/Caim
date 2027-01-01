use super::events::{Event, Interest, Token};
use super::os::{Queue, Watch};
use super::watch::READ_BUDGET;
use crate::error::{Error, Result, missing};
use crate::progress::{
    Appended, DeclarationKind, Declarations, DirectoryEntries, FileState, FileSystem, Kind, LogFollower,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub struct PosixFiles;

impl FileSystem for PosixFiles {
    fn stat(&mut self, path: &str) -> Result<Option<FileState>> {
        match fs::symlink_metadata(path) {
            Ok(info) => {
                let kind = if info.file_type().is_file() {
                    Kind::File
                } else if info.file_type().is_dir() {
                    Kind::Directory
                } else {
                    Kind::Other
                };
                Ok(Some(FileState { device: info.dev(), inode: info.ino(), size: info.size(), kind }))
            }
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(Error::io(format!("stat {path}"), error)),
        }
    }

    fn list(&mut self, path: &str) -> Result<Option<Vec<String>>> {
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(Error::io(format!("list {path}"), error)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| Error::io(format!("read directory {path}"), error))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(Some(names))
    }

    fn read(&mut self, path: &str, offset: u64, count: u64) -> Result<Option<Vec<u8>>> {
        let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
        {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(Error::io(format!("open {path}"), error)),
        };
        let info = file.metadata().map_err(|error| Error::io(format!("fstat {path}"), error))?;
        if !info.file_type().is_file() {
            return Ok(None);
        }
        let mut bytes = vec![0; count as usize];
        let size = loop {
            match file.read_at(&mut bytes, offset) {
                Ok(size) => break size,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(Error::io(format!("read {path}"), error)),
            }
        };
        bytes.truncate(size);
        Ok(Some(bytes))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SourceKind {
    Log,
    Directory,
    Declarations,
}

struct Source {
    kind: SourceKind,
    path: String,
    log: Option<LogFollower>,
    entries: Option<DirectoryEntries>,
    appended: Option<Appended>,
    parsed: Declarations,
    target: Option<Watch>,
    target_id: FileId,
    anchor: Option<Anchor<Watch>>,
}

impl Source {
    fn new(kind: SourceKind, path: &str) -> Self {
        Source {
            kind,
            path: path.to_string(),
            log: None,
            entries: None,
            appended: None,
            parsed: Declarations::default(),
            target: None,
            target_id: (0, 0),
            anchor: None,
        }
    }
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => "/",
        Some(slash) => &path[..slash],
    }
}

type FileId = (u64, u64);

struct Anchor<W> {
    id: FileId,
    watch: W,
}

fn anchor_for<W>(
    path: &str,
    mut directory_id: impl FnMut(&str) -> io::Result<Option<FileId>>,
    kept: Option<FileId>,
    mut watch: impl FnMut(&str) -> io::Result<W>,
) -> Result<Option<Anchor<W>>> {
    let mut ancestor = parent_of(path);
    loop {
        match directory_id(ancestor) {
            Ok(Some(id)) if kept == Some(id) => return Ok(None),
            Ok(Some(id)) => match watch(ancestor) {
                Ok(watch) => return Ok(Some(Anchor { id, watch })),
                Err(error) if missing(&error) && ancestor != "/" => {}
                Err(error) => return Err(Error::io(format!("open {ancestor}"), error)),
            },
            Ok(None) if ancestor == "/" => return Err(Error::errno("stat /", libc::ENOTDIR)),
            Ok(None) => {}
            Err(error) if missing(&error) && ancestor != "/" => {}
            Err(error) => return Err(Error::io(format!("stat {ancestor}"), error)),
        }
        ancestor = parent_of(ancestor);
    }
}

pub struct Sources {
    filesystem: PosixFiles,
    sources: Vec<Source>,
    owners: HashMap<Token, usize>,
    declared: HashSet<(SourceKind, String)>,
}

impl Default for Sources {
    fn default() -> Self {
        Self::new()
    }
}

impl Sources {
    pub fn new() -> Self {
        Sources { filesystem: PosixFiles, sources: Vec::new(), owners: HashMap::new(), declared: HashSet::new() }
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    fn add(&mut self, queue: &Queue, source: Source) -> Result<usize> {
        let id = self.sources.len();
        self.sources.push(source);
        self.attach(queue, id)?;
        Ok(id)
    }

    pub fn log(&mut self, queue: &Queue, path: &str) -> Result<()> {
        if !self.declared.insert((SourceKind::Log, path.to_string())) {
            return Ok(());
        }
        let mut source = Source::new(SourceKind::Log, path);
        let mut log = LogFollower::new(path);
        log.baseline(&mut self.filesystem)?;
        source.log = Some(log);
        self.add(queue, source).map(|_| ())
    }

    pub fn directory(&mut self, queue: &Queue, path: &str) -> Result<()> {
        if !self.declared.insert((SourceKind::Directory, path.to_string())) {
            return Ok(());
        }
        let mut source = Source::new(SourceKind::Directory, path);
        let mut entries = DirectoryEntries::new(path);
        entries.baseline(&mut self.filesystem)?;
        source.entries = Some(entries);
        self.add(queue, source).map(|_| ())
    }

    pub fn declarations(&mut self, queue: &Queue, path: &str) -> Result<()> {
        if !self.declared.insert((SourceKind::Declarations, path.to_string())) {
            return Ok(());
        }
        let mut source = Source::new(SourceKind::Declarations, path);
        source.appended = Some(Appended::new(path));
        let id = self.add(queue, source)?;
        while self.service(queue, id, READ_BUDGET)?.1 {}
        Ok(())
    }

    pub fn owner(&self, event: &Event) -> Option<usize> {
        match event {
            Event::Changed(token) => self.owners.get(token).copied(),
            _ => None,
        }
    }

    fn attach(&mut self, queue: &Queue, id: usize) -> Result<()> {
        let source = &mut self.sources[id];
        let present = match fs::symlink_metadata(&source.path) {
            Ok(info) => Some((info.dev(), info.ino())),
            Err(error) if missing(&error) => None,
            Err(error) => return Err(Error::io(format!("stat {}", source.path), error)),
        };
        let changed = present != Some(source.target_id);
        #[cfg(target_os = "linux")]
        let changed = changed || source.target.as_ref().is_some_and(|watch| !watch.active());
        if changed && let Some(watch) = source.target.take() {
            self.owners.remove(&watch.token());
            if let Some(log) = &mut source.log {
                log.invalidate();
            }
            if let Some(appended) = &mut source.appended {
                appended.invalidate();
            }
        }
        if let (Some(identity), None) = (present, &source.target) {
            match queue.watch(Path::new(&source.path), false, Interest::Source) {
                Ok(watch) => {
                    self.owners.insert(watch.token(), id);
                    source.target = Some(watch);
                    source.target_id = identity;
                }
                Err(error) if missing(&error) => {}
                Err(error) => return Err(Error::io(format!("open {}", source.path), error)),
            }
        }
        if source.target.is_some() {
            if let Some(anchor) = source.anchor.take() {
                self.owners.remove(&anchor.watch.token());
            }
            return Ok(());
        }
        let kept = source.anchor.as_ref();
        #[cfg(target_os = "linux")]
        let kept = kept.filter(|anchor| anchor.watch.active());
        let anchor = anchor_for(
            &source.path,
            |path| fs::symlink_metadata(path).map(|info| info.is_dir().then_some((info.dev(), info.ino()))),
            kept.map(|anchor| anchor.id),
            |path| queue.watch(Path::new(path), true, Interest::Ancestor),
        )?;
        if let Some(anchor) = anchor {
            self.owners.insert(anchor.watch.token(), id);
            if let Some(old) = source.anchor.replace(anchor) {
                self.owners.remove(&old.watch.token());
            }
        }
        Ok(())
    }

    pub(super) fn unread(&self, id: usize) -> u64 {
        let source = &self.sources[id];
        source
            .log
            .as_ref()
            .map(LogFollower::unread)
            .or_else(|| source.appended.as_ref().map(Appended::unread))
            .unwrap_or(0)
    }

    pub fn service(&mut self, queue: &Queue, id: usize, budget: u64) -> Result<(bool, bool)> {
        self.attach(queue, id)?;
        let source = &mut self.sources[id];
        match source.kind {
            SourceKind::Log => source.log.as_mut().expect("log source").advance(&mut self.filesystem, budget),
            SourceKind::Directory => {
                Ok((source.entries.as_mut().expect("directory source").refresh(&mut self.filesystem)?, false))
            }
            SourceKind::Declarations => {
                let chunk =
                    source.appended.as_mut().expect("declarations source").next(&mut self.filesystem, budget)?;
                if chunk.restarted {
                    source.parsed.restart();
                }
                let more = chunk.more;
                let found = source.parsed.append(&chunk.bytes)?;
                let before = self.sources.len();
                for declaration in found {
                    match declaration.kind {
                        DeclarationKind::Log => self.log(queue, &declaration.path)?,
                        DeclarationKind::Dir => self.directory(queue, &declaration.path)?,
                    }
                }
                Ok((self.sources.len() != before, more))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn absent() -> io::Error {
        io::Error::from_raw_os_error(libc::ENOENT)
    }

    fn directory(_: &str) -> io::Result<Option<FileId>> {
        Ok(Some((1, 2)))
    }

    #[test]
    fn a_folder_removed_before_its_watch_opens_hands_the_anchor_to_its_parent() {
        let mut tried = Vec::new();
        let anchor = anchor_for("/run/work/run.log", directory, None, |path| {
            tried.push(path.to_string());
            if path == "/run/work" { Err(absent()) } else { Ok(path.to_string()) }
        });
        assert_eq!(anchor.unwrap().unwrap().watch, "/run");
        assert_eq!(tried, ["/run/work", "/run"]);
    }

    #[test]
    fn the_anchor_already_watched_is_kept() {
        let anchor = anchor_for("/run/work/run.log", directory, Some((1, 2)), |_| -> io::Result<()> {
            panic!("a kept anchor opens no watch")
        });
        assert!(anchor.unwrap().is_none());
    }

    #[test]
    fn a_different_inode_or_device_needs_a_new_watch() {
        for previous in [(1, 3), (3, 2)] {
            let anchor = anchor_for("/run/work/run.log", directory, Some(previous), |path| Ok(path.to_string()));
            let anchor = anchor.unwrap().unwrap();
            assert_eq!(anchor.id, (1, 2));
            assert_eq!(anchor.watch, "/run/work");
        }
    }

    #[test]
    fn a_missing_folder_is_passed_over_for_the_nearest_present_one() {
        let anchor = anchor_for(
            "/run/work/deep/run.log",
            |path| if path.starts_with("/run/work") { Err(absent()) } else { directory(path) },
            None,
            |path| Ok(path.to_string()),
        );
        assert_eq!(anchor.unwrap().unwrap().watch, "/run");
    }

    #[test]
    fn a_folder_replaced_by_a_file_before_the_watch_opens_is_passed_over() {
        let anchor = anchor_for("/run/work/run.log", directory, None, |path| {
            if path == "/run/work" { Err(io::Error::from_raw_os_error(libc::ENOTDIR)) } else { Ok(path.to_string()) }
        });
        assert_eq!(anchor.unwrap().unwrap().watch, "/run");
    }

    #[test]
    fn a_failed_watch_at_the_root_is_not_retried() {
        let mut tried = Vec::new();
        let anchor = anchor_for("/run/work/run.log", directory, None, |path| -> io::Result<()> {
            assert!(tried.len() < 3);
            tried.push(path.to_string());
            Err(absent())
        });
        assert!(matches!(anchor, Err(Error::Unavailable(ref message)) if message.starts_with("open /:")));
        assert_eq!(tried, ["/run/work", "/run", "/"]);
    }

    #[test]
    fn a_stat_refused_for_another_reason_is_still_an_error() {
        let anchor = anchor_for(
            "/run/work/run.log",
            |_| Err(io::Error::from_raw_os_error(libc::EACCES)),
            None,
            |_| -> io::Result<()> { panic!("a refused directory opens no watch") },
        );
        assert!(matches!(anchor, Err(Error::Unavailable(ref message)) if message.starts_with("stat /run/work")));
    }

    #[test]
    fn a_watch_refused_for_another_reason_is_still_an_error() {
        let anchor = anchor_for("/run/work/run.log", directory, None, |_| -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        });
        assert!(matches!(anchor, Err(Error::Unavailable(ref message)) if message.starts_with("open /run/work")));
    }
}
