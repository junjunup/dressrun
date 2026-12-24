#[cfg(not(target_os = "macos"))]
compile_error!("ontrial only works on macOS. For Linux there is https://github.com/binpash/try");

mod changes;
mod keep;
mod proxy;
mod report;
mod sandbox;
mod script;
mod stage;
mod watch;

use std::ffi::{CStr, OsStr};
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, mem, process, slice, thread};

use keep::Receipts;
use proxy::Proxy;
use report::Report;
use script::Script;
use stage::Stage;
use watch::Watcher;

const HELP: &str = "\
Puts install scripts on trial: see what a command does to your Mac, then keep it or not.

Usage: ontrial [options] <command>
       ontrial list
       ontrial undo [number]

  ontrial 'curl -fsSL https://example.com/install.sh | sh'
  ontrial npm install left-pad

The command runs in a sandbox, with a copy of your home folder. You see what it changed there and
decide: keep just that, or nothing. What you kept is on the list, and can be undone.

Options:
  --full          show everything, however long
  --json          print the report as JSON and do not ask
  --keep          do not ask, keep the changes if that is possible
  --no-ask        do not ask, keep nothing
  --no-network    do not let the command use the network
  -h, --help
  -V, --version

The exit code is that of the command, or 125 if ontrial itself fails.
";

struct Options {
    full: bool,
    json: bool,
    ask: bool,
    keep: bool,
    network: bool,
    command: Vec<String>,
}

fn main() -> ExitCode {
    if env::args_os().nth(1).is_some_and(|a| a == "--strike") {
        return strike();
    }
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["list"] => list(),
        ["undo"] => undo(None),
        ["undo", number] => undo(Some(number)),
        _ => parse(args.into_iter()).and_then(|o| run(&o)),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("ontrial: {message}");
            ExitCode::from(125)
        }
    }
}

/// We start ourselves like this to remove a stage in the background.
fn strike() -> ExitCode {
    let root = env::args_os().nth(2).map(PathBuf::from);
    let home = env::var_os("HOME").and_then(|h| PathBuf::from(h).canonicalize().ok());
    let (Some(root), Some(home)) = (root, home) else { return ExitCode::from(125) };
    if !stage::is_stage(&root, &home) {
        return ExitCode::from(125);
    }
    // The name says whose it is. Now it is ours.
    let mine = root.with_file_name(format!("{}-gone", process::id()));
    stage::strike(if fs::rename(&root, &mine).is_ok() { &mine } else { &root });
    ExitCode::SUCCESS
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut o = Options { full: false, json: false, ask: true, keep: false, network: true, command: Vec::new() };
    while let Some(arg) = args.next() {
        match &*arg {
            "--full" => o.full = true,
            "--json" => o.json = true,
            "--no-ask" => o.ask = false,
            "--keep" => o.keep = true,
            "--no-network" => o.network = false,
            "-h" | "--help" => {
                print!("{HELP}");
                process::exit(0);
            }
            "-V" | "--version" => {
                println!("ontrial {}", env!("CARGO_PKG_VERSION"));
                process::exit(0);
            }
            "--" => {
                o.command = args.collect();
                break;
            }
            _ if arg.starts_with('-') => return Err(format!("unknown option {arg}, see ontrial --help")),
            _ => {
                o.command = std::iter::once(arg).chain(args).collect();
                break;
            }
        }
    }
    if o.command.is_empty() {
        return Err("which command? See ontrial --help".into());
    }
    Ok(o)
}

fn home() -> Result<PathBuf, String> {
    let home = env::var_os("HOME").map(PathBuf::from).and_then(|h| h.canonicalize().ok());
    home.filter(|h| h.parent().is_some()).ok_or("$HOME is not a folder".into())
}

fn run(o: &Options) -> Result<u8, String> {
    let begin = Instant::now();
    let home = home()?;
    let cwd = env::current_dir().and_then(|d| d.canonicalize()).map_err(|e| format!("current folder: {e}"))?;
    check_sandbox()?;

    // The child gets the default behavior back. We have to stay to clean up.
    extern "C" fn stay(_: libc::c_int) {}
    for signal in [libc::SIGINT, libc::SIGQUIT] {
        unsafe { libc::signal(signal, stay as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }

    let shown = shown(&o.command);
    let ui = Ui { on: io::stderr().is_terminal(), color: env::var_os("NO_COLOR").is_none() };
    ui.status(&format!("On trial, with a copy of your home folder: {}", report::clean(&shown)));

    let stage = Stage::build(&home, &cwd).map_err(|e| format!("cannot copy your home folder: {e}"))?;
    let answer = rehearse(o, &stage, shown, cwd, begin).and_then(|report| {
        let choice = present(o, &stage, &report, ui.color)?;
        Ok((report, choice))
    });
    stage.strike();
    let (report, for_real) = answer?;
    if !for_real {
        return Ok(u8::try_from(report.exit).unwrap_or(1));
    }
    let status = match &report.script {
        Some(script) => command(slice::from_ref(&script.line)).status(),
        None => Err(command(&o.command).exec()),
    };
    let status = status.map_err(|e| format!("{}: {e}", o.command[0]))?;
    Ok(u8::try_from(exit_code(status)).unwrap_or(1))
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// Show the report and do with the result what the user wants. Returns whether to run the command
/// for real.
fn present(o: &Options, stage: &Stage, report: &Report, color: bool) -> Result<bool, String> {
    let plan = keep::plan(stage, report);
    let nothing = report.changes.is_empty();
    let kept = if o.keep && !nothing {
        Some(plan.as_ref().map_err(Clone::clone).and_then(|p| keep::keep(stage, report, p)))
    } else {
        None
    };
    if o.json {
        let mut json = report.json();
        json["cannot_keep"] = plan.as_ref().err().map(String::as_str).into();
        json["kept"] = kept.as_ref().and_then(|k| k.as_ref().ok()).copied().into();
        println!("{json:#}");
    } else {
        let terminal = io::stdout().is_terminal();
        print!("\n{}", report.text(terminal && color, columns().filter(|_| terminal), o.full));
        let _ = io::stdout().flush();
    }
    let done = |number: u32| {
        if !o.json {
            println!("Kept. To undo it: ontrial undo {number}")
        }
    };
    match kept {
        Some(Ok(number)) => {
            done(number);
            return Ok(false);
        }
        Some(Err(why)) => return Err(format!("nothing was kept: {why}")),
        None => {}
    }
    if !o.json {
        println!("Your home folder is as it was. This is no malware check: a script can behave while it is watched.");
    }
    let useless = nothing && report.attempts.is_empty() && report.exit == 0;
    if o.json || o.keep || !o.ask || useless || !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return Ok(false);
    }
    let keepable = plan.as_ref().ok().filter(|_| !nothing);
    if let (Err(why), false) = (&plan, nothing) {
        println!("These changes cannot be kept as they are: {why}.");
    }
    let view = if report.script.is_some() { ", v to view the script" } else { "" };
    let question = match keepable {
        Some(_) => format!("Keep these changes? [y/N, r to run it for real instead{view}] "),
        None => format!("Run it for real? [y/N{view}] "),
    };
    loop {
        print!("\n{question}");
        let _ = io::stdout().flush();
        match (answer().as_str(), keepable, &report.script) {
            ("y" | "yes", Some(plan), _) => {
                done(keep::keep(stage, report, plan)?);
                return Ok(false);
            }
            ("y" | "yes", None, _) | ("r", Some(_), _) => return Ok(true),
            // Not with `cat`, as the script may contain codes that control the terminal.
            ("v", _, Some(script)) => _ = Command::new("/usr/bin/less").arg("--").arg(&script.file).status(),
            _ => return Ok(false),
        }
    }
}

/// A line from the keyboard. Ctrl-C is no answer, and so a no.
fn answer() -> String {
    unsafe extern "C" {
        // Have Ctrl-C end the waiting.
        fn siginterrupt(signal: libc::c_int, flag: libc::c_int) -> libc::c_int;
    }
    unsafe { siginterrupt(libc::SIGINT, 1) };
    let mut line = Vec::new();
    let mut byte = 0u8;
    while unsafe { libc::read(libc::STDIN_FILENO, (&raw mut byte).cast(), 1) } == 1 && byte != b'\n' {
        line.push(byte);
    }
    if byte != b'\n' {
        println!();
        return String::new();
    }
    String::from_utf8_lossy(&line).trim().to_ascii_lowercase()
}

/// What was kept, and can be undone.
fn list() -> Result<u8, String> {
    let home = home()?;
    let receipts = Receipts::of(&home);
    let all: Vec<_> = receipts.numbers().into_iter().filter_map(|n| receipts.read(n)).collect();
    if all.is_empty() {
        println!("Nothing was kept so far.");
    }
    for receipt in &all {
        let command = report::clean(&receipt.command);
        let short =
            if command.chars().count() > 90 { command.chars().take(89).chain(['…']).collect() } else { command };
        println!("{:>4}  {}  {short}", receipt.number, date(receipt.seconds));
    }
    Ok(0)
}

fn date(seconds: u64) -> String {
    let mut parts: libc::tm = unsafe { mem::zeroed() };
    let time = seconds as libc::time_t;
    unsafe { libc::localtime_r(&time, &raw mut parts) };
    format!("{}-{:02}-{:02}", parts.tm_year + 1900, parts.tm_mon + 1, parts.tm_mday)
}

fn undo(number: Option<&str>) -> Result<u8, String> {
    let home = home()?;
    let receipts = Receipts::of(&home);
    let number = match number {
        Some(n) => n.parse().map_err(|_| format!("{n} is not a number, see ontrial list"))?,
        None => *receipts.numbers().last().ok_or("nothing was kept so far")?,
    };
    let receipt = receipts.read(number).ok_or(format!("there is no {number}, see ontrial list"))?;
    let color = io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none();
    print!("{}", report::undoing(&receipt, &home, color));
    if io::stdin().is_terminal() {
        print!("\nUndo it? [y/N] ");
        let _ = io::stdout().flush();
        if !matches!(answer().as_str(), "y" | "yes") {
            return Ok(1);
        }
    }
    let (trash, left) = keep::undo(receipt, &home);
    if let Some(trash) = trash {
        println!("What was removed is in {}", trash.display());
    }
    if left.is_empty() {
        println!("Undone.");
        return Ok(0);
    }
    println!("Left as it is:");
    left.iter().for_each(|l| println!("  {}", report::clean(l)));
    Ok(1)
}

fn rehearse(o: &Options, stage: &Stage, shown: String, cwd: PathBuf, begin: Instant) -> Result<Report, String> {
    let tag = format!("ontrial-{}", stage.root.file_name().unwrap_or_default().to_string_lossy());
    let watcher = Watcher::start(&tag);
    let proxy = if o.network { Proxy::start(upstream().as_deref()) } else { None };
    let profile = stage.root.join("profile.sb");
    let rules = sandbox::profile(stage, &tag, o.network, proxy.as_ref().map(|p| p.port));
    fs::write(&profile, rules).map_err(|e| e.to_string())?;
    let (before, ready) = thread::scope(|scope| {
        let before = scope.spawn(|| changes::snapshot(stage));
        let ready = watcher.sync(Duration::from_secs(4));
        (before.join().unwrap(), ready)
    });

    let mut hidden_env = Vec::new();
    let mut sandboxed = |words: &[String]| {
        let real = command(words);
        let mut child = Command::new("/usr/bin/sandbox-exec");
        child.arg("-f").arg(&profile).arg(real.get_program()).args(real.get_args()).current_dir(&stage.cwd);
        hidden_env = set_env(&mut child, stage, proxy.as_ref());
        child
    };
    let mut script = None;
    if let [line] = &*o.command
        && let Some(download) = script::download(line)
    {
        let kept = Script::new(line, download.clone(), script::place(&stage.root));
        let out = fs::File::create(&kept.file).map_err(|e| format!("{}: {e}", kept.file.display()))?;
        let got = sandboxed(&[line[download].into()]).stdout(out).status().is_ok_and(|s| s.success());
        // If it did not work, the command may know better.
        script = Some(kept).filter(|s| got && fs::metadata(&s.file).is_ok_and(|m| m.len() > 0));
    }
    let mut child = sandboxed(script.as_ref().map_or(&*o.command, |s| slice::from_ref(&s.line)));
    if o.json {
        // Keep stdout for the report.
        child.stdout(io::stderr());
    }
    let status = child.status().map_err(|e| format!("sandbox-exec: {e}"))?;

    let left_running = end_leftovers(stage);
    let log_complete = watcher.sync(Duration::from_secs(4)) && ready;
    let (reported, stopped): (Vec<_>, Vec<_>) = watcher.finish().into_iter().partition(|e| e.allowed);
    let attempts = report::attempts(&stage.real_home, &stopped, !status.success());
    let after = changes::snapshot(stage);
    let changes = changes::compare(stage, &before, &after);
    let commands = report::new_commands(stage, &before, &after);
    let notes = report::notes(stage, &changes, &after);
    let (changes, caches) = report::split_caches(&stage.real_home, changes, &notes);
    // Nobody has to wait for these to be taken apart.
    mem::forget((before, after));
    Ok(Report {
        command: shown,
        script,
        exit: exit_code(status),
        seconds: begin.elapsed().as_secs_f64(),
        home: stage.real_home.clone(),
        cwd,
        changes,
        caches,
        notes,
        commands,
        attempts,
        direct: report::direct(&reported),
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
        // Without a proxy nothing may work, and ours takes its place anyway.
        let is_proxy = name.to_string_lossy().to_ascii_lowercase().ends_with("_proxy");
        let secret = is_secret(&name.to_string_lossy()) || !is_proxy && has_login(&value.to_string_lossy());
        if secret && !value.is_empty() {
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
        .env("PWD", &stage.cwd);
    if let Some(proxy) = proxy {
        let url = format!("http://127.0.0.1:{}", proxy.port);
        for name in ["http_proxy", "https_proxy", "HTTP_PROXY", "HTTPS_PROXY"] {
            child.env(name, &url);
        }
        // Newer versions of Node only look at the above if told to.
        child.env("NODE_USE_ENV_PROXY", "1");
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
    let words = ["TOKEN", "SECRET", "PASSW", "PASSPHRASE", "APIKEY", "CREDENTIAL"];
    let parts = ["KEY", "PASS", "PAT", "PWD", "AUTH", "DSN"];
    let part = |p: &str| parts.contains(&p) || p.ends_with("PASS");
    // `PWD` and `OLDPWD` are folders.
    name == "SSH_AUTH_SOCK" || words.iter().any(|w| name.contains(w)) || name != "PWD" && name.split('_').any(part)
}

/// `postgres://me:password@host`, for example.
fn has_login(value: &str) -> bool {
    let login = value.split_once("://").and_then(|(_, rest)| rest.split(['/', '?', '#']).next()?.rsplit_once('@'));
    login.is_some_and(|(login, _)| login.contains(':'))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_variables() {
        for name in ["GH_TOKEN", "GH_PAT", "OPENAI_KEY", "PGPASS", "DB_PASSWORD", "MYSQL_PWD", "npm_config__auth"] {
            assert!(is_secret(name), "{name}");
        }
        for name in ["PATH", "PWD", "OLDPWD", "HOME", "KEYBOARD", "PATTERN", "AUTHOR", "MANPATH", "XPC_FLAGS"] {
            assert!(!is_secret(name), "{name}");
        }
        assert!(has_login("postgres://me:pw@db.example/x") && has_login("https://a:b@c"));
        assert!(!has_login("https://example.com/@me:x") && !has_login("git@example.com:me/x"));
    }
}
