//! Names the folders where the input files of a WDL task lie, so that files which come from
//! one folder lie together in the task too.
// Copyright (c) 2026 The uwe Contributors
// SPDX-License-Identifier: MIT or Apache-2.0

use std::collections::HashMap;
use std::path::Path;

use workflow_graph::files::address_path;

/// Stands for the work folder in the paths that a task sees, as each executor picks its own.
/// The task puts the real path in its place as it starts, so its cache key stays the same.
/// Nobody writes this path by chance, it needs no quotes, and it is short for long commands.
pub const WORK: &str = "/@uwe@";

/// Holds the input files in the work folder, apart from a folder `inputs` that a command makes.
pub const STAGED: &str = ".wdl/inputs/";

/// Sets `uwe_here` to what takes the place of `/@uwe@/` in Bash: the folder where a task starts,
/// or nothing, for relative paths, when a command could not hold its path without quotes.
pub const HERE: &str =
    "case $PWD in *[![:alnum:]._/+@%:=,-]*) uwe_here=;; *) uwe_here=$PWD/;; esac\n";

/// The numbered folders of the input files of one task.
#[derive(Default)]
pub struct Places {
    /// The source folder of each, and the sources of the files in it by their names.
    folders: Vec<(String, HashMap<String, String>)>,
}

impl Places {
    /// The folder, like `.wdl/inputs/0`, of the file or directory `name` that comes from `source`:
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
        format!("{STAGED}{index}")
    }
}

/// A local path in the real place of its folder, as only the file system knows where `..`
/// leads after a link; an address, or a path whose folder is not here, as it is.
fn plain(source: &str) -> String {
    let source = source.trim_end_matches('/');
    let path = Path::new(source);
    let folder = path.parent().and_then(|folder| folder.canonicalize().ok());
    match (folder, path.file_name()) {
        (Some(folder), Some(name)) => folder.join(name).to_string_lossy().into_owned(),
        _ => source.to_owned(),
    }
}

/// The folder that a file comes from. The runner of a lowered task copies outputs to
/// `.wdl/out/<output>/<number>`, with `-<checksum>` for a folder below the work folder.
fn parent(source: &str) -> String {
    let path = address_path(source);
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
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
            [0, 1, 1, 0, 0].map(|number| format!(".wdl/inputs/{number}"))
        );
        let remote = folders(&["s3://b/a/x.bam", "s3://b/x.bam", "s3://b/a/x.bai"]);
        assert_eq!(
            remote,
            [0, 1, 0].map(|number| format!(".wdl/inputs/{number}"))
        );
    }

    #[test]
    fn versions_stay_apart() {
        let mut places = Places::default();
        let mut folder = |source: &str, name: &str| places.folder(source, name);
        assert_eq!(
            folder("s3://b/x.bam?version=1&node=p/q", "x.bam"),
            ".wdl/inputs/0"
        );
        assert_eq!(folder("s3://b/x.bai?version=2", "x.bai"), ".wdl/inputs/0");
        assert_eq!(folder("s3://b/x.bam?version=3", "x.bam"), ".wdl/inputs/1");
    }

    #[test]
    fn links_name_folders() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let at = |path: &str| root.path().join(path).to_string_lossy().into_owned();
        for folder in ["data/sub", "other/deep"] {
            std::fs::create_dir_all(at(folder)).expect("makes a folder");
        }
        std::os::unix::fs::symlink(at("other/deep"), at("data/link")).expect("links");
        // `data/link/..` is `other`, so the second file is not the first.
        let sources = [
            at("data/x.bam"),
            at("data/link/../x.bam"),
            at("data/./x.bai"),
            at("data/sub/../x.csi"),
            at("other/x.bai"),
            at("none/../x.fa"),
        ];
        let found = folders(&sources.each_ref().map(String::as_str));
        let numbers = [0, 1, 0, 0, 1, 2].map(|number| format!(".wdl/inputs/{number}"));
        assert_eq!(found, numbers);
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
        let numbers = [0, 0, 1, 1, 2, 0].map(|number| format!(".wdl/inputs/{number}"));
        assert_eq!(copied, numbers);
    }
}
