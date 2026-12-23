//! What is different on the stage after the command ran.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::{fs, io};

use similar::{ChangeTag, TextDiff};

use crate::stage::{Stage, in_parallel};

const MAX_TEXT: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    Link,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    pub size: u64,
    pub mode: u32,
    modified: (i64, i64),
    /// When the file itself or anything about it last changed. Nobody can set this at will.
    touched: (i64, i64),
    inode: u64,
}

/// All that is on the stage, by path.
pub type Snapshot = BTreeMap<PathBuf, Entry>;

pub fn snapshot(stage: &Stage) -> Snapshot {
    let mut all = Snapshot::new();
    let mut folders = Vec::new();
    // Two levels one by one, the many folders below them in parallel.
    let mut top = vec![stage.home.clone()];
    top.extend(stage.project.iter().map(|(_, copy)| copy.clone()));
    for _ in 0..2 {
        folders = top.iter().flat_map(|dir| list(dir, &mut all)).collect();
        top.clone_from(&folders);
    }
    let parts = in_parallel(folders, |folder| {
        let (mut part, mut stack) = (Vec::new(), vec![folder]);
        while let Some(dir) = stack.pop() {
            stack.extend(list(&dir, &mut part));
        }
        part
    });
    all.extend(parts.into_iter().flatten());
    all
}

/// Add what is in `dir` to `all`. Returns the folders among it.
fn list(dir: &Path, all: &mut impl Extend<(PathBuf, Entry)>) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    let items = fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|item| {
        let meta = item.metadata().ok()?;
        let kind = match meta.file_type() {
            t if t.is_dir() => Kind::Folder,
            t if t.is_symlink() => Kind::Link,
            t if t.is_file() => Kind::File,
            _ => Kind::Other,
        };
        if kind == Kind::Folder {
            folders.push(item.path());
        }
        let entry = Entry {
            kind,
            size: if kind == Kind::File { meta.len() } else { 0 },
            mode: meta.mode() & 0o7777,
            modified: (meta.mtime(), meta.mtime_nsec()),
            touched: (meta.ctime(), meta.ctime_nsec()),
            inode: meta.ino(),
        };
        Some((item.path(), entry))
    });
    all.extend(items);
    folders
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Added,
    Changed,
    Removed,
}

#[derive(Debug)]
pub struct Change {
    pub what: What,
    /// Where it would be for real.
    pub path: PathBuf,
    pub folder: bool,
    pub files: usize,
    pub bytes: u64,
    /// Lines removed (`-`) and added (`+`), for a text file.
    pub lines: Vec<(char, String)>,
}

pub fn compare(stage: &Stage, before: &Snapshot, after: &Snapshot) -> Vec<Change> {
    let mut changes = Vec::new();
    for (path, new) in after {
        let old = before.get(path);
        if old == Some(new) {
            continue;
        }
        let real = stage.real_path(path);
        match old {
            Some(old) => {
                // A folder is touched whenever something in it is.
                if old.kind == Kind::Folder && new.kind == Kind::Folder && old.mode == new.mode {
                    continue;
                }
                if let Some(lines) = difference(&real, path, old, new) {
                    changes.push(change(What::Changed, real, new, lines));
                }
            }
            None if path.parent().is_some_and(|p| is_whole(stage, before, after, p)) => {}
            // It is there for real, but we left it out of the copy.
            None if fs::symlink_metadata(&real).is_ok() => {
                if new.kind != Kind::Folder {
                    changes.push(change(What::Changed, real, new, Vec::new()));
                }
            }
            None => {
                let mut c = change(What::Added, real, new, Vec::new());
                if new.kind == Kind::Folder {
                    (c.files, c.bytes) = total(after, path);
                } else if new.kind == Kind::File {
                    c.lines = diff("", &read(path, new).unwrap_or_default());
                }
                changes.push(c);
            }
        }
    }
    for (path, old) in before {
        let gone = |p: &Path| before.contains_key(p) && !after.contains_key(p);
        if gone(path) && !path.parent().is_some_and(gone) {
            let mut c = change(What::Removed, stage.real_path(path), old, Vec::new());
            if old.kind == Kind::Folder {
                (c.files, c.bytes) = total(before, path);
            }
            changes.push(c);
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    for c in &mut changes {
        for (_, line) in &mut c.lines {
            *line = stage.real_text(line);
        }
    }
    changes
}

/// Whether `path` is a new folder, which is reported as a whole. One that is there for real, but
/// was left out of the copy, is not new.
fn is_whole(stage: &Stage, before: &Snapshot, after: &Snapshot, path: &Path) -> bool {
    !before.contains_key(path)
        && after.get(path).is_some_and(|e| e.kind == Kind::Folder)
        && fs::symlink_metadata(stage.real_path(path)).is_err()
}

fn change(what: What, path: PathBuf, entry: &Entry, lines: Vec<(char, String)>) -> Change {
    let folder = entry.kind == Kind::Folder;
    Change { what, path, folder, files: usize::from(!folder), bytes: entry.size, lines }
}

/// What is below `path`.
pub fn below<'a>(all: &'a Snapshot, path: &'a Path) -> impl Iterator<Item = (&'a PathBuf, &'a Entry)> {
    all.range::<Path, _>((Bound::Excluded(path), Bound::Unbounded)).take_while(move |(p, _)| p.starts_with(path))
}

fn total(all: &Snapshot, path: &Path) -> (usize, u64) {
    let files = below(all, path).filter(|(_, e)| e.kind != Kind::Folder);
    files.fold((0, 0), |(n, bytes), (_, e)| (n + 1, bytes + e.size))
}

/// The changed lines, or None if the file is the same as before after all.
fn difference(real: &Path, staged: &Path, old: &Entry, new: &Entry) -> Option<Vec<(char, String)>> {
    if (old.kind, new.kind) == (Kind::Link, Kind::Link) {
        return (fs::read_link(real).ok() != fs::read_link(staged).ok()).then(Vec::new);
    }
    if (old.kind, new.kind) != (Kind::File, Kind::File) {
        return Some(Vec::new());
    }
    // The original may have changed in the meantime. Then there is nothing to compare with.
    let meta = fs::metadata(real).ok();
    let original = meta.is_some_and(|m| (m.mtime(), m.mtime_nsec()) == old.modified && m.len() == old.size);
    if !original {
        return Some(Vec::new());
    }
    if old.mode == new.mode && old.size == new.size && same(real, staged).unwrap_or(false) {
        return None;
    }
    match (read(real, old), read(staged, new)) {
        (Some(old), Some(new)) => Some(diff(&old, &new)),
        _ => Some(Vec::new()),
    }
}

fn same(a: &Path, b: &Path) -> io::Result<bool> {
    use io::Read;
    let (mut a, mut b) = (io::BufReader::new(fs::File::open(a)?), io::BufReader::new(fs::File::open(b)?));
    let (mut x, mut y) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            return Ok(b.read(&mut y)? == 0);
        }
        if b.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

fn read(path: &Path, entry: &Entry) -> Option<String> {
    let text = (entry.size <= MAX_TEXT).then(|| fs::read(path).ok()).flatten()?;
    String::from_utf8(text).ok().filter(|t| !t.contains('\0'))
}

fn diff(old: &str, new: &str) -> Vec<(char, String)> {
    let diff = TextDiff::from_lines(old, new);
    let lines = diff.iter_all_changes().filter_map(|c| {
        let sign = match c.tag() {
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
            ChangeTag::Equal => return None,
        };
        Some((sign, c.value().trim_end_matches(['\n', '\r']).to_string()))
    });
    lines.collect()
}
