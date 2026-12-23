#[cfg(not(target_os = "macos"))]
compile_error!("dressrun only works on macOS. For Linux there is https://github.com/binpash/try");

mod changes;
mod proxy;
mod report;
mod sandbox;
mod stage;
mod watch;

use std::ffi::{CStr, OsStr};
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, mem, process, slice, thread};

use proxy::Proxy;
use report::Report;
use stage::Stage;
use watch::Watcher;

const HELP: &str = "\
See what a command would do to your Mac, before it does it.

Usage: dressrun [options] <command>

  dressrun 'curl -fsSL https://example.com/install.sh | sh'
  dressrun npm install left-pad

The command runs right away, but in a sandbox and with a copy of your home folder. Then you see
what it changed there, and decide whether to run it for real.

Options:
  --full          show everything, however long
  --json          print the report as JSON and do not ask
  --no-ask        do not ask whether to run it for real
  --no-network    do not let the command use the network
  -h, --help
  -V, --version

The exit code is that of the command, or 125 if dressrun itself fails.
";

struct Options {
    full: bool,
    json: bool,
    ask: bool,
    network: bool,
    command: Vec<String>,
}

fn main() -> ExitCode {
    match parse(env::args().skip(1)).and_then(|o| run(&o)) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("dressrun: {message}");
            ExitCode::from(125)
        }
    }
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut o = Options { full: false, json: false, ask: true, network: true, command: Vec::new() };
    while let Some(arg) = args.next() {
        match &*arg {
            "--full" => o.full = true,
            "--json" => o.json = true,
            "--no-ask" => o.ask = false,
            "--no-network" => o.network = false,
            "-h" | "--help" => {
                print!("{HELP}");
                process::exit(0);
            }
            "-V" | "--version" => {
                println!("dressrun {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            "--" => {
                o.command = args.collect();
                break;
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}, see dressrun --help")),
            _ => {
                o.command = std::iter::once(arg).chain(args).collect();
                break;
            }
        }
    }
    if o.command.is_empty() {
        return Err("which command? See dressrun --help".into());
    }
    Ok(o)
}

fn run(o: &Options) -> Result<u8, String> {
    let home = env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok());
    let home = home.filter(|h| h.parent().is_some()).ok_or("$HOME is not a folder")?;
    let cwd = env::current_dir().and_then(|d| d.canonicalize()).map_err(|e| format!("current folder: {e}"))?;
    check_sandbox()?;

    // The child gets the default behavior back. We have to stay to clean up.
    extern "C" fn stay(_: libc::c_int) {}
    for signal in [libc::SIGINT, libc::SIGQUIT] {
        unsafe { libc::signal(signal, stay as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }

    let shown = shown(&o.command);
    let ui = Ui { on: io::stderr().is_terminal(), color: env::var_os("NO_COLOR").is_none() };
    ui.status(&format!("Rehearsing on a copy of your home folder: {}", report::clean(&shown)));

    let stage = Stage::build(&home, &cwd).map_err(|e| format!("cannot copy your home folder: {e}"))?;
    let report = rehearse(o, &stage, shown, cwd);
    // This takes a moment with many files. Show the report in the meantime.
    let cleaning = thread::spawn(move || stage.remove());
    let answer = report.map(|report| present(o, &report, ui.color));
    let _ = cleaning.join();
    let (exit, for_real) = answer?;
    if for_real {
        let error = command(&o.command).exec();
        return Err(format!("{}: {error}", o.command[0]));
    }
    Ok(u8::try_from(exit).unwrap_or(1))
}

/// Returns the exit code and whether to run the command for real.
fn present(o: &Options, report: &Report, color: bool) -> (i32, bool) {
    if o.json {
        println!("{:#}", report.json());
        return (report.exit, false);
    }
    let terminal = io::stdout().is_terminal();
    print!("\n{}", report.text(terminal && color, columns().filter(|_| terminal), o.full));
    let _ = io::stdout().flush();
    let ask = o.ask && terminal && io::stdin().is_terminal();
    (report.exit, ask && confirm("\nRun it for real? [y/N] "))
}

fn rehearse(o: &Options, stage: &Stage, shown: String, cwd: PathBuf) -> Result<Report, String> {
    let tag = format!("dressrun-{}", stage.root.file_name().unwrap_or_default().to_string_lossy());
    let watcher = Watcher::start(&tag);
    let profile = stage.root.join("profile.sb");
    fs::write(&profile, sandbox::profile(stage, &tag, o.network)).map_err(|e| e.to_string())?;
    let proxy = if o.network { Proxy::start(upstream().as_deref()) } else { None };
    let before = changes::snapshot(stage);
    let ready = watcher.sync(Duration::from_secs(4));

    let mut child = Command::new("/usr/bin/sandbox-exec");
    child.arg("-f").arg(&profile);
    let real = command(&o.command);
    child.arg(real.get_program()).args(real.get_args()).current_dir(&stage.cwd);
    let hidden_env = set_env(&mut child, stage, proxy.as_ref());
    if o.json {
        // Keep stdout for the report.
        child.stdout(io::stderr());
    }
    let begin = Instant::now();
    let status = child.status().map_err(|e| format!("sandbox-exec: {e}"))?;
    let seconds = begin.elapsed().as_secs_f64();

    let left_running = end_leftovers(stage);
    let log_complete = watcher.sync(Duration::from_secs(4)) && ready;
    let attempts = report::attempts(&stage.real_home, &watcher.finish(), !status.success());
    let after = changes::snapshot(stage);
    let changes = changes::compare(stage, &before, &after);
    let commands = report::new_commands(stage, &before, &after);
    let (changes, caches) = report::split_caches(&stage.real_home, changes);
    let notes = report::notes(stage, &changes, &after);
    Ok(Report {
        command: shown,
        exit: status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        seconds,
        home: stage.real_home.clone(),
        cwd,
        changes,
        caches,
        notes,
        commands,
        attempts,
        hosts: if o.network { proxy.map(|p| p.hosts()) } else { Some(Vec::new()) },
        left_running: left_running.iter().map(|c| stage.real_text(c)).collect(),
        hidden_env,
        cwd_read_only: stage.cwd_read_only,
        log_complete,
    })
}

/// One argument is a line for the shell, several are a program and its arguments.
fn command(words: &[String]) -> Command {
    if let [line] = words {
        let shell = env::var("SHELL").ok().filter(|s| Path::new(s).is_file());
        let mut command = Command::new(shell.unwrap_or("/bin/sh".into()));
        command.arg("-c").arg(line);
        command
    } else {
        let mut command = Command::new(&words[0]);
        command.args(&words[1..]);
        command
    }
}

fn shown(words: &[String]) -> String {
    if let [line] = words {
        return line.clone();
    }
    let plain = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || "-_./:=@%+,".contains(c));
    let quoted = words.iter().map(|w| if plain(w) { w.clone() } else { format!("'{}'", w.replace('\'', r"'\''")) });
    quoted.collect::<Vec<_>>().join(" ")
}

/// Point the environment to the stage. Returns the names of the variables that were left out.
fn set_env(child: &mut Command, stage: &Stage, proxy: Option<&Proxy>) -> Vec<String> {
    let mut hidden = Vec::new();
    child.env_clear();
    for (name, value) in env::vars_os() {
        if is_secret(&name.to_string_lossy()) && !value.is_empty() {
            hidden.push(name.to_string_lossy().into_owned());
        } else if let Some(text) = value.to_str() {
            child.env(&name, stage.staged_text(text));
        } else {
            child.env(&name, &value);
        }
    }
    child
        .env("HOME", &stage.home)
        .env("CFFIXED_USER_HOME", &stage.home)
        .env("TMPDIR", &stage.tmp)
        .env("PWD", &stage.cwd)
        .env("DRESSRUN", "1");
    if let Some(proxy) = proxy {
        let url = format!("http://127.0.0.1:{}", proxy.port);
        for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            child.env(name, &url);
        }
        child.env_remove("all_proxy").env_remove("ALL_PROXY");
        if env::var_os("no_proxy").or(env::var_os("NO_PROXY")).is_none() {
            child.env("no_proxy", "localhost,127.0.0.1,::1").env("NO_PROXY", "localhost,127.0.0.1,::1");
        }
    }
    hidden.sort();
    hidden
}

fn is_secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let words =
        ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "API_KEY", "APIKEY", "PRIVATE_KEY", "ACCESS_KEY", "CREDENTIAL"];
    name == "SSH_AUTH_SOCK" || words.iter().any(|w| name.contains(w))
}

fn upstream() -> Option<String> {
    let names = ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "http_proxy", "HTTP_PROXY"];
    names.iter().find_map(|n| env::var(n).ok().filter(|v| !v.is_empty()))
}

/// End what the command left running: programs that are on the stage, work there or mention it.
fn end_leftovers(stage: &Stage) -> Vec<String> {
    let find = || -> Vec<(i32, String)> {
        let ps = Command::new("/bin/ps").args(["-xww", "-o", "pid=,command="]).stderr(Stdio::null()).output();
        let list = ps.map(|p| String::from_utf8_lossy(&p.stdout).into_owned()).unwrap_or_default();
        let root = stage.root.to_string_lossy();
        let lines = list.lines().filter_map(|l| l.trim_start().split_once(' '));
        let all = lines.filter_map(|(pid, command)| Some((pid.parse().ok()?, command.trim().to_string())));
        let ours = |(pid, command): &(i32, String)| {
            *pid != process::id() as i32
                && (command.contains(&*root) || places(*pid).iter().any(|p| p.starts_with(&stage.root)))
        };
        all.filter(ours).collect()
    };
    let found = find();
    if found.is_empty() {
        return Vec::new();
    }
    found.iter().for_each(|(pid, _)| unsafe { _ = libc::kill(*pid, libc::SIGTERM) });
    thread::sleep(Duration::from_millis(300));
    find().iter().for_each(|(pid, _)| unsafe { _ = libc::kill(*pid, libc::SIGKILL) });
    found.into_iter().map(|(_, command)| command).collect()
}

/// Where a program is and where it works, as far as we may know.
fn places(pid: i32) -> Vec<PathBuf> {
    let path = |bytes: &[u8]| {
        let path = CStr::from_bytes_until_nul(bytes).ok()?.to_bytes();
        (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
    };
    let mut program = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let mut folders: libc::proc_vnodepathinfo = unsafe { mem::zeroed() };
    let size = size_of_val(&folders) as i32;
    let folder = unsafe {
        libc::proc_pidpath(pid, program.as_mut_ptr().cast(), program.len() as u32);
        libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut folders).cast(), size);
        let text = &folders.pvi_cdir.vip_path;
        slice::from_raw_parts(text.as_ptr().cast::<u8>(), size_of_val(text))
    };
    [path(&program), path(folder)].into_iter().flatten().collect()
}

/// A sandbox cannot be started in a sandbox.
fn check_sandbox() -> Result<(), String> {
    let probe = Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .output()
        .map_err(|e| format!("sandbox-exec: {e}"))?;
    if probe.status.success() {
        return Ok(());
    }
    Err("cannot start a sandbox. Is this already running in one, for example that of an AI agent?".into())
}

/// The width of the terminal.
fn columns() -> Option<usize> {
    let mut size: libc::winsize = unsafe { mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &raw mut size) } == 0;
    (ok && size.ws_col >= 40).then_some(size.ws_col.into())
}

fn confirm(question: &str) -> bool {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().read_line(&mut answer);
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

struct Ui {
    on: bool,
    color: bool,
}

impl Ui {
    fn status(&self, text: &str) {
        match (self.on, self.color) {
            (false, _) => {}
            (true, true) => eprintln!("\x1b[2m{text}\x1b[0m"),
            (true, false) => eprintln!("{text}"),
        }
    }
}
