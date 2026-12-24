//! The rules the command runs under, in the language of macOS's own sandbox.

use std::collections::BTreeMap;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::{fmt::Write, fs};

use crate::stage::Stage;

/// Programs that get things done outside the sandbox, or as root. A copy of one does not get around
/// this: macOS does not run copies of its own programs that hold special rights.
const HELPERS: &[&str] = &[
    "/bin/launchctl",
    "/usr/bin/osascript",
    "/usr/bin/sudo",
    "/usr/bin/su",
    "/usr/bin/login",
    "/usr/bin/crontab",
    "/usr/bin/at",
    "/usr/bin/batch",
    "/usr/bin/shortcuts",
    "/usr/bin/automator",
    "/usr/bin/tccutil",
    "/usr/bin/tmutil",
    "/usr/sbin/diskutil",
    "/usr/sbin/networksetup",
];

/// The service that holds the clipboard.
pub const CLIPBOARD: &str = "com.apple.pasteboard.1";

/// Marks connections to this Mac itself in the log, which does not say where one goes.
pub const LOCAL: &str = "to this Mac";

/// `tag` ends up in the log next to everything that was stopped. Later rules win. `proxy` is the port
/// of ours, or None if there is none.
pub fn profile(stage: &Stage, tag: &str, network: bool, proxy: Option<u16>) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n");
    let stopped = format!("(with message \"{tag}\")");

    // Everything that is in the folders for temporary files already belongs to someone else. The home
    // folder may be in there as well, and the stage with it.
    let temp = temp_folders();
    let entries = temp.iter().flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten());
    let (around, theirs): (Vec<_>, Vec<_>) = entries.map(|e| e.path()).partition(|p| stage.root.starts_with(p));
    let root = quote(&stage.root);
    let mut theirs = below_any(theirs);
    theirs
        .extend(around.iter().map(|p| format!("(require-all (subpath {}) (require-not (subpath {root})))", quote(p))));
    // - Linking gives a file a second name. If that is on the stage, the file can be written to. Both
    //   names are checked, and one rule has to allow both.
    // - macOS also wants both names to have the same rights in all other respects. That is why these
    //   operations have to have the same rules, or nothing could be linked at all.
    // - Outbound means Unix sockets here. Docker, for one, does anything asked of it through its socket.
    for (operation, all) in [("file-write*", ""), ("file-link", ""), ("network-outbound", " (remote unix-socket)")] {
        let _ = writeln!(p, "(deny {operation} {stopped}{all})");
        let _ = writeln!(p, "(allow {operation} (subpath {root}) {})", subpaths(&temp));
        for rule in &theirs {
            let _ = writeln!(p, "(deny {operation} {stopped} {rule})");
        }
    }
    p.push_str("(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n");
    p.push_str(
        "(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\")\n  \
         (literal \"/dev/ptmx\") (literal \"/dev/dtracehelper\") (regex #\"^/dev/(ttys|fd/)\"))\n",
    );

    if !stage.secrets.is_empty() {
        let _ = writeln!(p, "(deny file-read-data {stopped} {})", subpaths(&stage.secrets));
    }

    for operation in ["user-preference-write", "appleevent-send", "lsopen", "signal"] {
        let _ = writeln!(p, "(deny {operation} {stopped})");
    }
    p.push_str("(allow signal (target same-sandbox))\n");
    let _ = writeln!(p, "(deny mach-lookup {stopped} (global-name \"{CLIPBOARD}\"))");
    let helpers: String = HELPERS.iter().map(|h| format!(" (literal {})", quote(h.as_ref()))).collect();
    let _ = writeln!(p, "(deny process-exec {stopped}{helpers})");

    if network {
        // Not every program asks the proxy. Have the log tell about the others.
        let _ = writeln!(p, "(allow network-outbound (with report) {stopped} (remote ip))");
        let local = format!("(with message \"{tag} {LOCAL}\") (remote ip \"localhost:*\")");
        let _ = writeln!(p, "(allow network-outbound (with report) {local})");
        if let Some(port) = proxy {
            let _ = writeln!(p, "(allow network-outbound (remote ip \"localhost:{port}\"))");
        }
    } else {
        let _ = writeln!(p, "(deny network-outbound {stopped} (remote ip))");
    }
    p
}

/// Shared folders for temporary files, where the command may add files but not touch others.
fn temp_folders() -> Vec<PathBuf> {
    let user = [libc::_CS_DARWIN_USER_TEMP_DIR, libc::_CS_DARWIN_USER_CACHE_DIR].map(|name| {
        let mut buf = [0u8; 1024];
        let len = unsafe { libc::confstr(name, buf.as_mut_ptr().cast(), buf.len()) };
        let path = CStr::from_bytes_until_nul(&buf).ok().filter(|_| len > 0)?;
        fs::canonicalize(OsStr::from_bytes(path.to_bytes())).ok()
    });
    let shared = ["/private/tmp", "/private/var/tmp"].map(|p| Some(PathBuf::from(p)));
    shared.into_iter().chain(user).flatten().collect()
}

/// Whether a path is in one of the folders for temporary files.
pub fn is_temporary(path: &Path) -> bool {
    ["/private/tmp", "/private/var/tmp", "/private/var/folders"].iter().any(|t| path.starts_with(t))
}

/// Rules just strict enough to stop something and have it logged with `tag`.
pub fn canary_profile(tag: &str) -> String {
    format!("(version 1)\n(allow default)\n(deny file-write* (with message \"{tag}\"))\n")
}

/// Rules that match all of `paths` and what is below them. There can be thousands in the folders for
/// temporary files. One rule each would take the sandbox a second to digest, so they are put into
/// regular expressions that share common beginnings. Those may not be long.
fn below_any(mut paths: Vec<PathBuf>) -> Vec<String> {
    const MAX: usize = 900;
    let plain = |p: &PathBuf| {
        let simple = |b: &u8| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\') || *b == b' ';
        let bytes = p.as_os_str().as_bytes();
        bytes.len() < MAX / 4 && bytes.iter().all(simple)
    };
    paths.sort();
    let (plain, odd): (Vec<_>, Vec<_>) = paths.into_iter().partition(plain);
    let mut rules: Vec<String> = odd.iter().map(|p| format!("(subpath {})", quote(p))).collect();
    let mut tree = Tree::default();
    let mut regex = String::new();
    for path in &plain {
        let mut larger = tree.clone();
        larger.add(path.as_os_str().as_bytes());
        let text = larger.regex();
        if text.len() > MAX {
            rules.push(format!("(regex #\"^{regex}\")"));
            larger = Tree::default();
            larger.add(path.as_os_str().as_bytes());
            regex = larger.regex();
        } else {
            regex = text;
        }
        tree = larger;
    }
    if !regex.is_empty() {
        rules.push(format!("(regex #\"^{regex}\")"));
    }
    rules
}

/// Strings by their first byte, and so on.
#[derive(Clone, Default)]
struct Tree {
    next: BTreeMap<u8, Tree>,
    end: bool,
}

impl Tree {
    fn add(&mut self, text: &[u8]) {
        match text {
            [] => self.end = true,
            [first, rest @ ..] => self.next.entry(*first).or_default().add(rest),
        }
    }

    fn regex(&self) -> String {
        let mut ways: Vec<String> = Vec::new();
        if self.end {
            ways.push("(/|$)".into());
        }
        for (byte, tree) in &self.next {
            let escape = if br".^$|()[]{}*+?".contains(byte) { "\\" } else { "" };
            ways.push(format!("{escape}{}{}", *byte as char, tree.regex()));
        }
        if ways.len() == 1 { ways.remove(0) } else { format!("({})", ways.join("|")) }
    }
}

fn subpaths(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| format!("(subpath {})", quote(p))).collect::<Vec<_>>().join(" ")
}

fn quote(path: &Path) -> String {
    format!("\"{}\"", path.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_share_regular_expressions() {
        let rules = |names: &[&str]| below_any(names.iter().map(PathBuf::from).collect());
        assert_eq!(rules(&["/t/a.b", "/t/a"]), [r#"(regex #"^/t/a((/|$)|\.b(/|$))")"#]);
        assert_eq!(rules(&["/t/\u{e9}"]), ["(subpath \"/t/\u{e9}\")"]);
        let many: Vec<_> = (0..2000).map(|i| format!("/t/{}", i * 7919)).collect();
        let many = rules(&many.iter().map(|s| &**s).collect::<Vec<_>>());
        assert!(many.len() > 1 && many.iter().all(|r| r.len() < 1000));
    }

    #[test]
    fn a_path_cannot_end_its_quotes() {
        assert_eq!(quote(Path::new(r#"/a") (allow x"\b"#)), r#""/a\") (allow x\"\\b""#);
    }
}
