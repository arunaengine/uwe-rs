//! Names the folders where the input files of a WDL task lie, so that files which come from
//! one folder lie together in the task too.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Stands for the work folder in the paths that a task sees, as each executor picks its own.
/// The task puts the real path in its place as it starts, so its cache key stays the same.
pub const WORK: &str = "/uwe-work";

/// Sets `here` to what takes the place of `/uwe-work/` in Bash: the folder where a task starts,
/// or nothing, for relative paths, when a command could not hold its path without quotes.
pub const HERE: &str = "case $PWD in *[![:alnum:]._/+@%:=,-]*) here=;; *) here=$PWD/;; esac\n";

/// The numbered folders of the input files of one task.
#[derive(Default)]
pub struct Places {
    /// The source folder of each, and the sources of the files in it by their names.
    folders: Vec<(String, HashMap<String, String>)>,
}

impl Places {
    /// The folder, like `inputs/0`, of the file or directory `name` that comes from `source`:
    /// the one of the files beside it, unless another file has its name there.
    pub fn folder(&mut self, source: &str, name: &str) -> String {
        let source = plain(source);
        let parent = parent(&source);
        let found = self.folders.iter().position(|(from, files)| {
            *from == parent && files.get(name).is_none_or(|known| *known == source)
        });
        let index = found.unwrap_or_else(|| {
            self.folders.push((parent, HashMap::new()));
            self.folders.len() - 1
        });
        let files = &mut self.folders[index].1;
        files.insert(name.to_owned(), source);
        format!("inputs/{index}")
    }
}

/// A local path without `.` and `..` parts, so that one folder has one name; an address as it
/// is.
fn plain(source: &str) -> String {
    if source.contains("://") {
        return source.trim_end_matches('/').to_owned();
    }
    let mut path = PathBuf::new();
    for part in Path::new(source).components() {
        match part {
            Component::ParentDir => drop(path.pop()),
            part => path.push(part),
        }
    }
    path.to_string_lossy().into_owned()
}

/// The folder that a file comes from. The runner of a lowered task copies outputs to
/// `.wdl/out/<output>/<number>`, with `-<checksum>` for a folder below the work folder.
fn parent(source: &str) -> String {
    let folder = source.rsplit_once('/').map_or("", |(folder, _)| folder);
    match folder.rsplit_once("/.wdl/out/") {
        Some((work, copy)) => match copy.rsplit_once('-') {
            Some((_, checksum)) => format!("{work}-{checksum}"),
            None => work.to_owned(),
        },
        None => folder.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::Places;

    /// The folders of files by their sources, in order.
    fn folders(sources: &[&str]) -> Vec<String> {
        let mut places = Places::default();
        (sources.iter())
            .map(|source| {
                let name = source.trim_end_matches('/').rsplit('/').next();
                places.folder(source, name.unwrap_or_default())
            })
            .collect()
    }

    #[test]
    fn parents_share_folders() {
        let local = folders(&["/a/x.bam", "/b/x.bam", "/b/x.bai", "/a/x.bai", "/a/d/"]);
        assert_eq!(
            local,
            ["inputs/0", "inputs/1", "inputs/1", "inputs/0", "inputs/0"]
        );
        let spelled = folders(&[
            "/a/x.bam",
            "/a/./x.bai",
            "/a//b/../x.csi",
            "/a/b/../../x.fa",
        ]);
        assert_eq!(spelled, ["inputs/0", "inputs/0", "inputs/0", "inputs/1"]);
        let remote = folders(&["s3://b/a/x.bam", "s3://b/x.bam", "s3://b/a/x.bai"]);
        assert_eq!(remote, ["inputs/0", "inputs/1", "inputs/0"]);
    }

    #[test]
    fn names_stay_apart() {
        let copied = folders(&[
            "/run/.wdl/out/bam/000001/x.bam",
            "/run/x.bai",
            "/run/.wdl/out/bam/000002-17/x.bam",
            "/run/.wdl/out/bai/000003-17/x.bai",
            "/run/.wdl/out/more/000004/x.bam",
            "/run/.wdl/out/bam/000001/x.bam",
        ]);
        let numbers = [0, 0, 1, 1, 2, 0].map(|number| format!("inputs/{number}"));
        assert_eq!(copied, numbers);
    }
}
