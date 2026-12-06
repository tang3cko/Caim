//! `caim.archive`: tar and tar.gz archives, picked by the archive's extension.

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, Builder, EntryType, Header, HeaderMode};

/// How far a chain of symbolic links is followed before it is taken for a loop.
const MAX_LINKS: usize = 40;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Tar,
    Gzip,
}

fn format_of(archive: &Path) -> Result<Format, String> {
    let name = archive.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name.ends_with(".tar") {
        Ok(Format::Tar)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        Ok(Format::Gzip)
    } else {
        let extension = archive.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
        Err(format!("{}: unknown archive extension {extension:?}; use .tar, .tar.gz or .tgz", archive.display()))
    }
}

/// Where a path really leads, following the symbolic links on the way as the system would. A
/// component that does not exist yet is taken as it is.
fn resolve(path: &Path) -> Option<PathBuf> {
    let mut pending: Vec<Step> = steps(path).collect();
    pending.reverse();
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(step) = pending.pop() {
        match step {
            Step::Root => resolved = PathBuf::from("/"),
            Step::Up => {
                resolved.pop();
            }
            Step::Name(name) => {
                let next = resolved.join(name);
                let Ok(target) = fs::read_link(&next) else {
                    resolved = next;
                    continue;
                };
                links += 1;
                if links > MAX_LINKS {
                    return None;
                }
                // A relative target is read from the directory that holds the link, which is
                // where `resolved` stands.
                let mut target: Vec<Step> = steps(&target).collect();
                target.reverse();
                pending.extend(target);
            }
        }
    }
    Some(resolved)
}

/// One step of a path being resolved.
enum Step {
    Root,
    Up,
    Name(OsString),
}

fn steps(path: &Path) -> impl Iterator<Item = Step> {
    path.components().filter_map(|component| match component {
        Component::Prefix(_) | Component::RootDir => Some(Step::Root),
        Component::CurDir => None,
        Component::ParentDir => Some(Step::Up),
        Component::Normal(name) => Some(Step::Name(name.to_os_string())),
    })
}

fn inside(path: &Path, into: &Path) -> bool {
    resolve(path).is_some_and(|resolved| resolved.starts_with(into))
}

/// Refuses an entry whose name, or whose link target, leads out of `into`.
fn check(into: &Path, name: &Path, kind: EntryType, target: Option<&Path>) -> Result<(), String> {
    let shown = name.display();
    if name.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
        return Err(format!("{shown}: refused, the name leaves the destination"));
    }
    let Some(target) = target else { return Ok(()) };
    let leads_out = |why: &str| Err(format!("{shown}: refused, {why} {} leaves the destination", target.display()));
    if kind.is_symlink() {
        let parent = resolve(&into.join(name.parent().unwrap_or(Path::new(""))));
        let base = parent.filter(|parent| parent.starts_with(into));
        return match base {
            Some(base) if inside(&base.join(target), into) => Ok(()),
            _ => leads_out("the link to"),
        };
    }
    if kind.is_hard_link() && (target.is_absolute() || !inside(&into.join(target), into)) {
        return leads_out("the hard link to");
    }
    Ok(())
}

fn open_reader(archive: &Path, format: Format) -> Result<Box<dyn Read>, String> {
    let file = File::open(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    Ok(match format {
        Format::Tar => Box::new(file),
        Format::Gzip => Box::new(GzDecoder::new(file)),
    })
}

/// Unpacks `archive` into `into`. Extracted files get the time of extraction unless
/// `keep_archive_times` asks for the archive's own.
pub fn extract(archive: &Path, into: &Path, keep_archive_times: bool) -> Result<(), String> {
    let format = format_of(archive)?;
    let reader = open_reader(archive, format)?;
    fs::create_dir_all(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let into = fs::canonicalize(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let mut tarball = Archive::new(reader);
    tarball.set_preserve_mtime(keep_archive_times);
    let read = |e: std::io::Error| format!("{}: {e}", archive.display());
    let mut directories = Vec::new();
    for entry in tarball.entries().map_err(read)? {
        let mut entry = entry.map_err(read)?;
        let name = entry.path().map_err(read)?.into_owned();
        let target = entry.link_name().map_err(read)?.map(|target| target.into_owned());
        check(&into, &name, entry.header().entry_type(), target.as_deref())?;
        if entry.header().entry_type().is_dir() {
            directories.push((into.join(&name), entry.header().mtime().unwrap_or(0)));
        }
        let kind = entry.header().entry_type();
        if kind.is_fifo() || kind.is_character_special() || kind.is_block_special() {
            make_node(&into, &name, entry.header())?;
            if keep_archive_times {
                let seconds = entry.header().mtime().unwrap_or(0);
                set_mtime(&into.join(&name), seconds).map_err(|e| format!("{}: {e}", name.display()))?;
            }
            continue;
        }
        // unpack_in skips an entry it finds outside without an error; check() has refused those.
        if !entry.unpack_in(&into).map_err(|e| format!("{}: {e}", name.display()))? {
            return Err(format!("{}: refused, the name leaves the destination", name.display()));
        }
    }
    if keep_archive_times {
        // Unpacking a directory's contents changes its time after the entry set it.
        for (path, seconds) in directories.iter().rev() {
            set_mtime(path, *seconds).map_err(|e| format!("{}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Makes a FIFO or a device node, which `unpack_in` does not. A device needs privileges.
fn make_node(into: &Path, name: &Path, header: &Header) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    let shown = name.display();
    let destination = into.join(name);
    let parent = destination.parent().unwrap_or(into);
    if !inside(parent, into) {
        return Err(format!("{shown}: refused, the name leaves the destination"));
    }
    fs::create_dir_all(parent).map_err(|e| format!("{shown}: {e}"))?;
    let path = std::ffi::CString::new(destination.as_os_str().as_bytes()).map_err(|e| format!("{shown}: {e}"))?;
    let mode = (header.mode().unwrap_or(0o600) & 0o7777) as libc::mode_t;
    let _ = fs::remove_file(&destination);
    let kind = header.entry_type();
    let made = if kind.is_fifo() {
        unsafe { libc::mkfifo(path.as_ptr(), mode) }
    } else {
        let (major, minor) = (header.device_major().ok().flatten(), header.device_minor().ok().flatten());
        let device = libc::makedev(major.unwrap_or(0) as _, minor.unwrap_or(0) as _);
        let type_bits = if kind.is_character_special() { libc::S_IFCHR } else { libc::S_IFBLK };
        unsafe { libc::mknod(path.as_ptr(), type_bits | mode, device) }
    };
    if made == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if !kind.is_fifo() && error.raw_os_error() == Some(libc::EPERM) {
        return Err(format!("{shown}: a device node needs privileges, and mknod was refused: {error}"));
    }
    Err(format!("{shown}: {error}"))
}

fn set_mtime(path: &Path, seconds: u64) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let keep = libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT };
    let set = libc::timespec { tv_sec: seconds as libc::time_t, tv_nsec: 0 };
    match unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), [keep, set].as_ptr(), 0) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// A path given to `create`, which must stay below the root.
fn below(path: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    if path.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
        return Err(format!("{}: a path to pack is relative to the root and stays below it", path.display()));
    }
    Ok(path)
}

/// What `create` has packed so far, by file, so a second name for a file becomes a link.
type Packed = HashMap<(u64, u64), PathBuf>;

fn add<W: Write>(
    builder: &mut Builder<W>,
    root: &Path,
    name: &Path,
    mtime: Option<u64>,
    packed: &mut Packed,
) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let full = root.join(name);
    let why = |e: std::io::Error| format!("{}: {e}", full.display());
    let meta = fs::symlink_metadata(&full).map_err(why)?;
    let mut header = Header::new_gnu();
    header.set_metadata_in_mode(&meta, if mtime.is_some() { HeaderMode::Deterministic } else { HeaderMode::Complete });
    if let Some(seconds) = mtime {
        header.set_mtime(seconds);
    }
    if meta.is_dir() {
        builder.append_data(&mut header, name, std::io::empty()).map_err(why)?;
        let mut children: Vec<_> = fs::read_dir(&full)
            .map_err(why)?
            .map(|child| child.map(|c| c.file_name()))
            .collect::<Result<_, _>>()
            .map_err(why)?;
        children.sort();
        for child in children {
            add(builder, root, &name.join(child), mtime, packed)?;
        }
    } else if meta.is_symlink() {
        let target = fs::read_link(&full).map_err(why)?;
        builder.append_link(&mut header, name, target).map_err(why)?;
    } else if meta.is_file() {
        let first = if meta.nlink() > 1 { packed.get(&(meta.dev(), meta.ino())).cloned() } else { None };
        if let Some(first) = first {
            header.set_entry_type(EntryType::Link);
            header.set_size(0);
            builder.append_link(&mut header, name, first).map_err(why)?;
        } else {
            let file = File::open(&full).map_err(why)?;
            builder.append_data(&mut header, name, file).map_err(why)?;
            if meta.nlink() > 1 {
                packed.insert((meta.dev(), meta.ino()), name.to_path_buf());
            }
        }
    } else {
        let kind = meta.file_type();
        let entry = if kind.is_fifo() {
            EntryType::Fifo
        } else if kind.is_char_device() {
            EntryType::Char
        } else if kind.is_block_device() {
            EntryType::Block
        } else {
            return Err(format!("{}: a socket cannot be archived", full.display()));
        };
        header.set_entry_type(entry);
        header.set_size(0);
        if entry != EntryType::Fifo {
            header.set_device_major(libc::major(meta.rdev() as _) as u32).map_err(why)?;
            header.set_device_minor(libc::minor(meta.rdev() as _) as u32).map_err(why)?;
        }
        builder.append_data(&mut header, name, std::io::empty()).map_err(why)?;
    }
    Ok(())
}

fn pack<W: Write>(writer: W, root: &Path, paths: &[PathBuf], mtime: Option<u64>) -> Result<W, String> {
    let mut builder = Builder::new(writer);
    let mut packed = Packed::new();
    for path in paths {
        add(&mut builder, root, path, mtime, &mut packed)?;
    }
    builder.into_inner().map_err(|e| e.to_string())
}

/// Packs `paths`, relative to `root`, into `archive`. With `mtime`, every entry carries that time
/// in seconds and nothing else that varies between machines.
pub fn create(archive: &Path, root: &Path, paths: &[String], mtime: Option<u64>) -> Result<(), String> {
    let format = format_of(archive)?;
    let paths: Vec<PathBuf> = paths.iter().map(|path| below(path)).collect::<Result<_, _>>()?;
    let why = |e: std::io::Error| format!("{}: {e}", archive.display());
    let file = File::create(archive).map_err(why)?;
    let result = match format {
        Format::Tar => pack(file, root, &paths, mtime).and_then(|mut file| file.flush().map_err(why)),
        Format::Gzip => pack(GzEncoder::new(file, Compression::default()), root, &paths, mtime)
            .and_then(|encoder| encoder.finish().map(drop).map_err(why)),
    };
    if result.is_err() {
        let _ = fs::remove_file(archive);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "caim-archive.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Scratch(fs::canonicalize(path).unwrap())
        }
        fn path(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// One entry written byte by byte, so a name or a link target `Builder` would refuse can be tested.
    fn raw(builder: &mut tar::Builder<fs::File>, name: &str, kind: tar::EntryType, link: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        let gnu = header.as_gnu_mut().unwrap();
        gnu.name[..name.len()].copy_from_slice(name.as_bytes());
        gnu.linkname[..link.len()].copy_from_slice(link.as_bytes());
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_mtime(1000);
        header.set_size(data.len() as u64);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }

    fn archive_of(scratch: &Scratch, name: &str, entries: impl FnOnce(&mut tar::Builder<fs::File>)) -> PathBuf {
        let path = scratch.path(name);
        let mut builder = tar::Builder::new(fs::File::create(&path).unwrap());
        entries(&mut builder);
        builder.finish().unwrap();
        path
    }

    fn mtime(path: &Path) -> SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn extraction_stamps_the_time_of_extraction_by_default() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "file.txt", tar::EntryType::Regular, "", b"hi"));
        let before = SystemTime::now();
        extract(&archive, &scratch.path("out"), false).unwrap();
        assert!(mtime(&scratch.path("out/file.txt")) >= before);
        assert_eq!(fs::read(scratch.path("out/file.txt")).unwrap(), b"hi");
    }

    #[test]
    fn extraction_keeps_the_archives_times_when_asked() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "file.txt", tar::EntryType::Regular, "", b"hi"));
        extract(&archive, &scratch.path("out"), true).unwrap();
        assert_eq!(mtime(&scratch.path("out/file.txt")), UNIX_EPOCH + Duration::from_secs(1000));
    }

    #[test]
    fn an_entry_that_climbs_out_is_refused() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "../escape", tar::EntryType::Regular, "", b"x"));
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
        assert!(!scratch.path("escape").exists());
    }

    #[test]
    fn an_absolute_entry_is_refused() {
        let scratch = Scratch::new();
        let target = scratch.path("absolute-target");
        let name = target.to_string_lossy().into_owned();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, &name, tar::EntryType::Regular, "", b"x"));
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
        assert!(!target.exists());
    }

    #[test]
    fn a_symlink_pointing_outside_is_refused() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "link", tar::EntryType::Symlink, "../outside", b""));
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
        assert!(fs::symlink_metadata(scratch.path("out/link")).is_err());
    }

    #[test]
    fn a_symlink_through_another_link_outside_is_refused() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| {
            raw(b, "here", tar::EntryType::Symlink, ".", b"");
            raw(b, "sneaky", tar::EntryType::Symlink, "here/../outside", b"");
        });
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
    }

    #[test]
    fn an_absolute_symlink_outside_is_refused() {
        let scratch = Scratch::new();
        let outside = scratch.path("elsewhere").to_string_lossy().into_owned();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "link", tar::EntryType::Symlink, &outside, b""));
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
    }

    #[test]
    fn a_hardlink_pointing_outside_is_refused() {
        let scratch = Scratch::new();
        fs::write(scratch.path("secret"), "s").unwrap();
        let archive = archive_of(&scratch, "a.tar", |b| raw(b, "link", tar::EntryType::Link, "../secret", b""));
        assert!(extract(&archive, &scratch.path("out"), false).is_err());
        assert!(fs::symlink_metadata(scratch.path("out/link")).is_err());
    }

    #[test]
    fn a_link_that_stays_inside_is_kept() {
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "a.tar", |b| {
            raw(b, "dir/file", tar::EntryType::Regular, "", b"x");
            raw(b, "dir/link", tar::EntryType::Symlink, "file", b"");
            raw(b, "hard", tar::EntryType::Link, "dir/file", b"");
        });
        extract(&archive, &scratch.path("out"), false).unwrap();
        assert_eq!(fs::read(scratch.path("out/dir/link")).unwrap(), b"x");
        assert_eq!(fs::read(scratch.path("out/hard")).unwrap(), b"x");
    }

    #[test]
    fn a_tree_survives_a_round_trip_in_tar_and_tar_gz() {
        for name in ["tree.tar", "tree.tar.gz", "tree.tgz"] {
            let scratch = Scratch::new();
            fs::create_dir_all(scratch.path("src/sub")).unwrap();
            fs::write(scratch.path("src/sub/a.txt"), "alpha").unwrap();
            fs::write(scratch.path("src/b.txt"), "beta").unwrap();
            fs::write(scratch.path("src/left out.txt"), "no").unwrap();
            let paths = vec!["sub".to_string(), "b.txt".to_string()];
            create(&scratch.path(name), &scratch.path("src"), &paths, None).unwrap();
            extract(&scratch.path(name), &scratch.path("out"), false).unwrap();
            assert_eq!(fs::read(scratch.path("out/sub/a.txt")).unwrap(), b"alpha", "{name}");
            assert_eq!(fs::read(scratch.path("out/b.txt")).unwrap(), b"beta", "{name}");
            assert!(!scratch.path("out/left out.txt").exists(), "{name}");
        }
    }

    #[test]
    fn a_fixed_mtime_stamps_every_entry_and_makes_the_archive_repeatable() {
        let scratch = Scratch::new();
        fs::create_dir_all(scratch.path("src/sub")).unwrap();
        fs::write(scratch.path("src/sub/a.txt"), "alpha").unwrap();
        fs::write(scratch.path("src/b.txt"), "beta").unwrap();
        let paths = vec!["sub".to_string(), "b.txt".to_string()];
        create(&scratch.path("one.tar.gz"), &scratch.path("src"), &paths, Some(86_400)).unwrap();
        create(&scratch.path("two.tar.gz"), &scratch.path("src"), &paths, Some(86_400)).unwrap();
        assert_eq!(fs::read(scratch.path("one.tar.gz")).unwrap(), fs::read(scratch.path("two.tar.gz")).unwrap());
        extract(&scratch.path("one.tar.gz"), &scratch.path("out"), true).unwrap();
        for name in ["sub", "sub/a.txt", "b.txt"] {
            assert_eq!(
                mtime(&scratch.path(&format!("out/{name}"))),
                UNIX_EPOCH + Duration::from_secs(86_400),
                "{name}"
            );
        }
    }

    #[test]
    fn create_refuses_a_path_outside_the_root() {
        let scratch = Scratch::new();
        fs::create_dir_all(scratch.path("src")).unwrap();
        fs::write(scratch.path("outside"), "x").unwrap();
        for path in ["../outside", "/etc/hosts"] {
            let paths = vec![path.to_string()];
            assert!(create(&scratch.path("a.tar"), &scratch.path("src"), &paths, None).is_err(), "{path}");
        }
    }

    fn mkfifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn a_fifo_survives_a_round_trip() {
        use std::os::unix::fs::FileTypeExt;
        for name in ["fifo.tar", "fifo.tar.gz"] {
            let scratch = Scratch::new();
            fs::create_dir(scratch.path("src")).unwrap();
            mkfifo(&scratch.path("src/pipe"));
            create(&scratch.path(name), &scratch.path("src"), &["pipe".to_string()], None).unwrap();
            extract(&scratch.path(name), &scratch.path("out"), false).unwrap();
            let kind = fs::symlink_metadata(scratch.path("out/pipe")).unwrap().file_type();
            assert!(kind.is_fifo(), "{name}");
        }
    }

    #[test]
    fn a_device_is_packed_as_a_device_entry_with_its_numbers() {
        use std::os::unix::fs::MetadataExt;
        let scratch = Scratch::new();
        create(&scratch.path("dev.tar"), Path::new("/dev"), &["null".to_string()], None).unwrap();
        let mut archive = Archive::new(File::open(scratch.path("dev.tar")).unwrap());
        let entry = archive.entries().unwrap().next().unwrap().unwrap();
        let rdev = fs::metadata("/dev/null").unwrap().rdev();
        assert_eq!(entry.header().entry_type(), EntryType::Char);
        assert_eq!(entry.header().device_major().unwrap(), Some(libc::major(rdev as _) as u32));
        assert_eq!(entry.header().device_minor().unwrap(), Some(libc::minor(rdev as _) as u32));
    }

    #[test]
    fn a_device_entry_needs_privileges_to_extract() {
        use std::os::unix::fs::FileTypeExt;
        let scratch = Scratch::new();
        let archive = archive_of(&scratch, "dev.tar", |b| {
            let mut header = tar::Header::new_gnu();
            header.set_path("node").unwrap();
            header.set_entry_type(tar::EntryType::Char);
            header.set_device_major(1).unwrap();
            header.set_device_minor(3).unwrap();
            header.set_mode(0o600);
            header.set_size(0);
            header.set_cksum();
            b.append(&header, std::io::empty()).unwrap();
        });
        let result = extract(&archive, &scratch.path("out"), false);
        if unsafe { libc::geteuid() } == 0 {
            result.unwrap();
            assert!(fs::symlink_metadata(scratch.path("out/node")).unwrap().file_type().is_char_device());
        } else {
            let why = result.unwrap_err();
            assert!(why.contains("device") && why.contains("privileges"), "{why}");
        }
    }

    #[test]
    fn two_names_for_one_file_stay_one_file() {
        use std::os::unix::fs::MetadataExt;
        for name in ["links.tar", "links.tar.gz"] {
            let scratch = Scratch::new();
            fs::create_dir_all(scratch.path("src/sub")).unwrap();
            fs::write(scratch.path("src/first"), "same").unwrap();
            fs::hard_link(scratch.path("src/first"), scratch.path("src/sub/second")).unwrap();
            let paths = vec!["first".to_string(), "sub".to_string()];
            create(&scratch.path(name), &scratch.path("src"), &paths, None).unwrap();
            extract(&scratch.path(name), &scratch.path("out"), false).unwrap();
            let (first, second) = (
                fs::metadata(scratch.path("out/first")).unwrap(),
                fs::metadata(scratch.path("out/sub/second")).unwrap(),
            );
            assert_eq!(first.ino(), second.ino(), "{name}");
            assert_eq!(fs::read(scratch.path("out/sub/second")).unwrap(), b"same", "{name}");
        }
    }

    #[test]
    fn an_unknown_extension_is_an_error() {
        let scratch = Scratch::new();
        fs::write(scratch.path("a.zip"), "").unwrap();
        let why = extract(&scratch.path("a.zip"), &scratch.path("out"), false).unwrap_err();
        assert!(why.contains(".zip"), "{why}");
        assert!(create(&scratch.path("b.zip"), &scratch.0, &[], None).is_err());
        assert!(!scratch.path("b.zip").exists());
    }
}
