//! The stage: a stand-in home folder the command can do what it likes to.
//!
//! Files are copied with `clonefile`, so a copy shares its blocks with the original until one of
//! them changes. What is private, too large or not worth copying is linked or left out.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::{env, fs, io, process, thread, time};

/// Folders with more entries than this are linked instead of copied.
const MAX_FOLDER: usize = 40_000;
/// The project the command is run in may be larger.
const MAX_PROJECT: usize = 200_000;

/// Copy a link itself, not what it points to. From `sys/clonefile.h`.
const CLONE_NOFOLLOW: u32 = 1;

/// Personal folders. Looking into them can make macOS ask for permission, so they are only linked.
const PERSONAL: &[&str] = &["Desktop", "Documents", "Downloads", "Movies", "Music", "Pictures", "Public"];

/// Caches start out empty.
const CACHES: &[&str] = &[".cache", ".npm", ".gradle", ".m2", ".ivy2", ".Trash"];

/// Not readable during the rehearsal, relative to the home folder.
const SECRETS: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    ".pgpass",
    ".my.cnf",
    ".pypirc",
    ".git-credentials",
    ".password-store",
    ".vault-token",
    ".env",
    ".boto",
    ".s3cfg",
    ".oci",
    ".config/gh",
    ".config/glab-cli",
    ".config/gcloud",
    ".config/op",
    ".config/doctl",
    ".config/rclone",
    ".config/sops",
    ".config/git/credentials",
    ".terraform.d/credentials.tfrc.json",
    ".gem/credentials",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".gemini/oauth_creds.json",
    "Library/Keychains",
    "Library/Cookies",
    "Library/Mail",
    "Library/Messages",
    "Library/Safari",
    "Library/Containers/com.apple.Safari",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Google/Chrome Beta",
    "Library/Application Support/Google/Chrome Canary",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Firefox",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Arc",
    "Library/Application Support/Vivaldi",
    "Library/Application Support/Chromium",
    "Library/Application Support/com.operasoftware.Opera",
    "Library/Application Support/1Password",
    "Library/Application Support/Bitwarden",
];

/// What was typed before, passwords included. Not readable either, but shells like to have theirs, so
/// they get an empty one.
const HISTORIES: &[&str] =
    &[".bash_history", ".zsh_history", ".python_history", ".node_repl_history", ".psql_history", ".mysql_history"];

pub struct Stage {
    pub root: PathBuf,
    /// Stands in for `real_home`.
    pub home: PathBuf,
    pub tmp: PathBuf,
    pub real_home: PathBuf,
    /// Where the command starts.
    pub cwd: PathBuf,
    /// A project outside the home folder: where it is, and its copy.
    pub project: Option<(PathBuf, PathBuf)>,
    /// The folder the command was started in could not be copied.
    pub cwd_read_only: bool,
    pub secrets: Vec<PathBuf>,
    /// Files on the stage that are not like the original.
    pub altered: Vec<PathBuf>,
    pub histories: Vec<PathBuf>,
}

impl Stage {
    pub fn build(real_home: &Path, cwd: &Path) -> io::Result<Stage> {
        let base = base(real_home);
        fs::create_dir_all(&base)?;
        sweep(&base);
        let nanos = time::SystemTime::now().duration_since(time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let root = base.join(format!("{}-{:04x}", process::id(), nanos & 0xffff));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        let mut stage = Stage {
            home: root.join("home"),
            tmp: root.join("tmp"),
            root,
            real_home: real_home.to_path_buf(),
            cwd: PathBuf::new(),
            project: None,
            cwd_read_only: false,
            secrets: Vec::new(),
            altered: Vec::new(),
            histories: Vec::new(),
        };
        if let Err(e) = stage.fill(cwd) {
            stage.remove();
            return Err(e);
        }
        Ok(stage)
    }

    fn fill(&mut self, cwd: &Path) -> io::Result<()> {
        fs::create_dir(&self.home)?;
        fs::create_dir(&self.tmp)?;
        self.fill_home()?;
        self.hide_secrets()?;
        self.place_cwd(cwd)
    }

    fn fill_home(&mut self) -> io::Result<()> {
        let mut jobs = Vec::new();
        for entry in fs::read_dir(&self.real_home)?.flatten() {
            let name = entry.file_name();
            let (from, to) = (entry.path(), self.home.join(&name));
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            match name.to_str() {
                Some("Library") => {
                    for dir in ["Application Support", "Caches", "Logs", "Preferences"] {
                        fs::create_dir_all(to.join(dir))?;
                    }
                    let agents = from.join("LaunchAgents");
                    if agents.is_dir() {
                        jobs.push((agents, to.join("LaunchAgents")));
                    }
                }
                Some(n) if CACHES.contains(&n) => {
                    if is_dir {
                        fs::create_dir(to)?;
                    }
                }
                Some(n) if PERSONAL.contains(&n) || SECRETS.contains(&n) => symlink(from, to)?,
                // Has to be readable for npm to work, but the logins in it do not.
                Some(".npmrc") if !is_dir => {
                    let text = fs::read_to_string(&from).unwrap_or_default();
                    let safe = |l: &&str| !l.contains("_auth") && !l.contains("_password");
                    let kept: Vec<_> = text.lines().filter(safe).collect();
                    if kept.len() == text.lines().count() {
                        clone(&from, &to)?;
                    } else {
                        fs::write(&to, kept.join("\n") + "\n")?;
                        self.altered.push(to);
                    }
                }
                _ => jobs.push((from, to)),
            }
        }
        in_parallel(jobs, |(from, to)| copy_or_link(&from, &to, MAX_FOLDER));
        Ok(())
    }

    /// Replace copied secrets by links to the originals, which the sandbox does not let anyone
    /// read. That way an attempt to read them shows up under the path people know.
    fn hide_secrets(&mut self) -> io::Result<()> {
        for secret in SECRETS.iter().chain(HISTORIES) {
            let real = self.real_home.join(secret);
            if fs::symlink_metadata(&real).is_err() {
                continue;
            }
            let staged = self.home.join(secret);
            // If a folder above is a link, `staged` is the original. Never touch that.
            if self.owns(&staged)
                && let Ok(meta) = fs::symlink_metadata(&staged)
                && !meta.is_symlink()
            {
                if meta.is_dir() {
                    fs::remove_dir_all(&staged)?;
                } else {
                    fs::remove_file(&staged)?;
                }
                if HISTORIES.contains(secret) {
                    fs::write(&staged, "")?;
                    self.histories.push(staged);
                } else {
                    symlink(&real, &staged)?;
                }
            }
            // The sandbox compares resolved paths.
            self.secrets.push(real.canonicalize().unwrap_or(real));
        }
        Ok(())
    }

    /// Whether `path` is really on the stage and not reached through a link that leads off it.
    fn owns(&self, path: &Path) -> bool {
        let parent = path.parent().and_then(|p| p.canonicalize().ok());
        let root = self.root.canonicalize();
        matches!((parent, root), (Some(p), Ok(r)) if p.starts_with(&r))
    }

    fn place_cwd(&mut self, cwd: &Path) -> io::Result<()> {
        let project = project_root(cwd, &self.real_home);
        let inner = cwd.strip_prefix(&project).unwrap_or(Path::new(""));
        let copied = if project == self.real_home {
            Some(self.home.clone())
        } else if let Ok(rel) = project.strip_prefix(&self.real_home) {
            self.expand(rel)?.then(|| self.home.join(rel))
        } else {
            let to = self.root.join("project").join(project.file_name().unwrap_or_default());
            fs::create_dir_all(self.root.join("project"))?;
            if entries(&project, MAX_PROJECT).is_some() && clone(&project, &to).is_ok() {
                self.project = Some((project, to.clone()));
                Some(to)
            } else {
                None
            }
        };
        self.cwd_read_only = copied.is_none();
        self.cwd = match copied {
            Some(copy) if inner.as_os_str().is_empty() => copy,
            Some(copy) => copy.join(inner),
            None => cwd.to_path_buf(),
        };
        Ok(())
    }

    /// Make sure the folder `rel` in the home folder is a copy, while its siblings and those of the
    /// folders above it stay links.
    fn expand(&self, rel: &Path) -> io::Result<bool> {
        let (mut real, mut staged) = (self.real_home.clone(), self.home.clone());
        let parts: Vec<_> = rel.components().collect();
        for (i, part) in parts.iter().enumerate() {
            real.push(part);
            staged.push(part);
            match fs::symlink_metadata(&staged) {
                Ok(meta) if meta.is_dir() && i + 1 < parts.len() => continue,
                Ok(meta) if meta.is_dir() && !real.starts_with(self.real_home.join("Library")) => {
                    return Ok(true);
                }
                Ok(meta) if meta.is_dir() => fs::remove_dir_all(&staged)?,
                Ok(_) => fs::remove_file(&staged)?,
                Err(_) => {}
            }
            let Some(next) = parts.get(i + 1) else {
                return Ok(copy_or_link(&real, &staged, MAX_PROJECT));
            };
            fs::create_dir(&staged)?;
            for sibling in fs::read_dir(&real)?.flatten() {
                if sibling.file_name() != next.as_os_str() {
                    symlink(sibling.path(), staged.join(sibling.file_name()))?;
                }
            }
        }
        Ok(true)
    }

    /// The path people know for a path on the stage.
    pub fn real_path(&self, path: &Path) -> PathBuf {
        if let Ok(rel) = path.strip_prefix(&self.home) {
            return self.real_home.join(rel);
        }
        if let Some((real, copy)) = &self.project
            && let Ok(rel) = path.strip_prefix(copy)
        {
            return real.join(rel);
        }
        path.to_path_buf()
    }

    /// Whether a text mentions a path on the stage.
    pub fn is_mentioned(&self, text: &str) -> bool {
        text.contains(&*self.root.to_string_lossy())
    }

    /// The same for a text that mentions such paths.
    pub fn real_text(&self, text: &str) -> String {
        let mut text = text.replace(&*self.home.to_string_lossy(), &self.real_home.to_string_lossy());
        if let Some((real, copy)) = &self.project {
            text = text.replace(&*copy.to_string_lossy(), &real.to_string_lossy());
        }
        text
    }

    /// A list of paths, such as `PATH`, with those in the home folder moved to the stage. Paths
    /// that were not copied stay as they are.
    pub fn staged_text(&self, text: &str) -> String {
        let real_home = self.real_home.to_string_lossy();
        let moved = text.split(':').map(|piece| {
            let Some(rest) = piece.strip_prefix(&*real_home) else { return piece.to_string() };
            if !rest.is_empty() && !rest.starts_with('/') {
                return piece.to_string();
            }
            let staged = format!("{}{rest}", self.home.display());
            if Path::new(&staged).exists() || !Path::new(piece).exists() { staged } else { piece.to_string() }
        });
        moved.collect::<Vec<_>>().join(":")
    }

    /// Remove the stage, in the background if possible. With many files it takes a few seconds, and
    /// nobody has to wait for that.
    pub fn strike(self) {
        let remover = env::current_exe().and_then(|exe| {
            let mut command = Command::new(exe);
            command.arg("--strike").arg(&self.root).current_dir("/");
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            // Its own session, so that closing the terminal does not end it.
            unsafe { command.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }) };
            command.spawn()
        });
        if remover.is_err() {
            self.remove();
        }
    }

    pub fn remove(&self) {
        strike(&self.root);
    }
}

/// Remove the stage at `root`.
pub fn strike(root: &Path) {
    let parts: Vec<_> = fs::read_dir(root.join("home")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    in_parallel(parts, |part| remove_tree(&part));
    remove_tree(root);
}

/// Whether `root` is a stage in `real_home`, and not a link or something else.
pub fn is_stage(root: &Path, real_home: &Path) -> bool {
    root.parent() == Some(&base(real_home)) && fs::symlink_metadata(root).is_ok_and(|m| m.is_dir())
}

fn base(real_home: &Path) -> PathBuf {
    real_home.join("Library/Caches/ontrial")
}

/// Do something with each of `jobs`, several at a time.
pub fn in_parallel<T: Send, R: Send>(jobs: Vec<T>, work: impl Fn(T) -> R + Sync) -> Vec<R> {
    let threads = thread::available_parallelism().map_or(4, |n| n.get()).min(8);
    let (jobs, done) = (Mutex::new(jobs), Mutex::new(Vec::new()));
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let Some(job) = jobs.lock().unwrap().pop() else { break };
                    let result = work(job);
                    done.lock().unwrap().push(result);
                }
            });
        }
    });
    done.into_inner().unwrap()
}

/// The repository around `cwd`, or `cwd` itself.
fn project_root(cwd: &Path, home: &Path) -> PathBuf {
    cwd.ancestors().take_while(|dir| *dir != home).find(|dir| dir.join(".git").exists()).unwrap_or(cwd).to_path_buf()
}

/// Copy, or link what is too large to copy. Returns whether it is a copy.
fn copy_or_link(from: &Path, to: &Path, max: usize) -> bool {
    let is_dir = fs::symlink_metadata(from).is_ok_and(|m| m.is_dir());
    if (!is_dir || entries(from, max).is_some()) && clone(from, to).is_ok() {
        return true;
    }
    if exists(to) {
        remove_tree(to);
    }
    let _ = symlink(from, to);
    false
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// The number of files and folders in `dir`, unless there are more than `max`.
fn entries(dir: &Path, max: usize) -> Option<usize> {
    let (mut count, mut stack) = (0, vec![dir.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            count += 1;
            if count > max {
                return None;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    Some(count)
}

/// Copy a file, link or folder without copying its data.
pub fn clone(from: &Path, to: &Path) -> io::Result<()> {
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (c_from, c_to) = (c(from)?, c(to)?);
    if unsafe { libc::clonefile(c_from.as_ptr(), c_to.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    let meta = fs::symlink_metadata(from)?;
    if !meta.is_dir() || error.raw_os_error() == Some(libc::EXDEV) {
        return Err(error);
    }
    // One socket or unreadable file fails the whole folder. Go one by one and leave those out.
    if exists(to) {
        remove_tree(to);
    }
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)?.flatten() {
        let _ = clone(&entry.path(), &to.join(entry.file_name()));
    }
    fs::set_permissions(to, meta.permissions())
}

/// Remove a file or folder of ours, even if parts of it are read-only or locked. Links are not
/// followed.
fn remove_tree(path: &Path) {
    let remove = || match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).is_ok(),
        Ok(_) => fs::remove_file(path).is_ok(),
        Err(_) => true,
    };
    if remove() {
        return;
    }
    let mut stack = vec![path.to_path_buf()];
    while let Some(path) = stack.pop() {
        if let Ok(name) = CString::new(path.as_os_str().as_bytes()) {
            unsafe { libc::lchflags(name.as_ptr(), 0) };
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
            stack.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()));
        }
    }
    remove();
}

/// Remove stages whose ontrial was killed before it could clean up.
fn sweep(base: &Path) {
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let pid = name.to_str().and_then(|n| n.split_once('-')).and_then(|(p, _)| p.parse().ok());
        if let Some(pid) = pid
            && unsafe { libc::kill(pid, 0) } != 0
            && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            remove_tree(&entry.path());
        }
    }
}
