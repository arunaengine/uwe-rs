//! Reads and delivers task files through their local or executor-provided locations.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How a delivered file reaches its target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    /// A copy of its own, which file systems like btrfs and XFS make without copying blocks.
    #[default]
    Copy,
    /// A symbolic link to the stored file, by its absolute path.
    Link,
    /// A symbolic link to the stored file, by a path relative to the target.
    RelativeLink,
    /// A hard link to the stored file; a copy where no hard link is possible.
    HardLink,
    /// A copy that keeps what else is there: a folder merges into an existing folder, and a
    /// file replaces only a file.
    Merge,
}

/// A file or directory that a task made, and where it goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    /// The location of the output, as its outcome gives it.
    pub location: String,
    /// Where it goes: a path on this machine, or an address of a storage provider, like
    /// `s3://bucket/results/out.txt`.
    pub target: String,
    pub mode: DeliveryMode,
    /// Whether existing destinations may be replaced.
    #[serde(
        default = "overwrite_default",
        skip_serializing_if = "overwrite_enabled"
    )]
    pub overwrite: bool,
}

fn overwrite_default() -> bool {
    true
}

fn overwrite_enabled(value: &bool) -> bool {
    *value
}

/// The files that the tasks of a run made, wherever the executor keeps them.
pub trait Files: Send + Sync {
    /// A local path with the content of a location.
    fn local(&self, location: &str) -> io::Result<PathBuf>;

    /// Delivers a file or a directory to its target.
    fn deliver(&self, delivery: &Delivery) -> io::Result<()>;
}

/// Files whose locations are paths on this machine, as in a local store.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalFiles;

impl Files for LocalFiles {
    fn local(&self, location: &str) -> io::Result<PathBuf> {
        Ok(PathBuf::from(location))
    }

    fn deliver(&self, delivery: &Delivery) -> io::Result<()> {
        let source = Path::new(&delivery.location);
        let target = Path::new(&delivery.target);
        // Through a link to its folder, a target can be the delivered file itself. That does for
        // a link, while a copy is a file of its own.
        let entry = |path: &Path| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?));
        let same = || entry(source).is_some_and(|source| entry(target) == Some(source));
        let link = matches!(
            delivery.mode,
            DeliveryMode::Link | DeliveryMode::RelativeLink
        );
        if !(link && same()) {
            unfold_links(target)?;
        }
        if same() {
            return Ok(());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if !delivery.overwrite {
            return match create_delivery(source, target, delivery.mode) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                result => result,
            };
        }
        match delivery.mode {
            // A link to a folder stands for the folder.
            DeliveryMode::Merge => merge_delivery(&source.canonicalize()?, target),
            mode => replace_delivery(source, target, mode),
        }
    }
}

/// Checks that a name of a delivered file, like a basename or an output label, is one plain
/// path segment: not empty, `.` or `..`, and without `/`, `\` or NUL.
pub fn segment(name: &str) -> io::Result<&str> {
    let plain = !matches!(name, "" | "." | "..") && !name.contains(['/', '\\', '\0']);
    match plain {
        true => Ok(name),
        false => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name:?} is not a plain file name"),
        )),
    }
}

/// The path of an address, without its query and fragment; a local path as it is. As names in
/// a bucket may hold `?` and `#`, a query starts with a name and `=` other than on the web.
pub fn address_path(location: &str) -> &str {
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
    let named = |query: &str| {
        (query.split_once('=')).is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(plain))
    };
    match (location.split_once("://"), location.split_once('?')) {
        (Some(("http" | "https" | "ftp", _)), _) => {
            location.split(['?', '#']).next().unwrap_or_default()
        }
        (Some(_), Some((path, query))) if named(query) => path,
        _ => location,
    }
}

/// The name of the file or folder at a location: the last part of a local path, or of the
/// decoded path of an address.
pub fn basename(location: &str) -> String {
    let last = |path: &str| {
        let name = path.trim_end_matches('/').rsplit('/').next();
        name.unwrap_or_default().to_owned()
    };
    let path = address_path(location);
    let decoded = location.contains("://").then(|| decode_path(path));
    (decoded.flatten().map(|path| last(&path)))
        // An escape that hides no plain name, like `%2E%2E`, stays.
        .filter(|name| segment(name).is_ok())
        .unwrap_or_else(|| last(path))
}

/// Decodes the `%XX` escapes of a path; `None` when they are no text.
fn decode_path(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [byte, after @ ..] = rest {
        let hex = (after.get(..2).filter(|_| *byte == b'%'))
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        decoded.push(hex.unwrap_or(*byte));
        rest = if hex.is_some() { &after[2..] } else { after };
    }
    String::from_utf8(decoded).ok()
}

/// The place below `root` that `names` lead to, each a [`segment`]. In a local `root`, it is
/// refused when a folder on the way exists as a link that leads outside `root`.
pub fn place(root: &Path, names: &[&str]) -> io::Result<PathBuf> {
    let remote = root.to_string_lossy().contains("://");
    let mut place = root.to_owned();
    for name in names {
        let part = segment(name)?;
        match remote {
            true => place.push(encode_segment(part)),
            false => place.push(part),
        }
    }
    // An address of a storage provider has no local links.
    if remote {
        return Ok(place);
    }
    let parent = place.parent().unwrap_or(root);
    match crate::Roots::new([root.to_owned()]).check(parent) {
        Ok(()) => Ok(place),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} leads outside {}", place.display(), root.display()),
        )),
    }
}

/// Percent-encodes one address segment, keeping RFC 3986 unreserved characters.
fn encode_segment(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// Makes each link to a folder of a stored task on the way to `target` a folder of links to its
/// entries, as a file that went through the link would change what that task made.
fn unfold_links(target: &Path) -> io::Result<()> {
    let target = std::path::absolute(target)?;
    let folders: Vec<&Path> = target.ancestors().skip(1).collect();
    for folder in folders.into_iter().rev().filter(|path| path.is_symlink()) {
        let (Ok(stored), Some(parent)) = (folder.canonicalize(), folder.parent()) else {
            continue;
        };
        if !stored_output(&stored) {
            continue;
        }
        // Another run may do the same, and a second swap would take away what it delivered since.
        // A file system without locks goes on without one.
        let lock = std::fs::File::open(parent)?;
        let _ = lock.lock();
        if !folder.is_symlink() {
            continue;
        }
        let staging = tempfile::tempdir_in(parent)?;
        let made = staging.path().join("output");
        std::fs::create_dir(&made)?;
        for entry in std::fs::read_dir(&stored)? {
            let entry = entry?;
            std::os::unix::fs::symlink(entry.path(), made.join(entry.file_name()))?;
        }
        let (here, swap) = (rustix::fs::CWD, rustix::fs::RenameFlags::EXCHANGE);
        // A file system without an atomic exchange has no folder here for a moment.
        if rustix::fs::renameat_with(here, &made, here, folder, swap).is_err() {
            std::fs::remove_file(folder)?;
            std::fs::rename(&made, folder)?;
        }
    }
    Ok(())
}

/// Whether a path is in the outputs of a task in a store, which keeps them below
/// `runs/<run>/<task>/<attempt>/work`, or `root` for absolute paths.
fn stored_output(path: &Path) -> bool {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    (parts.windows(5)).any(|part| {
        part[0] == "runs" && part[3].parse::<u32>().is_ok() && matches!(&*part[4], "work" | "root")
    })
}

/// Makes the new result beside the target first and swaps it in only once it is complete, so
/// that a failed copy keeps the previous result.
fn replace_delivery(source: &Path, target: &Path, mode: DeliveryMode) -> io::Result<()> {
    let parent = target.parent().filter(|path| !path.as_os_str().is_empty());
    let directory = tempfile::tempdir_in(parent.unwrap_or(Path::new(".")))?;
    let staged = directory.path().join("output");
    match mode {
        DeliveryMode::Copy | DeliveryMode::Merge => copy(source, &staged)?,
        DeliveryMode::Link => std::os::unix::fs::symlink(source, &staged)?,
        DeliveryMode::RelativeLink => {
            let base = target.parent().unwrap_or(Path::new("/"));
            std::os::unix::fs::symlink(relative(source, base), &staged)?;
        }
        DeliveryMode::HardLink => hard_link(source, &staged)?,
    }
    let swap =
        |flags| rustix::fs::renameat_with(rustix::fs::CWD, &staged, rustix::fs::CWD, target, flags);
    let exists = match std::fs::symlink_metadata(target) {
        // Nothing tells who made the files of a folder, so a file does not remove them.
        Ok(found)
            if found.is_dir()
                && !source.is_dir()
                && std::fs::read_dir(target)?.next().is_some() =>
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is a folder, which a file does not replace",
                    target.display()
                ),
            ));
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    match exists {
        false => swap(rustix::fs::RenameFlags::NOREPLACE)?,
        true => match swap(rustix::fs::RenameFlags::EXCHANGE) {
            Ok(()) => {}
            // A file system without an atomic exchange replaces the old result only now.
            Err(
                rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS | rustix::io::Errno::OPNOTSUPP,
            ) => {
                remove(target)?;
                std::fs::rename(&staged, target)?;
            }
            Err(error) => return Err(error.into()),
        },
    }
    // The previous result is in the staging folder now, which this removes.
    remove(&staged)?;
    directory.close()
}

/// Replaces the files of a folder one by one, as another run may fill the same folder now. Links
/// are never followed, as they may lead out of the output folder.
fn merge_delivery(source: &Path, target: &Path) -> io::Result<()> {
    let folder = |path: &Path| std::fs::symlink_metadata(path).map(|found| found.is_dir());
    let reason = match (folder(source)?, folder(target)) {
        (true, Ok(false)) => "is a file or a link, which a folder does not replace",
        (false, Ok(true)) => "is a folder, which a file does not replace",
        (true, _) => {
            std::fs::create_dir_all(target)?;
            for entry in std::fs::read_dir(source)? {
                let entry = entry?;
                merge_delivery(&entry.path(), &target.join(entry.file_name()))?;
            }
            return Ok(());
        }
        (false, _) => return replace_delivery(source, target, DeliveryMode::Merge),
    };
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} {reason}", target.display()),
    ))
}

fn create_delivery(source: &Path, target: &Path, mode: DeliveryMode) -> io::Result<()> {
    match mode {
        DeliveryMode::Link => return std::os::unix::fs::symlink(source, target),
        DeliveryMode::RelativeLink => {
            let base = target.parent().unwrap_or(Path::new("/"));
            return std::os::unix::fs::symlink(relative(source, base), target);
        }
        _ => {}
    }
    match std::fs::symlink_metadata(target) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let parent = target.parent().filter(|path| !path.as_os_str().is_empty());
    let directory = tempfile::tempdir_in(parent.unwrap_or(Path::new(".")))?;
    let staged = directory.path().join("output");
    match mode {
        DeliveryMode::HardLink => hard_link(source, &staged)?,
        _ => copy(source, &staged)?,
    }
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        &staged,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(Into::into)
}

/// The content of a location that a task made: through `files` when the run has them, as a
/// store elsewhere needs, else from the local path that the location is.
pub fn read(files: Option<&dyn Files>, location: &str) -> io::Result<Vec<u8>> {
    match files {
        Some(files) => std::fs::read(files.local(location)?),
        None => std::fs::read(location),
    }
}

/// Removes a file, a link or a directory, if there is one.
fn remove(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Copies a file or a directory with all it holds.
fn copy(source: &Path, target: &Path) -> io::Result<()> {
    let metadata = std::fs::metadata(source)?;
    if std::fs::symlink_metadata(source)?.is_symlink() && metadata.is_dir() {
        return std::os::unix::fs::symlink(std::fs::read_link(source)?, target);
    }
    if !metadata.is_dir() {
        std::fs::copy(source, target)?;
        // Store files are read-only; a copy is the user's own file to change.
        let mode = metadata.permissions().mode() | 0o200;
        return std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode));
    }
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        copy(&entry.path(), &target.join(entry.file_name()))?;
    }
    Ok(())
}

/// Hard-links a file, or each file of a directory; copies where no hard link is possible.
fn hard_link(source: &Path, target: &Path) -> io::Result<()> {
    let metadata = std::fs::metadata(source)?;
    if std::fs::symlink_metadata(source)?.is_symlink() && metadata.is_dir() {
        return std::os::unix::fs::symlink(std::fs::read_link(source)?, target);
    }
    if !metadata.is_dir() {
        return std::fs::hard_link(source, target).or_else(|_| copy(source, target));
    }
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        hard_link(&entry.path(), &target.join(entry.file_name()))?;
    }
    Ok(())
}

/// The path of `path` seen from the folder `base`; both are absolute.
fn relative(path: &Path, base: &Path) -> PathBuf {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = base.components().collect();
    let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut relative = PathBuf::new();
    for _ in common..base.len() {
        relative.push("..");
    }
    for component in &path[common..] {
        relative.push(component);
    }
    relative
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_name_files() {
        for (location, name) in [
            (
                "aruna://b/d/my%20reads.fastq?version=v7&node=a/b",
                "my reads.fastq",
            ),
            ("https://host/a.txt?download=1#top", "a.txt"),
            ("s3://bucket/dir/?version=v7", "dir"),
            ("s3://bucket/a%2Fb.txt", "b.txt"),
            ("s3://bucket/%C3%A4.txt", "\u{e4}.txt"),
            ("s3://bucket/50%.txt", "50%.txt"),
            // uwe writes the names of files as they are to a bucket.
            ("s3://bucket/run/a?b.txt", "a?b.txt"),
            ("s3://bucket/run/a#b.txt", "a#b.txt"),
            // These escapes hide no plain name.
            ("https://host/a/%2E%2E", "%2E%2E"),
            ("https://host/a%5Cb%00", "a%5Cb%00"),
            ("https://host/%FF.txt", "%FF.txt"),
            // Local paths have no query, no fragment and no escapes.
            ("/data/a?b#c%20d.txt", "a?b#c%20d.txt"),
            ("inputs/dir/", "dir"),
        ] {
            assert_eq!(basename(location), name, "{location}");
        }
    }

    #[test]
    fn preserves_existing_targets() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("source");
        let target = folder.path().join("target");
        std::fs::write(&source, "new").unwrap();
        for mode in [
            DeliveryMode::Copy,
            DeliveryMode::Link,
            DeliveryMode::RelativeLink,
            DeliveryMode::HardLink,
        ] {
            std::fs::write(&target, "existing").unwrap();
            let delivery = Delivery {
                location: source.to_string_lossy().into_owned(),
                target: target.to_string_lossy().into_owned(),
                mode,
                overwrite: false,
            };
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "existing");
            std::fs::remove_file(&target).unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
            std::fs::remove_file(&target).unwrap();
        }
        let old: Delivery =
            serde_json::from_value(serde_json::json!({"location":"a","target":"b","mode":"copy"}))
                .unwrap();
        assert!(old.overwrite);
    }

    #[test]
    fn retries_failed_delivery() {
        for mode in [DeliveryMode::Copy, DeliveryMode::HardLink] {
            let folder = tempfile::tempdir().unwrap();
            let source = folder.path().join("source");
            let target = folder.path().join("target");
            std::fs::create_dir(&source).unwrap();
            std::fs::write(source.join("good"), b"complete").unwrap();
            std::os::unix::fs::symlink("missing", source.join("bad")).unwrap();
            let delivery = Delivery {
                location: source.to_string_lossy().into_owned(),
                target: target.to_string_lossy().into_owned(),
                mode,
                overwrite: false,
            };
            assert!(LocalFiles.deliver(&delivery).is_err());
            assert!(!target.exists());
            assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
            std::fs::remove_file(source.join("bad")).unwrap();
            std::fs::write(source.join("bad"), b"repaired").unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read(target.join("good")).unwrap(), b"complete");
            assert_eq!(std::fs::read(target.join("bad")).unwrap(), b"repaired");
            std::fs::remove_dir_all(&target).unwrap();
            std::fs::write(&target, b"another owner").unwrap();
            std::fs::remove_dir_all(&source).unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), b"another owner");
        }
    }

    #[test]
    fn keeps_replaced_results() {
        for mode in [DeliveryMode::Copy, DeliveryMode::HardLink] {
            let folder = tempfile::tempdir().unwrap();
            let source = folder.path().join("source");
            let target = folder.path().join("results/target");
            std::fs::create_dir(&source).unwrap();
            std::fs::write(source.join("good"), b"new").unwrap();
            std::os::unix::fs::symlink("missing", source.join("bad")).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("good"), b"previous").unwrap();
            let delivery = Delivery {
                location: source.to_string_lossy().into_owned(),
                target: target.to_string_lossy().into_owned(),
                mode,
                overwrite: true,
            };
            assert!(LocalFiles.deliver(&delivery).is_err());
            assert_eq!(std::fs::read(target.join("good")).unwrap(), b"previous");
            let left = std::fs::read_dir(folder.path().join("results")).unwrap();
            assert_eq!(left.count(), 1, "no staging folder stays");
            std::fs::remove_file(source.join("bad")).unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read(target.join("good")).unwrap(), b"new");
            let left = std::fs::read_dir(folder.path().join("results")).unwrap();
            assert_eq!(left.count(), 1, "the previous result is gone");
        }
    }

    /// A file does not replace a folder that holds files, as nothing tells who made them.
    #[test]
    fn keeps_filled_folders() {
        for mode in [
            DeliveryMode::Copy,
            DeliveryMode::Link,
            DeliveryMode::RelativeLink,
            DeliveryMode::HardLink,
        ] {
            let folder = tempfile::tempdir().unwrap();
            let source = folder.path().join("report");
            let target = folder.path().join("results/report");
            std::fs::write(&source, "new").unwrap();
            std::fs::create_dir_all(&target).unwrap();
            std::fs::write(target.join("notes.txt"), "mine").unwrap();
            let delivery = Delivery {
                location: source.to_string_lossy().into_owned(),
                target: target.to_string_lossy().into_owned(),
                mode,
                overwrite: true,
            };
            let delivered = LocalFiles.deliver(&delivery);
            let notes = std::fs::read_to_string(target.join("notes.txt"));
            assert_eq!(notes.expect("the notes stay"), "mine", "{mode:?}");
            let error = delivered.expect_err("a folder is in the way").to_string();
            assert!(
                error.contains("is a folder, which a file does not replace"),
                "{error}"
            );
            let left = std::fs::read_dir(folder.path().join("results")).unwrap();
            assert_eq!(left.count(), 1, "no staging folder stays");
            // An empty folder and a link to a folder hold nothing that would be lost.
            std::fs::remove_file(target.join("notes.txt")).unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
            std::fs::remove_file(&target).unwrap();
            let other = folder.path().join("other");
            std::fs::create_dir(&other).unwrap();
            std::fs::write(other.join("notes.txt"), "mine").unwrap();
            std::os::unix::fs::symlink(&other, &target).unwrap();
            LocalFiles.deliver(&delivery).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
            assert!(other.join("notes.txt").exists());
        }
    }

    #[test]
    fn failed_merge_keeps() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("source");
        let target = folder.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::os::unix::fs::symlink("missing", source.join("bad")).unwrap();
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("bad"), b"previous").unwrap();
        std::fs::write(target.join("other"), b"mine").unwrap();
        let delivery = Delivery {
            location: source.to_string_lossy().into_owned(),
            target: target.to_string_lossy().into_owned(),
            mode: DeliveryMode::Merge,
            overwrite: true,
        };
        assert!(LocalFiles.deliver(&delivery).is_err());
        assert_eq!(std::fs::read(target.join("bad")).unwrap(), b"previous");
        assert_eq!(std::fs::read(target.join("other")).unwrap(), b"mine");
        let left = std::fs::read_dir(&target).unwrap();
        assert_eq!(left.count(), 2, "no staging folder stays");
    }

    #[test]
    fn overlapping_merges_keep() {
        let folder = tempfile::tempdir().unwrap();
        for run in ["a", "b"] {
            std::fs::create_dir(folder.path().join(run)).unwrap();
            for number in 0..50 {
                std::fs::write(folder.path().join(run).join(format!("{run}{number}")), run)
                    .unwrap();
            }
        }
        for round in 0..20 {
            let target = folder.path().join(format!("target{round}"));
            let start = std::sync::Barrier::new(2);
            let deliver = |run: &str| {
                let delivery = Delivery {
                    location: folder.path().join(run).to_string_lossy().into_owned(),
                    target: target.to_string_lossy().into_owned(),
                    mode: DeliveryMode::Merge,
                    overwrite: true,
                };
                start.wait();
                LocalFiles.deliver(&delivery).unwrap();
            };
            std::thread::scope(|scope| {
                scope.spawn(|| deliver("a"));
                scope.spawn(|| deliver("b"));
            });
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 100);
        }
    }

    #[test]
    fn merges_linked_folders() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder.path().join("data/v1")).unwrap();
        std::fs::write(folder.path().join("data/v1/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("v1", folder.path().join("data/latest")).unwrap();
        let target = folder.path().join("out/latest");
        let delivery = Delivery {
            location: (folder.path().join("data/latest").to_string_lossy()).into_owned(),
            target: target.to_string_lossy().into_owned(),
            mode: DeliveryMode::Merge,
            overwrite: true,
        };
        LocalFiles.deliver(&delivery).unwrap();
        assert!(!target.is_symlink());
        assert_eq!(std::fs::read(target.join("a.txt")).unwrap(), b"a");
    }

    #[test]
    fn confines_delivery_places() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("results");
        let outside = folder.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("away")).unwrap();
        assert_eq!(
            place(&root, &["out", "a.txt"]).unwrap(),
            root.join("out/a.txt")
        );
        for names in [
            &["../outside"][..],
            &[".."],
            &["."],
            &[""],
            &["a/b"],
            &["a\\b"],
            &["a\0b"],
            &["away", "a.txt"],
        ] {
            let error = place(&root, names).expect_err(&format!("{names:?}"));
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::PermissionDenied
                ),
                "{error}"
            );
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn finds_common_folder() {
        let path = relative(Path::new("/s/runs/a/out.txt"), Path::new("/home/results/x"));
        assert_eq!(path, PathBuf::from("../../../s/runs/a/out.txt"));
        let path = relative(Path::new("/r/a/b.txt"), Path::new("/r"));
        assert_eq!(path, PathBuf::from("a/b.txt"));
    }

    #[test]
    fn replaces_delivery_targets() {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let stored = folder.path().join("store/out.txt");
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, "made\n").unwrap();
        std::fs::set_permissions(&stored, std::fs::Permissions::from_mode(0o444)).unwrap();
        let tree = folder.path().join("store/db");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/a.txt"), "a\n").unwrap();
        let deliver = |location: &Path, target: &str, mode| {
            let delivery = Delivery {
                location: location.to_string_lossy().into_owned(),
                target: folder.path().join(target).to_string_lossy().into_owned(),
                mode,
                overwrite: true,
            };
            LocalFiles.deliver(&delivery).expect("delivers");
            folder.path().join(target)
        };
        let copied = deliver(&stored, "results/out.txt", DeliveryMode::Copy);
        assert_eq!(std::fs::read_to_string(&copied).unwrap(), "made\n");
        let mode = std::fs::metadata(&copied).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o644,
            "a copy of a read-only store file is writable"
        );
        // A second delivery to the same target replaces the first.
        let linked = deliver(&stored, "results/out.txt", DeliveryMode::Link);
        assert_eq!(std::fs::read_link(&linked).unwrap(), stored);
        let relative = deliver(&stored, "results/rel.txt", DeliveryMode::RelativeLink);
        assert_eq!(
            std::fs::read_link(&relative).unwrap(),
            PathBuf::from("../store/out.txt")
        );
        let tree_copy = deliver(&tree, "results/db", DeliveryMode::HardLink);
        assert_eq!(
            std::fs::read_to_string(tree_copy.join("sub/a.txt")).unwrap(),
            "a\n"
        );
    }

    #[test]
    fn keeps_stored_folders() {
        for mode in [
            DeliveryMode::Copy,
            DeliveryMode::Link,
            DeliveryMode::RelativeLink,
            DeliveryMode::HardLink,
        ] {
            for link in [DeliveryMode::Link, DeliveryMode::RelativeLink] {
                let folder = tempfile::tempdir().unwrap();
                let stored = |run: &str| folder.path().join(format!("store/runs/{run}/1/1/work"));
                for run in ["old", "new"] {
                    std::fs::create_dir_all(stored(run).join("out/sub")).unwrap();
                    std::fs::write(stored(run).join("out/x.tsv"), run).unwrap();
                    std::fs::write(stored(run).join("out/sub/a.txt"), run).unwrap();
                }
                let results = folder.path().join("results");
                let deliver = |run: &str, name: &str, target: &str, mode| {
                    let delivery = Delivery {
                        location: stored(run).join(name).to_string_lossy().into_owned(),
                        target: results.join(target).to_string_lossy().into_owned(),
                        mode,
                        overwrite: true,
                    };
                    LocalFiles.deliver(&delivery).expect("delivers");
                };
                let read = |path: PathBuf| std::fs::read_to_string(path).expect("reads");
                // A folder, then the files inside it, as one task gives them.
                deliver("old", "out", "out", link);
                for name in ["out/x.tsv", "out/sub/a.txt"] {
                    deliver("old", name, name, mode);
                    assert_eq!(read(stored("old").join(name)), "old", "{mode:?} {name}");
                    assert_eq!(read(results.join(name)), "old", "{mode:?} {name}");
                    let real = results.join(name).canonicalize().unwrap();
                    let own = real.starts_with(results.canonicalize().unwrap());
                    let copies = matches!(mode, DeliveryMode::Copy | DeliveryMode::HardLink);
                    assert_eq!(own, copies, "{mode:?} {name}");
                }
                // A later run gives only files, while the folder still links to the old run.
                for (name, target) in [
                    ("out/sub/a.txt", "out/sub/a.txt"),
                    ("out/x.tsv", "out/y.tsv"),
                    ("out/x.tsv", "out/more/x.tsv"),
                ] {
                    deliver("new", name, target, mode);
                    assert_eq!(read(results.join(target)), "new", "{mode:?} {target}");
                }
                assert_eq!(read(results.join("out/x.tsv")), "old", "{mode:?}");
                assert_eq!(read(stored("old").join("out/sub/a.txt")), "old", "{mode:?}");
                let kept = std::fs::read_dir(stored("old").join("out")).unwrap();
                assert_eq!(kept.count(), 2, "{mode:?}: nothing goes into the old run");
            }
        }
    }

    #[test]
    fn overlapping_unfolds_keep() {
        let folder = tempfile::tempdir().unwrap();
        let stored = folder.path().join("store/runs/old/1/1/work/out");
        std::fs::create_dir_all(&stored).unwrap();
        for number in 0..100 {
            std::fs::write(stored.join(format!("old{number}")), "old").unwrap();
        }
        std::fs::write(folder.path().join("new"), "new").unwrap();
        for round in 0..50 {
            let results = folder.path().join(format!("results{round}"));
            std::fs::create_dir(&results).unwrap();
            std::os::unix::fs::symlink(&stored, results.join("out")).unwrap();
            let start = std::sync::Barrier::new(4);
            let deliver = |name: &str| {
                let delivery = Delivery {
                    location: folder.path().join("new").to_string_lossy().into_owned(),
                    target: results
                        .join("out")
                        .join(name)
                        .to_string_lossy()
                        .into_owned(),
                    mode: DeliveryMode::Copy,
                    overwrite: true,
                };
                start.wait();
                LocalFiles.deliver(&delivery).unwrap();
            };
            std::thread::scope(|scope| {
                for name in ["a", "b", "c", "d"] {
                    scope.spawn(move || deliver(name));
                }
            });
            let count = std::fs::read_dir(results.join("out")).unwrap().count();
            assert_eq!(count, 104, "round {round}");
        }
        assert_eq!(std::fs::read_dir(&stored).unwrap().count(), 100);
    }

    #[test]
    fn preserves_directory_aliases() {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let source = folder.path().join("source");
        std::fs::create_dir_all(source.join("sub")).unwrap();
        std::fs::write(source.join("sub/member"), "nested\n").unwrap();
        std::os::unix::fs::symlink("sub", source.join("alias")).unwrap();

        for (name, mode) in [
            ("copy", DeliveryMode::Copy),
            ("hard-link", DeliveryMode::HardLink),
        ] {
            let target = folder.path().join(name);
            LocalFiles
                .deliver(&Delivery {
                    location: source.to_string_lossy().into_owned(),
                    target: target.to_string_lossy().into_owned(),
                    mode,
                    overwrite: true,
                })
                .expect("delivers an alias");
            assert!(
                std::fs::symlink_metadata(target.join("alias"))
                    .unwrap()
                    .is_symlink()
            );
            assert_eq!(
                std::fs::read_link(target.join("alias")).unwrap(),
                PathBuf::from("sub")
            );
            assert_eq!(
                std::fs::read_to_string(target.join("alias/member")).unwrap(),
                "nested\n"
            );
        }
    }

    #[test]
    fn preserves_directory_cycles() {
        let folder = tempfile::tempdir().expect("a temporary directory");
        let source = folder.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("member"), "content\n").unwrap();
        std::os::unix::fs::symlink(".", source.join("cycle")).unwrap();

        for (name, mode) in [
            ("copy", DeliveryMode::Copy),
            ("hard-link", DeliveryMode::HardLink),
        ] {
            let target = folder.path().join(name);
            LocalFiles
                .deliver(&Delivery {
                    location: source.to_string_lossy().into_owned(),
                    target: target.to_string_lossy().into_owned(),
                    mode,
                    overwrite: true,
                })
                .expect("delivers a cycle");
            assert!(
                std::fs::symlink_metadata(target.join("cycle"))
                    .unwrap()
                    .is_symlink()
            );
            assert_eq!(
                std::fs::read_link(target.join("cycle")).unwrap(),
                PathBuf::from(".")
            );
            assert_eq!(
                std::fs::read_to_string(target.join("member")).unwrap(),
                "content\n"
            );
        }
    }
}
