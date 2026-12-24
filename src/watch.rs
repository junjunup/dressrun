//! Reads from the system log what the sandbox stopped, or was told to report.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{fs, thread};

use crate::sandbox::{LOCAL, canary_profile};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Event {
    /// Reported, but not stopped.
    pub allowed: bool,
    /// A connection to this Mac.
    pub local: bool,
    /// `file-write-create`, for example.
    pub operation: String,
    /// The path, or whatever else the operation was about.
    pub target: String,
    pub program: String,
}

pub struct Watcher {
    log: Option<Child>,
    seen: Arc<Mutex<Vec<Event>>>,
    profile: String,
}

const CANARY: &str = "ontrial-canary-";

impl Watcher {
    pub fn start(tag: &str) -> Watcher {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut log = Command::new("/usr/bin/log")
            .args(["stream", "--style", "ndjson", "--predicate"])
            .arg(format!("sender == \"Sandbox\" AND eventMessage CONTAINS \"{tag}\""))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok();
        if let Some(out) = log.as_mut().and_then(|l| l.stdout.take()) {
            let seen = seen.clone();
            thread::spawn(move || {
                for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                    let Ok(event) = serde_json::from_slice::<serde_json::Value>(&line) else { continue };
                    if let Some(event) = event["eventMessage"].as_str().and_then(parse) {
                        seen.lock().unwrap().push(event);
                    }
                }
            });
        }
        Watcher { log, seen, profile: canary_profile(tag) }
    }

    /// The log runs a little behind. Do something forbidden and wait for it to show up; then
    /// everything before it has shown up as well. Returns false if it never does.
    pub fn sync(&self, patience: Duration) -> bool {
        let begin = Instant::now();
        let mut round = 0;
        while self.log.is_some() && begin.elapsed() < patience {
            round += 1;
            let nanos = begin.elapsed().as_nanos();
            // At the top of the file system, which nobody can write to anyway.
            let canary = format!("/{CANARY}{round}-{nanos}");
            let touch = Command::new("/usr/bin/sandbox-exec")
                .args(["-p", &self.profile])
                .args(["/usr/bin/touch", &canary])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            debug_assert!(fs::metadata(&canary).is_err());
            if touch.is_err() {
                return false;
            }
            let sent = Instant::now();
            while sent.elapsed() < Duration::from_millis(400) {
                if self.seen.lock().unwrap().iter().any(|s| s.target == canary) {
                    return true;
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        false
    }

    pub fn finish(mut self) -> Vec<Event> {
        self.stop();
        let mut all = std::mem::take(&mut *self.seen.lock().unwrap());
        all.retain(|s| !s.target.contains(CANARY));
        all.sort();
        all.dedup();
        all
    }

    fn stop(&mut self) {
        if let Some(mut log) = self.log.take() {
            let _ = log.kill();
            let _ = log.wait();
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `Sandbox: touch(123) deny(1) file-write-create /a path` or
/// `Sandbox: curl(123) allow network-outbound remote:*:443`, and our tag on the next line.
fn parse(message: &str) -> Option<Event> {
    let (line, tag) = message.split_once('\n').unwrap_or((message, ""));
    let line = line.strip_prefix("Sandbox: ")?;
    let denied = line.split_once(" deny(").and_then(|(who, what)| Some((who, what.split_once(") ")?.1)));
    let (who, what) = denied.or_else(|| line.split_once(") allow "))?;
    let (program, _pid) = who.rsplit_once('(')?;
    let (operation, target) = what.split_once(' ').unwrap_or((what, ""));
    Some(Event {
        allowed: denied.is_none(),
        local: tag.contains(LOCAL),
        operation: operation.trim_end_matches('*').into(),
        target: target.into(),
        program: program.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_messages() {
        let s = parse("Sandbox: touch(12) deny(1) file-write-create /a b/c (d)\ntag\nmore").unwrap();
        assert_eq!((&*s.program, &*s.operation, &*s.target), ("touch", "file-write-create", "/a b/c (d)"));
        let s = parse("Sandbox: My App (x)(9) deny(1) process-exec* /usr/bin/sudo\ntag").unwrap();
        assert_eq!((&*s.program, &*s.operation, &*s.target), ("My App (x)", "process-exec", "/usr/bin/sudo"));
        let s = parse("Sandbox: open(9) deny(1) lsopen\ntag").unwrap();
        assert_eq!((&*s.operation, &*s.target, s.allowed), ("lsopen", "", false));
        let s = parse("Sandbox: curl(9) allow network-outbound remote:*:443\ntag to this Mac\nmore").unwrap();
        assert_eq!((&*s.program, &*s.target, s.allowed, s.local), ("curl", "remote:*:443", true, true));
        assert_eq!(parse("something else"), None);
    }
}
