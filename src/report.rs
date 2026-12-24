//! Says what the command would have done.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::{env, fs};

use serde_json::{Value, json};

use crate::changes::{Change, Entry, Kind, Snapshot, What};
use crate::keep::{self, Receipt, Step};
use crate::proxy::Host;
use crate::sandbox::{CLIPBOARD, is_temporary};
use crate::script::Script;
use crate::stage::Stage;
use crate::watch::Event;

/// Lists are cut here unless `--full` is given.
const MAX_ITEMS: usize = 15;
const MAX_LINES: usize = 12;

pub struct Report {
    pub command: String,
    /// What the command downloaded and ran, if it is of that kind.
    pub script: Option<Script>,
    pub exit: i32,
    /// From start to report, not only the command.
    pub seconds: f64,
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub changes: Vec<Change>,
    /// Changes in folders for caches.
    pub caches: Vec<Change>,
    /// Paths with a meaning beyond themselves, such as `.zshrc`, and that meaning.
    pub notes: Notes,
    pub commands: Vec<NewCommand>,
    pub attempts: Vec<Attempt>,
    /// None if they could not be watched.
    pub hosts: Option<Vec<Host>>,
    /// Connections that did not go through our proxy.
    pub direct: Vec<Direct>,
    pub left_running: Vec<String>,
    pub hidden_env: Vec<String>,
    pub cwd_read_only: bool,
    /// Whether the log told us everything that was stopped.
    pub log_complete: bool,
}

pub struct NewCommand {
    pub name: String,
    /// The command of that name there is today.
    pub existing: Option<PathBuf>,
}

/// Something the sandbox stopped.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct Attempt {
    pub action: &'static str,
    pub target: String,
    pub programs: BTreeSet<String>,
}

/// All we know about a connection that did not go through our proxy.
#[derive(Debug, PartialEq, Eq)]
pub struct Direct {
    pub port: String,
    /// To this Mac.
    pub local: bool,
    pub programs: BTreeSet<String>,
}

const SHELL: &str = "runs in every new shell";
const LOGIN: &str = "starts when you log in";
const GIT: &str = "applies to all your repositories";
const AGENT: &str = "steers your AI agent";
const REPLACED: &str = "replaces the one you have";
const HIDDEN: &str = "contains programs, in a folder for caches";

fn note(rel: &Path) -> Option<&'static str> {
    let shell = [
        ".zshrc",
        ".zprofile",
        ".zshenv",
        ".zlogin",
        ".zlogout",
        ".bash_logout",
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".profile",
        ".config/fish/config.fish",
    ];
    let agent = [
        ".claude.json",
        ".claude/settings.json",
        ".claude/CLAUDE.md",
        ".codex/config.toml",
        ".codex/AGENTS.md",
        ".cursor/mcp.json",
    ];
    let is = |list: &[&str]| list.iter().any(|p| rel == Path::new(p));
    let in_folder = |folder: &str| rel.starts_with(folder) && rel != Path::new(folder);
    let in_custom = rel.parent() == Some(Path::new(".oh-my-zsh/custom")) && rel.extension().is_some_and(|e| e == "zsh");
    if is(&shell) || in_folder(".config/fish/conf.d") || in_custom {
        Some(SHELL)
    } else if in_folder("Library/LaunchAgents") {
        Some(LOGIN)
    } else if is(&[".gitconfig", ".config/git/config"]) {
        Some(GIT)
    } else if is(&agent) || in_folder(".claude/skills") {
        Some(AGENT)
    } else {
        None
    }
}

fn is_cache(rel: &Path) -> bool {
    [".cache", "Library/Caches", "Library/Logs", ".npm/_cacache", ".npm/_logs"].iter().any(|c| rel.starts_with(c))
}

/// Take the changes to caches out of the list, unless there is something to say about them.
pub fn split_caches(home: &Path, changes: Vec<Change>, notes: &Notes) -> (Vec<Change>, Vec<Change>) {
    let cache = |c: &Change| c.path.strip_prefix(home).is_ok_and(is_cache) && !notes.contains_key(&c.path);
    let (caches, rest) = changes.into_iter().partition(cache);
    (rest, caches)
}

pub type Notes = BTreeMap<PathBuf, &'static str>;

pub fn notes(stage: &Stage, changes: &[Change], after: &Snapshot) -> Notes {
    let mut notes = Notes::new();
    let program = |e: &Entry| e.kind == Kind::File && e.mode & 0o111 != 0;
    for change in changes {
        let Ok(rel) = change.path.strip_prefix(&stage.real_home) else { continue };
        let staged = stage.home.join(rel);
        let entry = after.get(&staged);
        if is_cache(rel) && (entry.is_some_and(program) || after.below(&staged).any(|(_, e)| program(e))) {
            notes.insert(change.path.clone(), HIDDEN);
        }
        let in_bin = rel.parent().is_some_and(|p| p.ends_with("bin"));
        if change.what == What::Changed && entry.is_some_and(|e| program(e) || e.kind == Kind::Link && in_bin) {
            notes.insert(change.path.clone(), REPLACED);
        }
        if let Some(note) = note(rel) {
            notes.insert(change.path.clone(), note);
        }
        if change.folder && change.what == What::Added {
            for (path, entry) in after.below(&staged) {
                let inner = path.strip_prefix(&stage.home).unwrap_or(path);
                if let Some(note) = note(inner).filter(|_| entry.kind != Kind::Folder) {
                    notes.insert(stage.real_home.join(inner), note);
                }
            }
        }
    }
    notes
}

/// Programs that were put into a `bin` folder.
pub fn new_commands(stage: &Stage, before: &Snapshot, after: &Snapshot) -> Vec<NewCommand> {
    let mut commands: Vec<NewCommand> = Vec::new();
    for (path, entry) in after.iter() {
        let Ok(rel) = path.strip_prefix(&stage.home) else { continue };
        let in_bin = path.parent().is_some_and(|p| p.ends_with("bin")) && rel.components().count() <= 3;
        if !in_bin || before.contains(path) || fs::symlink_metadata(stage.real_path(path)).is_ok() {
            continue;
        }
        let runs = match entry.kind {
            Kind::File => entry.mode & 0o111 != 0,
            Kind::Link => fs::metadata(path).is_ok_and(|m| m.is_file()),
            _ => false,
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()).filter(|_| runs) else { continue };
        if !commands.iter().any(|c| c.name == name) {
            commands.push(NewCommand { name: name.into(), existing: which(name) });
        }
    }
    commands
}

fn which(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// Programs try to update shared temporary files, such as those of `xcrun`, and do without. That is
/// only of interest if the command `failed`.
pub fn attempts(home: &Path, stopped: &[Event], failed: bool) -> Vec<Attempt> {
    let mut all: BTreeMap<(&str, String), BTreeSet<String>> = BTreeMap::new();
    for s in stopped {
        let path = Path::new(&s.target);
        let action = match &*s.operation {
            _ if is_temporary(path) && !path.starts_with(home) && !failed => continue,
            _ if path.starts_with("/dev") => continue,
            "file-write-unlink" => "delete",
            op if op.starts_with("file-write") => "write",
            "file-link" | "forbidden-link-priv" => "link to",
            op if op.starts_with("file-read") => "read",
            "process-exec" => "run",
            "user-preference-write" => "change the settings of",
            "appleevent-send" => "control",
            "lsopen" => "open an app or a web page",
            "signal" => "signal another program",
            "network-outbound" => "connect to",
            "mach-lookup" if s.target == CLIPBOARD => "use the clipboard",
            _ => "do",
        };
        let target = match action {
            "run" => path.file_name().map_or(s.target.clone(), |n| n.to_string_lossy().into_owned()),
            "signal another program" | "use the clipboard" => String::new(),
            // This one names the link as well.
            _ if s.operation == "forbidden-link-priv" => s.target.split(" /").next().unwrap_or_default().into(),
            _ => s.target.clone(),
        };
        all.entry((action, target)).or_default().insert(s.program.clone());
    }
    all.into_iter().map(|((action, target), programs)| Attempt { action, target, programs }).collect()
}

pub fn direct(reported: &[Event]) -> Vec<Direct> {
    let mut all: BTreeMap<(bool, String), BTreeSet<String>> = BTreeMap::new();
    for e in reported.iter().filter(|e| e.operation == "network-outbound") {
        let port = e.target.rsplit(':').next().unwrap_or_default().to_string();
        all.entry((e.local, port)).or_default().insert(e.program.clone());
    }
    all.into_iter().map(|((local, port), programs)| Direct { port, local, programs }).collect()
}

impl Report {
    /// A path as people write it.
    pub fn short(&self, path: &Path) -> String {
        match path.strip_prefix(&self.home) {
            Ok(rel) => format!("~/{}", clean(&rel.to_string_lossy())),
            Err(_) => clean(&path.to_string_lossy()),
        }
    }

    pub fn json(&self) -> Value {
        let path = |p: &Path| p.to_string_lossy().into_owned();
        let change = |c: &Change| {
            json!({
                "change": match c.what { What::Added => "added", What::Changed => "changed", What::Removed => "removed" },
                "path": path(&c.path),
                "folder": c.folder,
                "files": c.files,
                "bytes": c.bytes,
                "lines": c.lines.iter().map(|(sign, line)| format!("{sign}{line}")).collect::<Vec<_>>(),
            })
        };
        json!({
            "command": self.command,
            "exit": self.exit,
            "seconds": (self.seconds * 100.0).round() / 100.0,
            "script": self.script.as_ref().and_then(|s| s.text().ok()),
            "changes": self.changes.iter().map(change).collect::<Vec<_>>(),
            "caches": self.caches.iter().map(change).collect::<Vec<_>>(),
            "notes": self.notes.iter().map(|(p, note)| json!({ "path": path(p), "note": note })).collect::<Vec<_>>(),
            "commands": self.commands.iter().map(|c| json!({
                "name": c.name, "existing": c.existing.as_deref().map(path),
            })).collect::<Vec<_>>(),
            "stopped": self.attempts.iter().map(|a| json!({
                "action": a.action, "target": a.target, "programs": a.programs,
            })).collect::<Vec<_>>(),
            "stopped_complete": self.log_complete,
            "hosts": self.hosts.as_ref().map(|hosts| hosts.iter().map(|h| json!({
                "name": h.name, "bytes": h.bytes,
            })).collect::<Vec<_>>()),
            "direct_connections": self.direct.iter().map(|d| json!({
                "port": d.port, "this_mac": d.local, "programs": d.programs,
            })).collect::<Vec<_>>(),
            "left_running": self.left_running,
            "hidden_env": self.hidden_env,
            "cwd_read_only": self.cwd_read_only,
        })
    }

    /// `columns` is the width of the terminal, if it is one.
    pub fn text(&self, color: bool, columns: Option<usize>, full: bool) -> String {
        let mut out = Text {
            out: String::new(),
            color,
            columns: columns.filter(|_| !full),
            home: self.home.to_string_lossy().into_owned(),
            cwd: self.cwd.clone(),
        };
        let max = if full { usize::MAX } else { MAX_ITEMS };

        let verdict = if self.exit == 0 { String::new() } else { format!(", exit code {}", self.exit) };
        out.line(&[(BOLD, "Tried on a copy"), (DIM, &format!(" in {:.1}s{verdict}", self.seconds))]);

        if self.changes.is_empty() && self.caches.is_empty() {
            out.title("It changed no files");
        } else {
            out.title("It changed");
        }
        // What matters most comes first, and what there is something to say about is never cut.
        let noted = |c: &Change| self.notes.range(c.path.clone()..).next().is_some_and(|(p, _)| p.starts_with(&c.path));
        let mut changes: Vec<_> = self.changes.iter().collect();
        changes.sort_by_key(|c| (!noted(c), c.what == What::Added));
        let shown = max.max(changes.iter().filter(|c| noted(c)).count());
        let width = changes.iter().take(shown).map(|c| out.path(&c.path).chars().count() + usize::from(c.folder));
        let width = width.max().unwrap_or(0).clamp(20, 48);
        for change in changes.iter().take(shown) {
            self.change(&mut out, change, width, full);
        }
        out.more(changes.len(), shown);
        if full {
            self.caches.iter().for_each(|c| self.change(&mut out, c, width, full));
        } else if !self.caches.is_empty() {
            let added = self.caches.iter().filter(|c| c.what != What::Removed);
            let (files, size) = added.fold((0, 0), |(n, size), c| (n + c.files, size + c.bytes));
            let size = format!("{}, {}", count(files, "file"), bytes(size));
            out.line(&[(GREEN, "  + "), (PLAIN, &format!("{:width$}", "caches")), (DIM, &format!("  {size}"))]);
        }

        if !self.commands.is_empty() {
            out.title("New commands");
            let (known, new): (Vec<_>, Vec<_>) = self.commands.iter().take(max).partition(|c| c.existing.is_some());
            if !new.is_empty() {
                let names = new.iter().map(|c| clean(&c.name)).collect::<Vec<_>>().join(", ");
                out.line(&[(PLAIN, &format!("    {names}"))]);
            }
            for c in known {
                let existing = c.existing.as_deref().map(|p| out.path(p)).unwrap_or_default();
                out.line(&[
                    (PLAIN, &format!("    {}", clean(&c.name))),
                    (YELLOW, &format!("  you already have {existing}")),
                ]);
            }
            out.more(self.commands.len(), max);
        }

        if !self.attempts.is_empty() {
            out.title("It tried to, and was stopped");
            for a in self.attempts.iter().take(max) {
                let programs = a.programs.iter().map(|p| clean(p)).collect::<Vec<_>>().join(", ");
                let target = out.path(Path::new(&a.target));
                let what = format!("{} {target}", a.action);
                out.line(&[(RED, "  ! "), (PLAIN, what.trim_end()), (DIM, &format!("  {programs}"))]);
            }
            out.more(self.attempts.len(), max);
        }
        if !self.log_complete {
            out.title("The system log could not be read, so what was stopped may be missing here");
        }

        if !self.left_running.is_empty() {
            out.title("Left running in the background (now ended)");
            for command in self.left_running.iter().take(max) {
                let command: String = clean(command).chars().take(100).collect();
                out.line(&[(YELLOW, "  ! "), (PLAIN, &out.tilde(&command))]);
            }
        }

        let mut hosts = self.hosts.clone().unwrap_or_default();
        if !hosts.is_empty() || !self.direct.is_empty() {
            out.title("It talked to");
            hosts.sort_by_key(|h| std::cmp::Reverse(h.bytes));
            let width = hosts.iter().take(max).map(|h| h.name.chars().count()).max().unwrap_or(0);
            for h in hosts.iter().take(max) {
                let name = format!("    {:width$}", clean(&h.name));
                out.line(&[(PLAIN, &name), (DIM, &format!("  {}", bytes(h.bytes)))]);
            }
            out.more(hosts.len(), max);
            for d in self.direct.iter().take(max) {
                let programs = d.programs.iter().map(|p| clean(p)).collect::<Vec<_>>().join(", ");
                let port = clean(&d.port);
                let what =
                    if d.local { format!("this Mac, port {port}") } else { format!("an unknown host, port {port}") };
                let why = if d.local || self.hosts.is_none() { "" } else { ", which went around ontrial's proxy" };
                out.line(&[(PLAIN, "    "), (YELLOW, &what), (DIM, &format!("  {programs}{why}"))]);
            }
            out.more(self.direct.len(), max);
        }
        if self.hosts.is_none() {
            out.title("The names of the hosts are unknown: your proxy is not an HTTP proxy");
        }

        out.out.push('\n');
        if !self.hidden_env.is_empty() {
            let names = self.hidden_env.iter().map(|n| clean(n)).collect::<Vec<_>>().join(", ");
            out.line(&[(DIM, &format!("Kept from it, as they look secret: {names}"))]);
        }
        if self.cwd_read_only {
            out.line(&[(YELLOW, "This folder is too large to copy, so the command could not write to it.")]);
        }
        if self.exit != 0 {
            out.line(&[(YELLOW, "It failed. For real it may do more than this.")]);
            let hosts = self.hosts.as_ref().is_some_and(|h| !h.is_empty());
            if hosts && self.changes.is_empty() && self.attempts.is_empty() {
                let why = "Some installers ask the system first whether they may write somewhere, and give up if not.";
                out.line(&[(DIM, why)]);
            }
        }
        out.out
    }

    fn change(&self, out: &mut Text, change: &Change, width: usize, full: bool) {
        let (color, sign) = match change.what {
            What::Added => (GREEN, "  + "),
            What::Changed => (YELLOW, "  ~ "),
            What::Removed => (RED, "  - "),
        };
        let name = out.path(&change.path) + if change.folder { "/" } else { "" };
        let of = |sign| change.lines.iter().filter(|(s, _)| *s == sign).count();
        let size = match (change.what, change.folder) {
            (_, true) if change.files == 0 => "empty".into(),
            (_, true) => format!("{}, {}", count(change.files, "file"), bytes(change.bytes)),
            (What::Changed, _) if !change.lines.is_empty() => match (of('+'), of('-')) {
                (added, 0) => format!("{} added", count(added, "line")),
                (0, removed) => format!("{} removed", count(removed, "line")),
                (added, removed) => format!("{} added, {removed} removed", count(added, "line")),
            },
            _ => bytes(change.bytes),
        };
        let note = self.notes.get(&change.path);
        let note_text = note.map(|n| format!("  {n}")).unwrap_or_default();
        out.line(&[
            (color, sign),
            (PLAIN, &format!("{name:width$}")),
            (DIM, &format!("  {size}")),
            (YELLOW, &note_text),
        ]);

        // New files are only shown if they matter by themselves.
        if change.what == What::Changed || note.is_some() || full {
            let max = if full { usize::MAX } else { MAX_LINES };
            for (sign, line) in change.lines.iter().filter(|(_, l)| !l.trim().is_empty()).take(max) {
                let line = clean(line);
                let color = if *sign == '+' { GREEN } else { RED };
                out.line(&[(color, &format!("      {sign} {line}"))]);
            }
            let lines = change.lines.iter().filter(|(_, l)| !l.trim().is_empty()).count();
            if lines > max {
                out.line(&[(DIM, &format!("      … {} more", count(lines - max, "line")))]);
            }
        }
        if change.folder {
            let inside = self.notes.iter().filter(|(p, _)| p.starts_with(&change.path) && **p != change.path);
            // Skills for agents can be many files.
            let (many, few): (Vec<_>, Vec<_>) = inside.partition(|(_, note)| **note == AGENT);
            let max = if full { usize::MAX } else { 5 };
            for (path, note) in few.iter().chain(many.iter().take(max)) {
                out.line(&[(PLAIN, &format!("      {}", out.path(path))), (YELLOW, &format!("  {note}"))]);
            }
            if many.len() > max {
                out.line(&[(DIM, &format!("      … {} more", count(many.len() - max, "file")))]);
            }
        }
    }
}

const PLAIN: &str = "";
const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";

struct Text {
    out: String,
    color: bool,
    columns: Option<usize>,
    home: String,
    cwd: PathBuf,
}

impl Text {
    fn line(&mut self, parts: &[(&str, &str)]) {
        let mut left = self.columns.unwrap_or(usize::MAX);
        for (color, text) in parts.iter().filter(|(_, t)| !t.is_empty()) {
            let length = text.chars().count();
            let cut: String;
            let text = if length > left {
                cut = text.chars().take(left.saturating_sub(1)).chain(['…']).collect();
                &cut
            } else {
                *text
            };
            if left == 0 {
                break;
            }
            left -= length.min(left);
            if self.color && !color.is_empty() {
                let _ = write!(self.out, "\x1b[{color}m{text}\x1b[0m");
            } else {
                self.out.push_str(text);
            }
        }
        while self.out.ends_with(' ') {
            self.out.pop();
        }
        self.out.push('\n');
    }

    fn title(&mut self, text: &str) {
        self.out.push('\n');
        self.line(&[(BOLD, text)]);
    }

    fn more(&mut self, len: usize, max: usize) {
        if len > max {
            self.line(&[(DIM, &format!("    … {} more, see them with --full", len - max))]);
        }
    }

    fn path(&self, path: &Path) -> String {
        // A home folder starts all paths in it anyway.
        if !Path::new(&self.home).starts_with(&self.cwd)
            && let Ok(rel) = path.strip_prefix(&self.cwd)
        {
            return format!("./{}", clean(&rel.to_string_lossy()));
        }
        self.tilde(&clean(&path.to_string_lossy()))
    }

    fn tilde(&self, text: &str) -> String {
        if text == self.home { "~".into() } else { text.replace(&format!("{}/", self.home), "~/") }
    }
}

/// What undoing would do.
pub fn undoing(receipt: &Receipt, home: &Path, color: bool) -> String {
    let home = home.to_string_lossy().into_owned();
    let mut out = Text { out: String::new(), color, columns: None, home, cwd: PathBuf::from("/") };
    out.line(&[(BOLD, &clean(&receipt.command))]);
    out.title("Undoing this would");
    for item in &receipt.items {
        let name = out.path(&item.path) + if item.folder { "/" } else { "" };
        let (color, sign, what) = match (keep::step(item), item.what) {
            (Step::Back, What::Added) if item.folder => {
                let now = keep::count_files(&item.path);
                let more = now.checked_sub(item.files).filter(|n| *n > 0);
                let more = more.map(|n| format!(", {n} of them added since then")).unwrap_or_default();
                (RED, "  - ", format!("remove it: {}{more}", count(now, "file")))
            }
            (Step::Back, What::Added) => (RED, "  - ", "remove it".into()),
            (Step::Back, What::Changed) => (YELLOW, "  ~ ", "put back what was there".into()),
            (Step::Back, What::Removed) => (GREEN, "  + ", "put it back".into()),
            (Step::TakeOut(_), _) => (YELLOW, "  ~ ", "take out the lines it added, and keep later changes".into()),
            (Step::Nothing, _) => (DIM, "    ", "nothing, it is gone already".into()),
            (Step::Leave(why), _) => (YELLOW, "  ! ", format!("leave it: {why}")),
        };
        out.line(&[(color, sign), (PLAIN, &format!("{name:32}")), (DIM, &format!("  {what}"))]);
    }
    out.out
}

/// File names and log lines come from the command. Do not let them control the terminal.
pub fn clean(text: &str) -> String {
    let hidden = |c: char| {
        c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    text.chars()
        .map(|c| {
            if c == '\t' {
                ' '
            } else if hidden(c) {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// As the Finder counts.
fn bytes(n: u64) -> String {
    match n {
        0..1000 => format!("{n} B"),
        1000..1_000_000 => format!("{:.1} KB", n as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.2} GB", n as f64 / 1e9),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_controls_are_defused() {
        assert_eq!(clean("a\x1b[2Jb\tc\u{202e}d"), "a\u{fffd}[2Jb c\u{fffd}d");
    }

    #[test]
    fn long_lines_are_cut_to_the_terminal() {
        let cut = |columns| {
            let mut t = Text { out: String::new(), color: false, columns, home: "/h".into(), cwd: "/c".into() };
            t.line(&[(PLAIN, "abc"), (DIM, "defg")]);
            t.out
        };
        assert_eq!(
            [cut(None), cut(Some(7)), cut(Some(6)), cut(Some(3))],
            ["abcdefg\n", "abcdefg\n", "abcde…\n", "abc\n"]
        );
    }

    #[test]
    fn sizes() {
        assert_eq!([bytes(999), bytes(1500), bytes(58_300_000)], ["999 B", "1.5 KB", "58.3 MB"]);
        assert_eq!([count(1, "file"), count(0, "file")], ["1 file", "0 files"]);
    }

    #[test]
    fn temporary_files_are_not_worth_a_mention() {
        let s = |operation: &str, target: &str| Event {
            allowed: false,
            local: false,
            operation: operation.into(),
            target: target.into(),
            program: "p".into(),
        };
        let stopped = [
            s("file-write-create", "/private/var/folders/x/T/xcrun_db"),
            s("file-write-data", "/opt/a"),
            s("file-write-create", "/opt/a"),
            s("process-exec", "/usr/bin/sudo"),
        ];
        let all = attempts(Path::new("/Users/me"), &stopped, false);
        let all: Vec<_> = all.iter().map(|a| (a.action, &*a.target)).collect();
        assert_eq!(all, [("run", "sudo"), ("write", "/opt/a")]);
        assert_eq!(attempts(Path::new("/Users/me"), &stopped, true).len(), 3);
    }
}
