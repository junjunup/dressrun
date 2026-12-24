//! Keeps the result of a rehearsal: moves what the command made from the stage to the real home
//! folder. A receipt of that is kept too, so it can be undone.
//!
//! Undoing deletes nothing. What it removes goes to the Trash.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::{fs, io, mem, time};

use memchr::memmem;
use serde_json::{Value, json};

use crate::changes::{Change, Entry, Kind, What};
use crate::report::Report;
use crate::stage::{Stage, clone, in_parallel};

/// What has to be done to files on the stage before they can be moved.
#[derive(Default)]
pub struct Plan {
    /// Texts that mention the stage.
    texts: Vec<PathBuf>,
    /// Links that lead to the stage, and where they should lead to.
    links: Vec<(PathBuf, PathBuf)>,
    /// Python's compiled files mention where they are. Python makes them again when they are gone.
    compiled: Vec<PathBuf>,
}

/// Find out whether the result can be kept. If not, says why.
pub fn plan(stage: &Stage, report: &Report) -> Result<Plan, String> {
    if report.exit != 0 {
        return Err("it did not finish".into());
    }
    if !report.log_complete {
        return Err("it is not known whether anything was stopped".into());
    }
    if let Some(a) = report.attempts.iter().find(|a| a.action != "read") {
        return Err(format!("it was stopped when it tried to {}", a.action));
    }
    if !report.left_running.is_empty() {
        return Err("it needs a program to run in the background".into());
    }
    if stage.cwd_read_only {
        return Err("this folder is too large to copy".into());
    }
    for c in &report.changes {
        if c.left_out || stage.altered.contains(&c.staged) {
            return Err(format!("the copy did not have all of {}", report.short(&c.path)));
        }
    }
    let mut plan = Plan::default();
    let new = kept(report).filter(|c| c.what != What::Removed).map(|c| c.staged.clone()).collect();
    for found in in_parallel(files_below(new), |file| look_into(stage, file)) {
        match found {
            Found::Nothing => {}
            Found::Text(path) => plan.texts.push(path),
            Found::Link(path, target) => plan.links.push((path, target)),
            Found::Compiled(path) => plan.compiled.push(path),
            Found::Program(path) => {
                return Err(format!("{} refers to the copy it was made in", report.short(&stage.real_path(&path))));
            }
        }
    }
    Ok(plan)
}

/// All that is moved. A cache that is there for real stays as it is.
fn kept(report: &Report) -> impl Iterator<Item = &Change> {
    report.changes.iter().chain(report.caches.iter().filter(|c| !c.left_out))
}

/// The files and links among `stack` and below.
fn files_below(mut stack: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    while let Some(path) = stack.pop() {
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            stack.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()));
        } else {
            files.push(path);
        }
    }
    files
}

enum Found {
    Nothing,
    Text(PathBuf),
    Link(PathBuf, PathBuf),
    Compiled(PathBuf),
    Program(PathBuf),
}

fn look_into(stage: &Stage, file: PathBuf) -> Found {
    if let Ok(target) = fs::read_link(&file) {
        let real = stage.real_path(&target);
        return match real != target {
            true => Found::Link(file, real),
            false if target.starts_with(&stage.root) => Found::Program(file),
            false => Found::Nothing,
        };
    }
    let Ok(content) = fs::read(&file) else { return Found::Nothing };
    if memmem::find(&content, stage.root.as_os_str().as_bytes()).is_none() {
        Found::Nothing
    } else if file.extension() == Some(OsStr::new("pyc")) {
        Found::Compiled(file)
    } else if !content.contains(&0) && str::from_utf8(&content).is_ok_and(|t| !stage.is_mentioned(&stage.real_text(t)))
    {
        Found::Text(file)
    } else {
        Found::Program(file)
    }
}

/// Move the result to the real home folder. Returns the number of the receipt.
pub fn keep(stage: &Stage, report: &Report, plan: &Plan) -> Result<u32, String> {
    let changes: Vec<&Change> = kept(report).collect();
    for c in &changes {
        let now = Entry::at(&c.path);
        let as_before = match (&c.old, &now) {
            (None, None) => true,
            (Some(old), Some(now)) if old.kind == Kind::Folder => old.kind == now.kind,
            (Some(old), Some(now)) => old.same_content(now),
            _ => false,
        };
        if !as_before {
            return Err(format!("{} changed in the meantime. Nothing was kept", report.short(&c.path)));
        }
    }
    let say = |path: &Path| report.short(&stage.real_path(path));
    for path in &plan.texts {
        rewrite(stage, path).map_err(|e| format!("{}: {e}. Nothing was kept", say(path)))?;
    }
    for (path, target) in &plan.links {
        let done = fs::remove_file(path).and_then(|()| symlink(target, path));
        done.map_err(|e| format!("{}: {e}. Nothing was kept", say(path)))?;
    }
    for path in &plan.compiled {
        let _ = fs::remove_file(path);
    }

    let receipts = Receipts::of(&stage.real_home);
    let (number, folder) = receipts.create().map_err(|e| format!("cannot write a receipt: {e}"))?;
    let mut receipt = Receipt {
        number,
        folder,
        command: report.command.clone(),
        seconds: time::SystemTime::now().duration_since(time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        items: Vec::new(),
    };
    for c in changes {
        // The receipt comes first. Whatever happens then, it is known what was about to be done.
        let done =
            receipt.prepare(c).and_then(|()| receipt.write()).and_then(|()| receipt.items.last().unwrap().place(c));
        if let Err(e) = done {
            let trouble = format!("{}: {e}", report.short(&c.path));
            let (_, left) = undo(receipt, &stage.real_home);
            return Err(if left.is_empty() {
                format!("{trouble}. Nothing was kept")
            } else {
                format!("{trouble}. Could not take back all of it: {}", left.join("; "))
            });
        }
    }
    Ok(number)
}

fn rewrite(stage: &Stage, path: &Path) -> io::Result<()> {
    let (text, meta) = (fs::read_to_string(path)?, fs::metadata(path)?);
    // It may be read-only.
    fs::set_permissions(path, fs::Permissions::from_mode(meta.permissions().mode() | 0o200))?;
    fs::write(path, stage.real_text(&text))?;
    fs::set_permissions(path, meta.permissions())
}

/// Folders with a receipt each, by number.
pub struct Receipts(PathBuf);

impl Receipts {
    pub fn of(home: &Path) -> Receipts {
        Receipts(home.join("Library/Application Support/ontrial"))
    }

    pub fn numbers(&self) -> Vec<u32> {
        let names = fs::read_dir(&self.0).into_iter().flatten().flatten().map(|e| e.file_name());
        let mut numbers: Vec<u32> = names.filter_map(|n| n.to_str()?.parse().ok()).collect();
        numbers.sort_unstable();
        numbers
    }

    fn create(&self) -> io::Result<(u32, PathBuf)> {
        fs::create_dir_all(&self.0)?;
        let number = self.numbers().last().map_or(1, |n| n + 1);
        let folder = self.0.join(number.to_string());
        fs::create_dir(&folder)?;
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700))?;
        Ok((number, folder))
    }

    pub fn read(&self, number: u32) -> Option<Receipt> {
        let folder = self.0.join(number.to_string());
        let json: Value = serde_json::from_slice(&fs::read(folder.join("receipt.json")).ok()?).ok()?;
        Some(Receipt {
            number,
            folder,
            command: json["command"].as_str()?.into(),
            seconds: json["seconds"].as_u64()?,
            items: json["items"].as_array()?.iter().map(Item::from_json).collect::<Option<_>>()?,
        })
    }
}

pub struct Receipt {
    pub number: u32,
    folder: PathBuf,
    pub command: String,
    /// Since 1970.
    pub seconds: u64,
    pub items: Vec<Item>,
}

/// One thing that was added, changed or removed.
pub struct Item {
    pub what: What,
    pub path: PathBuf,
    pub folder: bool,
    pub files: usize,
    /// What was there before.
    backup: Option<PathBuf>,
    /// Folders that had to be made for it.
    made: Vec<PathBuf>,
    /// How a folder's permissions were, if only those changed.
    mode: Option<u32>,
    /// Size and date of the file that was put there.
    size: u64,
    modified: (i64, i64),
    /// Lines that were added to a text, in blocks. None if that is not all that changed.
    blocks: Option<Vec<String>>,
}

impl Item {
    fn json(&self) -> Value {
        json!({
            "what": match self.what { What::Added => "added", What::Changed => "changed", What::Removed => "removed" },
            "path": self.path.to_string_lossy(),
            "folder": self.folder,
            "files": self.files,
            "backup": self.backup.as_ref().map(|p| p.to_string_lossy()),
            "made": self.made.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
            "mode": self.mode,
            "size": self.size,
            "modified": [self.modified.0, self.modified.1],
            "blocks": self.blocks,
        })
    }

    fn from_json(v: &Value) -> Option<Item> {
        let texts =
            |v: &Value| -> Option<Vec<String>> { v.as_array()?.iter().map(|t| t.as_str().map(String::from)).collect() };
        Some(Item {
            what: match v["what"].as_str()? {
                "added" => What::Added,
                "changed" => What::Changed,
                "removed" => What::Removed,
                _ => return None,
            },
            path: v["path"].as_str()?.into(),
            folder: v["folder"].as_bool()?,
            files: v["files"].as_u64()? as usize,
            backup: v["backup"].as_str().map(PathBuf::from),
            made: texts(&v["made"])?.into_iter().map(PathBuf::from).collect(),
            mode: v["mode"].as_u64().map(|m| m as u32),
            size: v["size"].as_u64()?,
            modified: (v["modified"][0].as_i64()?, v["modified"][1].as_i64()?),
            blocks: texts(&v["blocks"]),
        })
    }

    /// Do it.
    fn place(&self, change: &Change) -> io::Result<()> {
        if self.mode.is_some() {
            return fs::set_permissions(&self.path, fs::metadata(&change.staged)?.permissions());
        }
        if self.what == What::Added {
            for folder in &self.made {
                fs::create_dir(folder)?;
            }
        } else if let Some(backup) = &self.backup {
            // A changed file is copied, so that there is no moment without it.
            if self.what == What::Changed && !self.folder && clone(&self.path, backup).is_ok() {
            } else {
                fs::rename(&self.path, backup)?;
            }
        }
        match self.what {
            What::Added => rename_to_new(&change.staged, &self.path),
            What::Changed => fs::rename(&change.staged, &self.path),
            What::Removed => Ok(()),
        }
    }

    /// Whether what was put there is still there as it was.
    fn untouched(&self) -> bool {
        Entry::at(&self.path).is_some_and(|e| {
            (e.kind == Kind::Folder) == self.folder
                && (self.folder || (e.size, e.modified) == (self.size, self.modified))
        })
    }
}

impl Receipt {
    fn prepare(&mut self, c: &Change) -> io::Result<()> {
        let new = Entry::at(&c.staged);
        let both_folders =
            c.old.as_ref().is_some_and(|o| o.kind == Kind::Folder) && c.what == What::Changed && c.folder;
        let made = c.path.ancestors().skip(1).take_while(|p| fs::symlink_metadata(p).is_err());
        let mut made: Vec<PathBuf> = made.map(Path::to_path_buf).collect();
        made.reverse();
        self.items.push(Item {
            what: c.what,
            path: c.path.clone(),
            folder: c.folder,
            files: c.files,
            backup: (c.what != What::Added && !both_folders).then(|| self.folder.join(format!("{}", self.items.len()))),
            made,
            mode: c.old.as_ref().filter(|_| both_folders).map(|o| o.mode),
            size: new.as_ref().map_or(0, |e| e.size),
            modified: new.map_or((0, 0), |e| e.modified),
            blocks: blocks(c),
        });
        Ok(())
    }

    fn write(&self) -> io::Result<()> {
        let json = json!({
            "version": 1,
            "command": self.command,
            "seconds": self.seconds,
            "items": self.items.iter().map(Item::json).collect::<Vec<_>>(),
        });
        let new = self.folder.join("receipt.new");
        fs::write(&new, format!("{json:#}\n"))?;
        fs::rename(new, self.folder.join("receipt.json"))
    }
}

/// Fails if there is something at `to`.
fn rename_to_new(from: &Path, to: &Path) -> io::Result<()> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (from, to) = (c(from)?, c(to)?);
    match unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The lines that were added, if none were removed. Without them the text is as it was.
fn blocks(c: &Change) -> Option<Vec<String>> {
    if c.folder || c.lines.is_empty() || c.lines.iter().any(|(sign, _)| *sign != '+') {
        return None;
    }
    let text = fs::read_to_string(&c.staged).ok()?;
    let old = if c.old.is_some() { fs::read_to_string(&c.path).ok()? } else { String::new() };
    added_blocks(&old, &text)
}

fn added_blocks(old: &str, new: &str) -> Option<Vec<String>> {
    let end = |line: &str| line.trim_end_matches('\n').to_string();
    let mut olds = old.split_inclusive('\n').map(end).peekable();
    let (mut blocks, mut block) = (Vec::new(), String::new());
    for line in new.split_inclusive('\n') {
        if olds.next_if(|o| *o == end(line)).is_none() {
            block.push_str(line);
        } else if !block.is_empty() {
            blocks.push(mem::take(&mut block));
        }
    }
    if !block.is_empty() {
        blocks.push(block);
    }
    olds.next().is_none().then_some(blocks)
}

pub fn count_files(folder: &Path) -> usize {
    files_below(vec![folder.to_path_buf()]).len()
}

/// What undoing would do with one item.
pub enum Step {
    /// Put back what was there, or nothing.
    Back,
    /// It has changed since. Take out only what was added.
    TakeOut(String),
    /// It is gone or as before already.
    Nothing,
    /// It has changed since, in a way that only a person can sort out.
    Leave(&'static str),
}

pub fn step(item: &Item) -> Step {
    let now = Entry::at(&item.path);
    if item.what == What::Removed {
        return if now.is_none() { Step::Back } else { Step::Leave("there is a new one by now") };
    }
    let Some(now) = now else {
        return if item.what == What::Added { Step::Nothing } else { Step::Back };
    };
    if item.mode.is_some() || item.untouched() {
        return Step::Back;
    }
    if item.folder || now.kind != Kind::File {
        return Step::Leave("there is something else by now");
    }
    let taken_out = item.blocks.as_ref().and_then(|blocks| {
        let mut text = fs::read_to_string(&item.path).ok()?;
        for block in blocks {
            let mut found = text.match_indices(block.as_str()).map(|(i, _)| i);
            let (at, more) = (found.next()?, found.next());
            let starts_a_line = at == 0 || text[..at].ends_with('\n');
            if more.is_some() || !starts_a_line {
                return None;
            }
            text.replace_range(at..at + block.len(), "");
        }
        Some(text)
    });
    taken_out.map_or(Step::Leave("it was changed since"), Step::TakeOut)
}

/// Take back what a receipt says. Returns where the things are that were removed, if any, and what
/// could not be taken back. The receipt stays for as long as there is something left.
pub fn undo(mut receipt: Receipt, home: &Path) -> (Option<PathBuf>, Vec<String>) {
    let trash = trash(home, receipt.number);
    let (mut left, mut why_left) = (Vec::new(), Vec::new());
    for (i, item) in mem::take(&mut receipt.items).into_iter().enumerate().rev() {
        let throw = |path: &Path| {
            let name = path.file_name().unwrap_or_default();
            let mut to = trash.join(name);
            if fs::symlink_metadata(&to).is_ok() {
                to = trash.join(format!("{i} {}", name.to_string_lossy()));
            }
            fs::rename(path, to)
        };
        let result = match (step(&item), &item.backup) {
            (Step::Nothing, _) => Ok(()),
            (Step::Leave(why), _) => Err(io::Error::other(why)),
            (Step::TakeOut(text), _) if text.trim().is_empty() && item.what == What::Added => throw(&item.path),
            (Step::TakeOut(text), _) => fs::write(&item.path, text),
            (Step::Back, None) => match item.mode {
                Some(mode) => fs::set_permissions(&item.path, fs::Permissions::from_mode(mode)),
                None if fs::symlink_metadata(&item.path).is_ok() => throw(&item.path),
                None => Ok(()),
            },
            // If keeping it failed half-way, there may be no backup, and what there is is the original.
            (Step::Back, Some(backup)) if fs::symlink_metadata(backup).is_err() => Ok(()),
            (Step::Back, Some(backup)) => {
                let there = fs::symlink_metadata(&item.path).is_ok();
                if there { throw(&item.path) } else { Ok(()) }.and_then(|()| fs::rename(backup, &item.path))
            }
        };
        // Those that are still in use are not empty.
        item.made.iter().rev().for_each(|folder| _ = fs::remove_dir(folder));
        if let Err(e) = result {
            why_left.push(format!("{}: {e}", item.path.display()));
            left.insert(0, item);
        }
    }
    receipt.items = left;
    if receipt.items.is_empty() {
        let _ = fs::remove_dir_all(&receipt.folder);
    } else {
        let _ = receipt.write();
    }
    // Remove it if nothing was put there.
    let used = fs::remove_dir(&trash).is_err();
    (used.then_some(trash), why_left)
}

/// A new folder in the Trash, or next to the receipts if macOS does not let us in there.
fn trash(home: &Path, number: u32) -> PathBuf {
    let folders = [home.join(".Trash"), home.join("Library/Application Support/ontrial/removed")];
    let _ = fs::create_dir_all(&folders[1]);
    let name = |n: u32| if n == 0 { format!("ontrial {number}") } else { format!("ontrial {number} ({n})") };
    let find = |folder: &PathBuf| (0..100).map(|n| folder.join(name(n))).find(|p| fs::create_dir(p).is_ok());
    let found = folders.iter().find_map(find);
    let _ = fs::remove_dir(&folders[1]);
    found.unwrap_or_else(|| folders[1].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn added_lines_can_be_taken_out() {
        let blocks = |old, new| added_blocks(old, new).map(|b| b.join("|"));
        assert_eq!(blocks("a\nb\n", "a\nx\ny\nb\nz\n").unwrap(), "x\ny\n|z\n");
        assert_eq!(blocks("a", "a\nb\n").unwrap(), "b\n");
        assert_eq!(blocks("a\n\nb\n", "a\n\nx\n\nb\n").unwrap(), "x\n\n");
        assert_eq!(blocks("", "a\nb\n").unwrap(), "a\nb\n");
        assert_eq!(blocks("a\nb\n", "a\nc\n"), None);
    }
}
