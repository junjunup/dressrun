//! What is different on the stage after the command ran.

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
    pub modified: (i64, i64),
    /// When the file itself or anything about it last changed. Nobody can set this at will.
    touched: (i64, i64),
    inode: u64,
}

impl Entry {
    fn new(meta: &fs::Metadata) -> Entry {
        let kind = match meta.file_type() {
            t if t.is_dir() => Kind::Folder,
            t if t.is_symlink() => Kind::Link,
            t if t.is_file() => Kind::File,
            _ => Kind::Other,
        };
        Entry {
            kind,
            size: if kind == Kind::File { meta.len() } else { 0 },
            mode: meta.mode() & 0o7777,
            modified: (meta.mtime(), meta.mtime_nsec()),
            touched: (meta.ctime(), meta.ctime_nsec()),
            inode: meta.ino(),
        }
    }

    /// What is at `path` now, if anything.
    pub fn at(path: &Path) -> Option<Entry> {
        fs::symlink_metadata(path).ok().as_ref().map(Entry::new)
    }

    /// Whether this is most likely the same content. A copy has the same date as the original.
    pub fn same_content(&self, other: &Entry) -> bool {
        self.kind == other.kind && self.size == other.size && self.modified == other.modified
    }
}

/// All that is on the stage, sorted by path.
pub struct Snapshot(Vec<(PathBuf, Entry)>);

impl Snapshot {
    pub fn iter(&self) -> impl Iterator<Item = &(PathBuf, Entry)> {
        self.0.iter()
    }

    pub fn get(&self, path: &Path) -> Option<&Entry> {
        let i = self.0.binary_search_by(|(p, _)| p.as_path().cmp(path)).ok()?;
        Some(&self.0[i].1)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.get(path).is_some()
    }

    /// What is below `path`.
    pub fn below<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a (PathBuf, Entry)> {
        let start = self.0.partition_point(|(p, _)| p.as_path() <= path);
        self.0[start..].iter().take_while(move |(p, _)| p.starts_with(path))
    }
}

pub fn snapshot(stage: &Stage) -> Snapshot {
    let mut all = Vec::new();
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
        part.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        part
    });
    all.extend(parts.into_iter().flatten());
    // Quick, as it is made of long sorted parts.
    all.sort_by(|(a, _), (b, _)| a.cmp(b));
    Snapshot(all)
}

/// Add what is in `dir` to `all`. Returns the folders among it.
fn list(dir: &Path, all: &mut impl Extend<(PathBuf, Entry)>) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    let items = fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|item| {
        let meta = item.metadata().ok()?;
        if meta.is_dir() {
            folders.push(item.path());
        }
        Some((item.path(), Entry::new(&meta)))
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
    /// Where it is on the stage.
    pub staged: PathBuf,
    /// What it was before.
    pub old: Option<Entry>,
    /// It is there for real, but was left out of the copy. The command did not know about it.
    pub left_out: bool,
    pub folder: bool,
    pub files: usize,
    pub bytes: u64,
    /// Lines removed (`-`) and added (`+`), for a text file.
    pub lines: Vec<(char, String)>,
}

pub fn compare(stage: &Stage, before: &Snapshot, after: &Snapshot) -> Vec<Change> {
    let mut changes = Vec::new();
    // Both are sorted, and nearly all of it is the same.
    let mut olds = before.iter().peekable();
    let mut gone = Vec::new();
    for (path, new) in after.iter() {
        while let Some(old) = olds.next_if(|(p, _)| p < path) {
            gone.push(old);
        }
        let old = olds.next_if(|(p, _)| p == path).map(|(_, old)| old);
        if old == Some(new) {
            continue;
        }
        let real = stage.real_path(path);
        match old {
            // An empty one stood in for it.
            Some(_) if stage.histories.contains(path) => {}
            Some(old) => {
                // A folder is touched whenever something in it is.
                if old.kind == Kind::Folder && new.kind == Kind::Folder && old.mode == new.mode {
                    continue;
                }
                if let Some(lines) = difference(&real, path, old, new) {
                    let old = Some(old.clone());
                    changes.push(Change { old, ..change(What::Changed, real, path, new, lines) });
                }
            }
            None if path.parent().is_some_and(|p| is_whole(stage, before, after, p)) => {}
            None if new.kind == Kind::Folder && is_shared(stage, path) && after.below(path).next().is_some() => {}
            // It is there for real, but we left it out of the copy.
            None if fs::symlink_metadata(&real).is_ok() => {
                if new.kind != Kind::Folder {
                    let old = Entry::at(&real);
                    changes.push(Change { old, left_out: true, ..change(What::Changed, real, path, new, Vec::new()) });
                }
            }
            None => {
                let mut c = change(What::Added, real, path, new, Vec::new());
                if new.kind == Kind::Folder {
                    (c.files, c.bytes) = total(after, path);
                } else if new.kind == Kind::File {
                    c.lines = diff("", &read(path, new).unwrap_or_default());
                }
                changes.push(c);
            }
        }
    }
    gone.extend(olds);
    for (path, old) in gone {
        let gone = |p: &Path| before.contains(p) && !after.contains(p);
        if !path.parent().is_some_and(gone) {
            let mut c = change(What::Removed, stage.real_path(path), path, old, Vec::new());
            c.old = Some(old.clone());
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

/// Folders that many programs put something into. What is new in them is reported one by one.
const SHARED: &[&str] = &[
    ".cache",
    ".config",
    ".config/fish",
    ".config/fish/completions",
    ".config/fish/conf.d",
    ".local",
    ".local/bin",
    ".local/lib",
    ".local/share",
    ".local/state",
    "bin",
    "Applications",
    "Library",
    "Library/Application Support",
    "Library/Caches",
    "Library/Fonts",
    "Library/LaunchAgents",
    "Library/Logs",
    "Library/Preferences",
];

fn is_shared(stage: &Stage, path: &Path) -> bool {
    path.strip_prefix(&stage.home).is_ok_and(|rel| SHARED.iter().any(|s| rel == Path::new(s)))
}

/// Whether `path` is a new folder, which is reported as a whole. One that is there for real, but
/// was left out of the copy, is not new.
fn is_whole(stage: &Stage, before: &Snapshot, after: &Snapshot, path: &Path) -> bool {
    !is_shared(stage, path)
        && !before.contains(path)
        && after.get(path).is_some_and(|e| e.kind == Kind::Folder)
        && fs::symlink_metadata(stage.real_path(path)).is_err()
}

fn change(what: What, path: PathBuf, staged: &Path, entry: &Entry, lines: Vec<(char, String)>) -> Change {
    let folder = entry.kind == Kind::Folder;
    let (staged, files) = (staged.to_path_buf(), usize::from(!folder));
    Change { what, path, staged, old: None, left_out: false, folder, files, bytes: entry.size, lines }
}

fn total(all: &Snapshot, path: &Path) -> (usize, u64) {
    let files = all.below(path).filter(|(_, e)| e.kind != Kind::Folder);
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
