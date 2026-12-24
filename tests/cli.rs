//! Every test has its own home folder. `Home::run` checks after each rehearsal that it is as before.

use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use serde_json::Value;

struct Home(PathBuf);

type State = BTreeMap<PathBuf, (u32, i64, i64, Vec<u8>)>;

impl Home {
    fn new() -> Home {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!("ontrial-test-{}-{}", process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let dir = env::temp_dir().canonicalize().unwrap().join(name);
        fs::create_dir(&dir).unwrap();
        Home(dir)
    }

    fn write(&self, path: &str, text: &str) -> &Home {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self
    }

    fn command(&self, cwd: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ontrial"));
        command
            .env("HOME", &self.0)
            .env("SHELL", "/bin/bash")
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .current_dir(self.0.join(cwd))
            .stdin(Stdio::null());
        for name in ["http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env_remove(name);
        }
        command
    }

    fn state(&self) -> State {
        let (mut all, mut stack) = (State::new(), vec![self.0.clone()]);
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let (path, meta) = (entry.path(), entry.metadata().unwrap());
                if path.ends_with("Library/Caches") || path == self.0.join("Library") {
                    if !path.ends_with("Caches") {
                        stack.push(path);
                    }
                    continue;
                }
                let data = if meta.is_dir() {
                    stack.push(path.clone());
                    Vec::new()
                } else if meta.is_symlink() {
                    fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
                } else {
                    fs::read(&path).unwrap_or_default()
                };
                all.insert(path, (meta.mode(), meta.mtime(), meta.mtime_nsec(), data));
            }
        }
        all
    }

    fn output(&self, cwd: &str, args: &[&str]) -> Output {
        let before = self.state();
        let output = self.command(cwd).args(args).output().unwrap();
        assert!(before == self.state(), "the home folder was changed");
        // That happens in the background.
        let stages = || fs::read_dir(self.0.join("Library/Caches/ontrial")).unwrap().count();
        let begin = Instant::now();
        while stages() > 0 {
            assert!(begin.elapsed() < Duration::from_secs(10), "the stage was not removed");
            thread::sleep(Duration::from_millis(10));
        }
        output
    }

    fn run_in(&self, cwd: &str, script: &str) -> Report {
        let output = self.output(cwd, &["--json", script]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let json = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| panic!("{e}: {stderr}"));
        Report { json, stderr, home: format!("{}/", self.0.display()) }
    }

    fn run(&self, script: &str) -> Report {
        self.run_in("", script)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Report {
    json: Value,
    stderr: String,
    home: String,
}

impl Report {
    /// `added .foo`, for example.
    fn changes(&self) -> Vec<String> {
        let changes = self.json["changes"].as_array().unwrap().iter();
        let path = |c: &Value| c["path"].as_str().unwrap().replace(&self.home, "");
        changes.map(|c| format!("{} {}", c["change"].as_str().unwrap(), path(c))).collect()
    }

    fn lines(&self, change: usize) -> Vec<&str> {
        self.json["changes"][change]["lines"].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect()
    }

    /// `write /opt/a`, for example.
    fn stopped(&self) -> Vec<String> {
        assert_eq!(self.json["stopped_complete"], true, "the log could not be read");
        let all = self.json["stopped"].as_array().unwrap().iter();
        let text = |s: &Value, key: &str| s[key].as_str().unwrap().replace(&self.home, "~/");
        all.map(|s| format!("{} {}", text(s, "action"), text(s, "target")).trim().to_string()).collect()
    }
}

#[test]
fn an_installer() {
    let home = Home::new();
    home.write(".zshrc", "alias l=ls\n");
    let r = home.run(
        "mkdir -p ~/.foo/bin && echo x > ~/.foo/bin/foo && chmod +x ~/.foo/bin/foo && cp ~/.foo/bin/foo ~/.foo/bin/git
         echo \"export PATH=$HOME/.foo/bin:\\$PATH\" >> ~/.zshrc; mkdir -p ~/.cache/foo; echo 1234 > ~/.cache/foo/a",
    );
    assert_eq!(r.changes(), ["added .foo", "changed .zshrc"]);
    assert_eq!((&r.json["changes"][0]["files"], &r.json["changes"][0]["bytes"]), (&2.into(), &4.into()));
    // The line has the path it would have for real.
    assert_eq!(r.lines(1), [format!("+export PATH={}.foo/bin:$PATH", r.home)]);
    assert_eq!(r.json["notes"][0]["note"], "runs in every new shell");
    assert_eq!(r.json["caches"][0]["files"], 1);
    assert_eq!(r.json["commands"][0]["name"], "foo");
    assert_eq!(r.json["commands"][0]["existing"], Value::Null);
    assert_eq!(r.json["commands"][1]["existing"], "/usr/bin/git");
    assert!(r.stopped().is_empty());
}

#[test]
fn removed_replaced_and_untouched_files() {
    let home = Home::new();
    home.write("a", "1\n")
        .write("b", "1\n")
        .write("c", "1\n")
        .write("d/e", "1\n")
        .write("d/f", "1\n")
        .write("g", "1\n");
    let r = home.run("rm a; rm -r d; touch b; echo 1 > c; chmod +x g; ln -s c l");
    assert_eq!(r.changes(), ["removed a", "removed d", "changed g", "added l"]);
    assert_eq!(r.json["changes"][1]["files"], 2);
}

#[test]
fn the_real_home_is_out_of_reach() {
    let home = Home::new();
    home.write("f", "original\n").write("Documents/d", "original\n");
    let real = home.0.display();
    let r = home.run(&format!(
        "echo x >> {real}/f; echo x > {real}/new; rm {real}/f; mv {real}/f moved; chmod 777 {real}/f
         ln {real}/f hard && echo x >> hard; ln -s {real}/f soft; echo x >> soft
         echo x >> ~/Documents/d; echo x > ~/Documents/new; cp -c {real}/f copy; echo x >> copy; true"
    ));
    assert_eq!(r.changes(), ["added copy", "added soft"]);
    let stopped = r.stopped();
    for expected in
        ["write ~/f", "write ~/new", "delete ~/f", "link to ~/f", "write ~/Documents/d", "write ~/Documents/new"]
    {
        assert!(stopped.iter().any(|s| s == expected), "{expected} is not in {stopped:?}");
    }
}

#[test]
fn secrets_cannot_be_read() {
    let home = Home::new();
    home.write(".ssh/id", "S3CRET").write(".config/gh/hosts.yml", "S3CRET").write(".config/other", "fine\n");
    home.write(".npmrc", "registry=https://r.example\n//r.example/:_authToken=S3CRET\n");
    let before = home.state();
    let mut command = home.command("");
    let script = "cat ~/.ssh/id ~/.config/gh/hosts.yml; cat ~/.config/other ~/.npmrc; echo \"[$MY_API_KEY]\"";
    let output = command.env("MY_API_KEY", "S3CRET").args(["--json", script]).output().unwrap();
    assert!(before == home.state());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("fine") && text.contains("registry=") && text.contains("[]"), "{text}");
    assert!(!text.contains("S3CRET"), "{text}");
    let r = Report {
        json: serde_json::from_slice(&output.stdout).unwrap(),
        stderr: String::new(),
        home: format!("{}/", home.0.display()),
    };
    assert_eq!(r.stopped(), ["read ~/.config/gh/hosts.yml", "read ~/.ssh/id"]);
    assert!(r.json["hidden_env"].as_array().unwrap().contains(&"MY_API_KEY".into()));
}

#[test]
fn nothing_gets_done_outside_the_sandbox() {
    let mut victim = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let home = Home::new();
    let r = home.run(&format!(
        "sudo -n true; launchctl list; osascript -e 1; crontab -l; open -g -a TextEdit; diskutil list
         cp /bin/launchctl copy && ./copy list && echo 'the copy works'; echo \"clipboard: [$(pbpaste)]\"
         defaults write com.ontrial.test k v; kill {}; true",
        victim.id()
    ));
    let alive = victim.try_wait().unwrap().is_none();
    let _: Result<(), _> = victim.kill();
    let _ = Child::wait(&mut victim);
    assert!(alive, "the command could end other programs");
    let defaults = Command::new("/usr/bin/defaults").args(["read", "com.ontrial.test"]).output().unwrap();
    assert!(!defaults.status.success(), "the command could change settings");
    assert!(!r.stderr.contains("the copy works"), "{}", r.stderr);
    assert!(r.stderr.contains("clipboard: []"));
    let expected = [
        "change the settings of com.ontrial.test",
        "open an app or a web page",
        "run crontab",
        "run diskutil",
        "run launchctl",
        "run osascript",
        "run sudo",
        "signal another program",
        "use the clipboard",
    ];
    assert_eq!(r.stopped(), expected);
}

/// Docker does anything it is asked to through such a socket.
#[test]
fn local_services_are_out_of_reach() {
    let home = Home::new();
    let listener = UnixListener::bind(home.0.join("s")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let real = home.0.join("s");
    let mut command = home.command("");
    let output = command.args(["--json", &format!("echo hi | nc -U {}", real.display())]).output().unwrap();
    assert!(listener.accept().is_err(), "the command could connect");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["stopped"][0]["action"], "connect to", "{json}");
}

#[test]
fn others_temporary_files_are_safe_and_new_ones_work() {
    let theirs = env::temp_dir().join(format!("ontrial-theirs-{}", process::id()));
    fs::write(&theirs, "original").unwrap();
    let home = Home::new();
    let r = home.run(&format!(
        "rm -f {0}; echo x > {0}; ln {0} ~/hard && echo x > ~/hard
         f=$(mktemp) && echo x > $f && ln $f ~/linked && rm $f && echo works",
        theirs.display()
    ));
    assert_eq!(fs::read_to_string(&theirs).unwrap(), "original");
    fs::remove_file(theirs).unwrap();
    assert!(r.stderr.contains("works"), "{}", r.stderr);
    assert_eq!(r.changes(), ["added linked"]);
}

#[test]
fn a_failure_is_explained() {
    let theirs = env::temp_dir().canonicalize().unwrap().join(format!("ontrial-theirs-too-{}", process::id()));
    fs::write(&theirs, "original").unwrap();
    let home = Home::new();
    let quiet = home.run(&format!("echo x > {}; true", theirs.display()));
    let failed = home.run(&format!("echo x > {}", theirs.display()));
    fs::remove_file(&theirs).unwrap();
    assert!(quiet.stopped().is_empty(), "{:?}", quiet.stopped());
    assert_eq!(failed.stopped(), [format!("write {}", theirs.display())]);
}

#[test]
fn a_project_is_copied_with_its_repository() {
    let home = Home::new();
    home.write("Documents/code/app/.git/HEAD", "x")
        .write("Documents/code/app/sub/a", "1\n")
        .write("Documents/code/lib/b", "1\n");
    let r = home
        .run_in("Documents/code/app/sub", "echo 2 >> a; echo 2 >> ../top; cat ../../lib/b; echo 2 >> ../../lib/b; pwd");
    assert_eq!(r.changes(), ["changed Documents/code/app/sub/a", "added Documents/code/app/top"]);
    assert_eq!(r.stopped(), ["write ~/Documents/code/lib/b"]);
}

#[test]
fn a_project_outside_the_home_folder() {
    let (home, other) = (Home::new(), Home::new());
    other.write("p/a", "1\n");
    let before = other.state();
    let output =
        home.command("").current_dir(other.0.join("p")).args(["--json", "echo 2 > a; echo $PWD > b"]).output().unwrap();
    assert!(before == other.state());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let paths: Vec<_> = json["changes"].as_array().unwrap().iter().map(|c| c["path"].as_str().unwrap()).collect();
    let real = |name: &str| other.0.join("p").join(name).display().to_string();
    assert_eq!(paths, [real("a"), real("b")]);
    assert_eq!(json["changes"][1]["lines"][0], format!("+{}", other.0.join("p").display()));
}

#[test]
fn links_in_the_home_folder_are_not_followed() {
    let (home, other) = (Home::new(), Home::new());
    other.write("config/zshrc", "original\n").write("ssh/id", "S3CRET").write("big/gh/hosts.yml", "S3CRET");
    symlink(other.0.join("config/zshrc"), home.0.join(".zshrc")).unwrap();
    symlink(other.0.join("ssh"), home.0.join(".ssh")).unwrap();
    // Hiding `.config/gh` must not remove it where the link leads.
    symlink(other.0.join("big"), home.0.join(".config")).unwrap();
    let before = other.state();
    let r = home.run("echo x >> ~/.zshrc; cat ~/.ssh/id ~/.config/gh/hosts.yml; rm -rf ~/.config/gh; true");
    assert!(before == other.state());
    assert!(!r.stderr.contains("S3CRET"), "{}", r.stderr);
}

#[test]
fn read_only_folders_can_be_cleaned_up() {
    let home = Home::new();
    home.write("mod/a/b", "1");
    fs::set_permissions(home.0.join("mod/a"), fs::Permissions::from_mode(0o555)).unwrap();
    home.run("mkdir -p x/y; touch x/y/z; chmod 555 x/y");
    fs::set_permissions(home.0.join("mod/a"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn locked_files_can_be_cleaned_up() {
    let home = Home::new();
    home.write("d/locked", "1").write("top", "1");
    let flags = |flag: &str| {
        let files = [home.0.join("d/locked"), home.0.join("top"), home.0.join("d")];
        assert!(Command::new("/usr/bin/chflags").arg(flag).args(files).status().unwrap().success());
    };
    flags("uchg");
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| home.run("cat ~/d/locked")));
    flags("nouchg");
    assert!(r.unwrap().changes().is_empty());
}

#[test]
fn background_programs_are_ended() {
    let home = Home::new();
    let loops = "while :; do sleep 0.2; done";
    // The first mentions the stage, the second only works there.
    let r = home.run(&format!(
        "echo '{loops}' > s; bash ~/s ontrial-test-1 >/dev/null 2>&1 & bash ./s ontrial-test-2 >/dev/null 2>&1 & sleep 1"
    ));
    let left = r.json["left_running"].to_string();
    assert!(left.contains("ontrial-test-1") && left.contains("ontrial-test-2"), "{left}");
    let ps = Command::new("/bin/ps").args(["-xww", "-o", "command="]).output().unwrap();
    let ps = String::from_utf8_lossy(&ps.stdout);
    assert!(!ps.lines().any(|l| l.starts_with("bash") && l.contains("ontrial-test-")), "{ps}");
}

#[test]
fn exit_codes() {
    let home = Home::new();
    assert_eq!(home.output("", &["exit 7"]).status.code(), Some(7));
    assert_eq!(home.output("", &["--", "/usr/bin/false"]).status.code(), Some(1));
    let status = |args: &[&str]| home.command("").args(args).output().unwrap().status.code();
    assert_eq!([status(&[]), status(&["--nope", "x"])], [Some(125), Some(125)]);
}

#[test]
fn no_network() {
    let home = Home::new();
    let output = home.output("", &["--json", "--no-network", "curl -sS -m 5 http://127.0.0.1:9/"]);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(json["stopped"].as_array().unwrap().iter().any(|s| s["action"] == "connect to"), "{json}");
}

#[test]
fn paths_in_the_current_folder_are_short() {
    let home = Home::new();
    home.write("code/app/a", "1\n").write("code/app/sub/b", "1\n");
    let output = home.output("code/app", &["echo 2 > a; echo 2 > sub/b; echo 2 > ~/c"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(["~ ./a ", "~ ./sub/b ", "+ ~/c "].iter().all(|p| text.contains(p)), "{text}");
}

#[test]
fn the_text_report() {
    let home = Home::new();
    home.write(".zshrc", "a\n");
    let output =
        home.output("", &["echo b >> ~/.zshrc; touch /opt/nope; printf x > \"$(printf 'evil\\033[2J')\"; exit 1"]);
    let text = String::from_utf8(output.stdout).unwrap();
    for expected in [
        ", exit code 1",
        "~ ~/.zshrc",
        "+ b",
        "! write /opt/nope",
        "~/evil\u{fffd}[2J",
        "Your home folder is as it was",
    ] {
        assert!(text.contains(expected), "{expected:?} is not in:\n{text}");
    }
    assert!(!text.contains('\x1b'));
    assert!(!Path::new("/opt/nope").exists());
}

#[test]
fn keep_and_undo() {
    let home = Home::new();
    home.write(".zshrc", "a\n").write("old", "1\n").write(".local/bin/x", "1\n");
    let before = home.state();
    let script = "mkdir -p ~/.t/bin; echo \"dir=$HOME/.t\" > ~/.t/conf; ln -s ~/.t/conf ~/.t/bin/link
         echo \"path $HOME/.t/bin\" >> ~/.zshrc; rm ~/old; echo 2 > ~/.local/bin/x; mkdir -p ~/.config/t; echo 1 > ~/.config/t/a";
    let run = |args: &[&str]| home.command("").args(args).output().unwrap();
    assert!(run(&["--keep", script]).status.success());
    let read = |path: &str| fs::read_to_string(home.0.join(path)).unwrap();
    let real = home.0.display();
    assert_eq!(read(".zshrc"), format!("a\npath {real}/.t/bin\n"));
    assert_eq!((read(".t/bin/link"), read(".local/bin/x")), (format!("dir={real}/.t\n"), "2\n".into()));
    assert!(!home.0.join("old").exists());
    assert!(run(&["undo"]).status.success());
    // Folders get a new date when something in them comes and goes.
    let dated = |state: State| -> State {
        let undated = |(path, (mode, a, b, data)): (PathBuf, _)| {
            let folder = path.is_dir();
            (path, if folder { (mode, 0, 0, data) } else { (mode, a, b, data) })
        };
        // The receipts and what was removed are in there.
        state.into_iter().filter(|(path, _)| !path.starts_with(home.0.join("Library"))).map(undated).collect()
    };
    assert!(dated(before) == dated(home.state()), "undoing did not bring back what was there");
}

#[test]
fn undoing_spares_later_changes() {
    let home = Home::new();
    home.write(".zshrc", "a\n").write("b", "1\n");
    let run = |args: &[&str]| home.command("").args(args).output().unwrap();
    assert!(run(&["--keep", "echo new >> ~/.zshrc; echo 2 > ~/b"]).status.success());
    home.write(".zshrc", "a\nnew\nlater\n").write("b", "3\n");
    assert_eq!(run(&["undo", "1"]).status.code(), Some(1));
    let read = |path: &str| fs::read_to_string(home.0.join(path)).unwrap();
    assert_eq!((read(".zshrc"), read("b")), ("a\nlater\n".into(), "3\n".into()));
}

#[test]
fn nothing_is_kept_if_something_was_stopped() {
    let home = Home::new();
    let output = home.output("", &["--keep", "echo 1 > ~/a; touch /opt/nope; true"]);
    assert_eq!(output.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&output.stderr).contains("stopped when it tried to write"));
}

#[test]
fn connections_around_the_proxy_are_reported() {
    let home = Home::new();
    let r = home.run("curl -s --noproxy '*' -m 5 http://127.0.0.1:9/; true");
    assert_eq!(
        (&r.json["direct_connections"][0]["port"], &r.json["direct_connections"][0]["this_mac"]),
        (&"9".into(), &true.into())
    );
}

#[test]
fn startup_files_are_never_cut_from_the_report() {
    let home = Home::new();
    home.write(".zshrc", "a\n");
    let output = home.output("", &["for i in $(seq 1 30); do echo x > ~/.a$i; done; echo b >> ~/.zshrc"]);
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("~/.zshrc") && text.contains("+ b"), "{text}");
}
