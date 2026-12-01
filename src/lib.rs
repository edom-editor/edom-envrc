//! The environment of a project, from direnv, for every program the core starts there.
//!
//! As `envrc-global-mode` in Emacs: each buffer gets the environment direnv
//! computes for its directory, so a language server, a compiler or `rg` from a project's
//! devShell is found there and nowhere else. Here the same happens at the process choke
//! point ([`crate::process`]): before a child is started, the directory it runs in is
//! looked up, and if a directory at or above it has an `.envrc`, the child gets what
//! `direnv export json` says to set and unset there, under the variables its caller set.
//!
//! - **Once per `.envrc`.** The environment is computed on a thread of its own, through the
//!   same runner and capability check as everything else (principal `Core("edom-envrc")`, the package's), and
//!   kept. It is computed again when a file direnv watched changed (`DIRENV_WATCHES`: the
//!   `.envrc`, its allow entry, files named with `watch_file`, a flake's lock), which is a
//!   `stat` of each when a child is started.
//! - **Never waited for on the editor's thread.** Programs read on worker threads (the
//!   pickers' `rg`, jj and git) wait for an environment being computed
//!   ([`DIRENV_WAIT`] at most). Programs started from the editor's thread do not (which
//!   those are is the core's process choke point's to say: it passes whether to wait): they get the environment computed before,
//!   if any. The language client waits by not starting a server until the environment of
//!   its root is there ([`crate::Ed::project_env_loading`]); the environment of the
//!   current buffer's directory is asked for after every command, so it is usually there
//!   before anything needs it.
//! - **Allowed only by the owner's key.** A blocked `.envrc` is said once in the echo area
//!   with the hint `M-x envrc-allow`, and asked about again only when it changes (or on
//!   `envrc-reload`). `envrc-allow` asks, in a prompt only a typed key answers, whether to
//!   allow it, and only in a trusted directory; then runs `direnv allow` and loads it.
//!   `envrc-deny` runs `direnv deny` and drops the environment at once (SEC-0012).
//! - **Only in trusted directories.** An `.envrc` is a shell script: direnv is not run for
//!   one in a directory the owner has not trusted ([`crate::trust`]), whatever direnv's own
//!   allow list says. The current buffer's directory asks once (SEC-0003).
//! - **The commands of envrc.el**: `envrc-allow`, `envrc-deny`, `envrc-reload`,
//!   `envrc-reload-all` and `envrc-show-log` (`*envrc*`: what direnv wrote on stderr, which
//!   names variables but gives no values; what it prints on stdout, the values, is never
//!   kept). After a reload that changed an environment, the language servers running in it
//!   are named with the hint `lsp-restart`; terminals started afterwards get the new one.
//!   edom adds `envrc-status` (what direnv did for the buffer's directory) and a mode-line
//!   segment (`envrc`, `envrc…`, `envrc[error]`, `envrc[blocked]`, `envrc?`), which
//!   envrc.el does not have.
//! - **On by default, `envrc-global-mode` off** (decision 0135): the package is enabled, but
//!   no direnv runs until an init file turns the mode on, as in Emacs (tests and benches
//!   leave it off).

mod functions;

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use edom_api::fs::{FileAccess, FileKind, Metadata};
use edom_api::here;
use edom_api::package::{event, service, Manifest, NativePackage};
use edom_api::process::{Principal, ProcessCommand, ProcessErrorKind, ProcessHandle};
use edom_api::{
    AfterPrompt, BackgroundWaker, BufferId, Candidate, Ed, Effect, EnvChanges, ProcessAccess,
    ProjectEnv, Prompt, Trust, WireError, PROJECT_ENV_WAIT,
};
use edom_api::{Command, Mode};
use serde_json::Value as Json;

pub use edom_api::ProjectEnvStatus;

/// Error kind of an envrc command that cannot do what it was asked.
pub const ENVRC_ERROR: &str = "envrc";

/// The buffer `envrc-show-log` shows.
pub const ENVRC_LOG_BUFFER: &str = "*envrc*";

/// The most runs of direnv the log keeps, oldest dropped first.
const LOG_RUNS: usize = 50;

/// The most lines of one run's stderr the log keeps: the last ones.
const LOG_LINES: usize = 200;

/// The longest a program read off the editor's thread waits for its project's environment.
pub const DIRENV_WAIT: Duration = PROJECT_ENV_WAIT;

/// Which `.envrc` governs a directory is looked up again after this long.
const ROOT_RECHECK: Duration = Duration::from_secs(2);

/// An `.envrc` direnv refused (blocked, or failing) is asked about again after this long.
const FAILED_RETRY: Duration = Duration::from_secs(5);

/// The most of what `direnv export json` prints that is read (spec/packages/envrc.md R29).
const STDOUT_LIMIT: u64 = 16 << 20;

/// The most files watched for one root, the `.envrc` among them (R31): what the editor's
/// thread stats at most for one answer.
const MAX_WATCHES: usize = 1024;

/// direnv's own bookkeeping, left out of what direnv is run with, so that what it computes
/// is the project's environment over the editor's and not over that of a shell edom was
/// started from.
const DIRENV_STATE: [&str; 4] = ["DIRENV_DIR", "DIRENV_FILE", "DIRENV_DIFF", "DIRENV_WATCHES"];

/// How direnv is run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirenvConfig {
    /// The program: `direnv`, looked up on `PATH`.
    pub program: String,
    /// Set for direnv on top of the editor's environment (tests point `XDG_DATA_HOME` and
    /// `XDG_CONFIG_HOME` somewhere of their own, so that the owner's allow list is never
    /// read or written).
    pub env: Vec<(String, String)>,
}

impl Default for DirenvConfig {
    fn default() -> DirenvConfig {
        DirenvConfig {
            program: "direnv".to_owned(),
            env: Vec::new(),
        }
    }
}

/// A file direnv watched, as it was then.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Watch {
    path: PathBuf,
    /// Seconds since the epoch.
    modtime: i64,
    exists: bool,
}

impl Watch {
    /// `path` as it is now, looked at through the broker's file access (spec/packages/api.md
    /// R34).
    fn now(path: PathBuf, files: &FileAccess) -> Watch {
        let meta = files.metadata(&path).ok();
        Watch {
            modtime: meta.as_ref().and_then(modtime).unwrap_or(0),
            exists: meta.is_some(),
            path,
        }
    }

    fn unchanged(&self, files: &FileAccess) -> bool {
        match files.metadata(&self.path) {
            Ok(meta) => self.exists && modtime(&meta) == Some(self.modtime),
            Err(_) => !self.exists,
        }
    }
}

/// When the file was last modified, in whole seconds since the epoch, as direnv records it.
fn modtime(meta: &Metadata) -> Option<i64> {
    meta.modified_ns
        .map(|ns| ns.div_euclid(1_000_000_000))
        .or(meta.modified)
}

/// The `.envrc` first (direnv's own record of it, if it listed one), then the other files
/// direnv watched in its order, at most [`MAX_WATCHES`] in all; and how many there were
/// (R31).
fn cap_watches(envrc: Watch, decoded: Vec<Watch>) -> (Vec<Watch>, usize) {
    let (listed, others): (Vec<Watch>, Vec<Watch>) =
        decoded.into_iter().partition(|w| w.path == envrc.path);
    let first = listed.into_iter().next().unwrap_or(envrc);
    let total = 1 + others.len();
    let mut kept = Vec::with_capacity(total.min(MAX_WATCHES));
    kept.push(first);
    kept.extend(others.into_iter().take(MAX_WATCHES - 1));
    (kept, total)
}

enum Entry {
    /// Being computed; programs started meanwhile without waiting get `previous`. Only the
    /// run numbered `ticket` may finish it, so that a run overtaken by a deny or a reload
    /// changes nothing. `forced`: the owner asked (a reload, an allow).
    Loading {
        previous: Option<Arc<EnvChanges>>,
        ticket: u64,
        forced: bool,
    },
    Ready {
        env: Arc<EnvChanges>,
        watches: Vec<Watch>,
    },
    /// Asked about again after [`FAILED_RETRY`].
    Failed { message: String, at: Instant },
    /// Refused until allowed; asked about again only when the `.envrc` changes.
    Blocked { denied: bool, envrc: Watch },
}

/// One run of direnv, for `*envrc*`.
#[derive(Debug, Clone)]
struct LogRun {
    root: PathBuf,
    /// `direnv export json`, `direnv allow`, `direnv deny`.
    what: String,
    /// `loaded`, `blocked`, `failed: …`.
    outcome: String,
    /// What it wrote on stderr, without colours.
    lines: Vec<String>,
}

#[derive(Default)]
struct State {
    /// For each directory asked about: the directory of the `.envrc` that governs it, and
    /// when that was looked up.
    roots: HashMap<PathBuf, (Option<PathBuf>, Instant)>,
    /// For each directory with an `.envrc`: its environment.
    envs: HashMap<PathBuf, Entry>,
    /// direnv is not installed: nothing is tried again.
    missing: bool,
    /// For each root with a run in flight: the run's ticket and its child, stopped when a
    /// reload, an allow or a deny overtakes it, or the mode is turned off (R28).
    running: HashMap<PathBuf, (u64, Arc<dyn ProcessHandle>)>,
}

/// The environments of projects, shared by every copy of the process choke point.
struct ProjectEnvs {
    config: DirenvConfig,
    state: Mutex<State>,
    changed: Condvar,
    /// Counts environments finished, and the count [`ProjectEnvs::take_finished`] saw.
    generation: AtomicU64,
    seen: AtomicU64,
    /// Numbers the runs ([`Entry::Loading`]'s ticket).
    tickets: AtomicU64,
    /// The refusals already shown in the echo area, by directory, so that each is said
    /// once; forgotten when that directory's environment loads or the owner reloads it.
    reported: Mutex<Vec<(PathBuf, String)>>,
    /// The latest runs of direnv, oldest first.
    log: Mutex<VecDeque<LogRun>>,
    /// What a run on a thread has to say in the echo area (`direnv deny` failed).
    notices: Mutex<Vec<String>>,
    /// Directories whose environment changed under programs that may be running there.
    changed_roots: Mutex<Vec<PathBuf>>,
    waker: Mutex<Option<BackgroundWaker>>,
    /// The directories the owner trusts.
    trust: Trust,
    /// The broker's file access, as it was when the mode was turned on: what roots and
    /// watches are looked up through.
    files: FileAccess,
    /// What a retry or a recheck is timed by: [`Instant::now`], or a test's clock
    /// ([`Envrc::set_envrc_clock`]). Waits for a run to finish are real time whatever it is.
    clock: Mutex<fn() -> Instant>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ProjectEnvs {
    fn new(
        config: DirenvConfig,
        waker: Option<BackgroundWaker>,
        trust: Trust,
        files: FileAccess,
    ) -> ProjectEnvs {
        ProjectEnvs {
            trust,
            files,
            config,
            state: Mutex::default(),
            changed: Condvar::new(),
            generation: AtomicU64::new(0),
            seen: AtomicU64::new(0),
            tickets: AtomicU64::new(0),
            reported: Mutex::default(),
            log: Mutex::default(),
            notices: Mutex::default(),
            changed_roots: Mutex::default(),
            waker: Mutex::new(waker),
            clock: Mutex::new(Instant::now),
        }
    }

    /// Now, on [`ProjectEnvs::clock`].
    fn now(&self) -> Instant {
        (*lock(&self.clock))()
    }

    fn set_waker(&self, waker: Option<BackgroundWaker>) {
        *lock(&self.waker) = waker;
    }

    /// Whether `message` about `root` is a refusal not shown before; it counts as shown
    /// from now on.
    fn first_report(&self, root: &Path, message: &str) -> bool {
        let mut reported = lock(&self.reported);
        if reported.iter().any(|(r, m)| r == root && m == message) {
            return false;
        }
        reported.push((root.to_owned(), message.to_owned()));
        true
    }

    fn forget_reported(&self, root: &Path) {
        lock(&self.reported).retain(|(r, _)| r != root);
    }

    /// Something for the editor's thread to see: count it as finished and wake it.
    fn wake(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_all();
        if let Some(waker) = lock(&self.waker).clone() {
            waker();
        }
    }

    /// What runs on threads had to say since the last call.
    fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }

    /// The directories whose environment changed since the last call.
    fn take_changed_roots(&self) -> Vec<PathBuf> {
        std::mem::take(&mut *lock(&self.changed_roots))
    }

    /// Keep a run of direnv for `*envrc*`: its stderr only, without colours.
    fn log_run(&self, root: &Path, what: &str, outcome: &str, stderr: &str) {
        let plain = strip_ansi(stderr);
        let mut lines: Vec<String> = plain
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect();
        if lines.len() > LOG_LINES {
            lines.drain(..lines.len() - LOG_LINES);
        }
        let mut log = lock(&self.log);
        if log.len() == LOG_RUNS {
            log.pop_front();
        }
        log.push_back(LogRun {
            root: root.to_owned(),
            what: what.to_owned(),
            outcome: outcome.to_owned(),
            lines,
        });
    }

    fn log_runs(&self) -> Vec<LogRun> {
        lock(&self.log).iter().cloned().collect()
    }

    /// The directory of the `.envrc` that governs `dir`, looked up now, for a command the
    /// owner ran: direnv is tried again even if it was missing before.
    fn envrc_root_now(&self, dir: &Path) -> Option<PathBuf> {
        let mut state = lock(&self.state);
        state.missing = false;
        state.roots.remove(dir);
        self.root_of(&mut state, dir)
    }

    /// The directories with an `.envrc` whose environment was asked for.
    fn known_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = lock(&self.state).envs.keys().cloned().collect();
        roots.sort();
        roots
    }

    fn next_ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The environment of `root` as computed before, if it loaded.
    fn ready_env(state: &State, root: &Path) -> Option<Arc<EnvChanges>> {
        match state.envs.get(root)? {
            Entry::Ready { env, .. } => Some(env.clone()),
            Entry::Loading { previous, .. } => previous.clone(),
            Entry::Failed { .. } | Entry::Blocked { .. } => None,
        }
    }

    /// Compute the environment of `root` again now, whatever the files it was computed from
    /// say, after running `direnv allow` there first if `allow`. Returns at once.
    fn reload(self: &Arc<Self>, root: &Path, access: &ProcessAccess, allow: bool) {
        let mut state = lock(&self.state);
        state.missing = false;
        // At most one run per root: the one this overtakes is stopped first (R28).
        ProjectEnvs::stop_run(&mut state, root);
        let previous = ProjectEnvs::ready_env(&state, root);
        let ticket = self.next_ticket();
        self.forget_reported(root);
        let envs = self.clone();
        let (thread_root, access) = (root.to_owned(), access.clone());
        let started = std::thread::Builder::new()
            .name("edom-direnv".to_owned())
            .spawn(move || {
                let outcome = match allow {
                    true => match envs.run_verb("allow", &thread_root, &access, Some(ticket)) {
                        Ok(()) => envs.compute(&thread_root, &access, ticket),
                        Err(message) => Outcome::Failed(format!("direnv allow failed: {message}")),
                    },
                    false => envs.compute(&thread_root, &access, ticket),
                };
                envs.finish(thread_root, ticket, outcome);
            })
            .is_ok();
        let entry = match started {
            true => Entry::Loading {
                previous,
                ticket,
                forced: true,
            },
            false => Entry::Failed {
                message: "Cannot start a thread for direnv".to_owned(),
                at: self.now(),
            },
        };
        state.envs.insert(root.to_owned(), entry);
    }

    /// Run `direnv deny` for `root` and drop its environment now: programs started there
    /// from now on get none. Whether there was one to drop.
    fn deny(self: &Arc<Self>, root: &Path, access: &ProcessAccess) -> bool {
        let had = {
            let mut state = lock(&self.state);
            // A run in flight is stopped: its environment would be dropped anyway (R28).
            ProjectEnvs::stop_run(&mut state, root);
            let had = ProjectEnvs::ready_env(&state, root).is_some();
            state.envs.insert(
                root.to_owned(),
                Entry::Blocked {
                    denied: true,
                    envrc: Watch::now(root.join(".envrc"), &self.files),
                },
            );
            had
        };
        // A denied `.envrc` is not reported (the command says what it did); once it has
        // changed and direnv blocks it, that is said again.
        self.forget_reported(root);
        let thread = self.clone();
        let (root, access) = (root.to_owned(), access.clone());
        let started = std::thread::Builder::new()
            .name("edom-direnv".to_owned())
            .spawn(move || {
                if let Err(message) = thread.run_verb("deny", &root, &access, None) {
                    lock(&thread.notices).push(format!("direnv deny failed: {message}"));
                }
                thread.wake();
            });
        if started.is_err() {
            // Said, not dropped (R32); the root stays denied in edom all the same.
            lock(&self.notices)
                .push("direnv deny failed: Cannot start a thread for direnv".to_owned());
            self.wake();
        }
        had
    }

    /// Stop the run in flight for `root`, if any.
    fn stop_run(state: &mut State, root: &Path) {
        if let Some((_, child)) = state.running.remove(root) {
            child.kill();
        }
    }

    /// Trust was taken back: stop every run in flight in a root `trusted` no longer says
    /// yes to, and keep nothing it would bring (R39): its entry goes, so its ticket finds
    /// nothing to finish. Returns the roots stopped.
    fn stop_untrusted(&self, trusted: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        let mut state = lock(&self.state);
        let roots: Vec<PathBuf> = state
            .running
            .keys()
            .filter(|root| !trusted(root))
            .cloned()
            .collect();
        for root in &roots {
            Self::stop_run(&mut state, root);
            if matches!(state.envs.get(root), Some(Entry::Loading { .. })) {
                state.envs.remove(root);
            }
        }
        roots
    }

    /// Stop every run in flight: the mode is being turned off or replaced.
    fn stop_all(&self) {
        let running: Vec<_> = lock(&self.state).running.drain().collect();
        for (_, (_, child)) in running {
            child.kill();
        }
    }

    /// Keep `child` as the child of run `ticket` for `root`, to be stopped if a reload, an
    /// allow or a deny overtakes it; if one already has, stop it now.
    fn started_child(&self, root: &Path, ticket: u64, child: &Arc<dyn ProcessHandle>) {
        let mut state = lock(&self.state);
        let current = matches!(
            state.envs.get(root),
            Some(Entry::Loading { ticket: t, .. }) if *t == ticket
        );
        if current {
            state
                .running
                .insert(root.to_owned(), (ticket, child.clone()));
        } else {
            drop(state);
            child.kill();
        }
    }

    /// Run `direnv allow` or `direnv deny` for `root`, logged. What direnv said if it
    /// refused.
    ///
    /// `ticket`: the run an allow is part of, whose child a reload or a deny may stop.
    fn run_verb(
        &self,
        verb: &str,
        root: &Path,
        access: &ProcessAccess,
        ticket: Option<u64>,
    ) -> Result<(), String> {
        let mut command = ProcessCommand::new(self.config.program.clone())
            .arg(verb)
            .arg(root.to_string_lossy())
            .dir(root);
        if verb == "allow" {
            // Not run itself, but allowing it is what lets it run: refused, as running it
            // would be, in a directory the owner has not trusted.
            command = command.runs_code_from(root);
        }
        for name in DIRENV_STATE {
            command = command.env_remove(name);
        }
        for (name, value) in &self.config.env {
            command = command.env(name.clone(), value.clone());
        }
        let what = format!("direnv {verb}");
        let child = match access.spawn_as(&command, &Principal::Core(NAME).into()) {
            Ok(child) => child,
            Err(error) => {
                self.log_run(root, &what, &format!("failed: {}", error.message), "");
                return Err(error.message);
            }
        };
        if let Some(ticket) = ticket {
            self.started_child(root, ticket, &child.handle);
        }
        // What allow and deny print is read and dropped as it comes, not kept (R29).
        let mut stdout = child.output;
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        let exit = child.handle.wait();
        if exit.code != Some(0) {
            let message = direnv_error(&exit.stderr, exit.code);
            self.log_run(root, &what, &format!("failed: {message}"), &exit.stderr);
            return Err(message);
        }
        let done = if verb == "allow" { "allowed" } else { "denied" };
        self.log_run(root, &what, done, &exit.stderr);
        Ok(())
    }

    /// Whether an environment was finished since the last call.
    fn take_finished(&self) -> bool {
        let now = self.generation.load(Ordering::SeqCst);
        self.seen.swap(now, Ordering::SeqCst) != now
    }

    /// The directory of the `.envrc` that governs `dir`, if any ([`ProjectEnvs::root_of`]).
    fn envrc_root(&self, dir: &Path) -> Option<PathBuf> {
        let mut state = lock(&self.state);
        if state.missing {
            return None;
        }
        self.root_of(&mut state, dir)
    }

    /// The directory of the `.envrc` that governs `dir`: the nearest at or above it.
    fn root_of(&self, state: &mut State, dir: &Path) -> Option<PathBuf> {
        if let Some((root, at)) = state.roots.get(dir) {
            if self.now().saturating_duration_since(*at) < ROOT_RECHECK {
                return root.clone();
            }
        }
        // A regular file, links followed: a directory or a broken link is no root (R37).
        let root = dir
            .ancestors()
            .find(|ancestor| {
                self.files
                    .metadata(&ancestor.join(".envrc"))
                    .is_ok_and(|meta| meta.kind == FileKind::File)
            })
            .map(Path::to_owned);
        state
            .roots
            .insert(dir.to_owned(), (root.clone(), self.now()));
        root
    }

    /// What the mode line says about `dir`; `None` when no `.envrc` governs it or direnv is
    /// not installed. Starts nothing.
    fn status(&self, dir: &Path) -> Option<ProjectEnvStatus> {
        let mut state = lock(&self.state);
        if state.missing {
            return None;
        }
        let root = self.root_of(&mut state, dir)?;
        if !self.trust.allows(&root) {
            return Some(ProjectEnvStatus::Untrusted);
        }
        Some(match state.envs.get(&root)? {
            Entry::Loading { .. } => ProjectEnvStatus::Loading,
            Entry::Ready { .. } => ProjectEnvStatus::Active,
            Entry::Failed { message, .. } => ProjectEnvStatus::Failed(message.clone()),
            Entry::Blocked { denied, .. } => ProjectEnvStatus::Blocked { denied: *denied },
        })
    }

    /// Whether the environment of `dir` is being computed.
    fn loading(&self, dir: &Path) -> bool {
        let mut state = lock(&self.state);
        let Some(root) = self.root_of(&mut state, dir) else {
            return false;
        };
        matches!(state.envs.get(&root), Some(Entry::Loading { .. }))
    }

    /// The environment of the project of `dir`, computing it (through `access`) if it is
    /// not known or a file it was computed from changed. With `wait`, waits that long at
    /// most for it to be computed; without, returns what was computed before, if anything.
    fn env_for(
        self: &Arc<Self>,
        dir: &Path,
        wait: Option<Duration>,
        access: &ProcessAccess,
    ) -> Option<Arc<EnvChanges>> {
        let mut state = lock(&self.state);
        if state.missing {
            return None;
        }
        let root = self.root_of(&mut state, dir)?;
        // An `.envrc` is code: none runs from a directory the owner has not trusted, and
        // what was computed before it stopped being trusted is not handed out.
        if !access.trust().allows(&root) {
            return None;
        }
        let start = match state.envs.get(&root) {
            None => Some(None),
            Some(Entry::Ready { env, watches }) => {
                if watches.iter().all(|watch| watch.unchanged(&self.files)) {
                    return Some(env.clone());
                }
                Some(Some(env.clone()))
            }
            Some(Entry::Failed { at, .. }) => {
                if self.now().saturating_duration_since(*at) < FAILED_RETRY {
                    return None;
                }
                Some(None)
            }
            Some(Entry::Blocked { envrc, .. }) => {
                if envrc.unchanged(&self.files) {
                    return None;
                }
                Some(None)
            }
            Some(Entry::Loading { .. }) => None,
        };
        if let Some(previous) = start {
            let ticket = self.next_ticket();
            let entry = if self.start(root.clone(), ticket, access.clone()) {
                Entry::Loading {
                    previous,
                    ticket,
                    forced: false,
                }
            } else {
                // No thread: nothing would finish it, so it is not left loading.
                Entry::Failed {
                    message: "Cannot start a thread for direnv".to_owned(),
                    at: self.now(),
                }
            };
            state.envs.insert(root.clone(), entry);
        }
        let deadline = wait.map(|wait| Instant::now() + wait);
        loop {
            match state.envs.get(&root) {
                Some(Entry::Ready { env, .. }) => return Some(env.clone()),
                Some(Entry::Loading { previous, .. }) => {
                    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    match left {
                        Some(left) if !left.is_zero() => {}
                        _ => return previous.clone(),
                    }
                    state = self
                        .changed
                        .wait_timeout(state, left.unwrap_or_default())
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                Some(Entry::Failed { .. } | Entry::Blocked { .. }) | None => return None,
            }
        }
    }

    /// Compute the environment of `root` on a thread of its own.
    /// Whether the thread started. The caller holds the state's lock.
    fn start(self: &Arc<Self>, root: PathBuf, ticket: u64, access: ProcessAccess) -> bool {
        let envs = self.clone();
        std::thread::Builder::new()
            .name("edom-direnv".to_owned())
            .spawn(move || {
                let outcome = envs.compute(&root, &access, ticket);
                envs.finish(root, ticket, outcome);
            })
            .is_ok()
    }

    /// Run `direnv export json` in `root` as run `ticket`, logged.
    fn compute(&self, root: &Path, access: &ProcessAccess, ticket: u64) -> Outcome {
        let (outcome, stderr) = self.export(root, access, ticket);
        let said = match &outcome {
            Outcome::Ready {
                env,
                watches,
                skipped,
                watched,
            } => {
                let set = env.iter().filter(|(_, value)| value.is_some()).count();
                let unset = env.len() - set;
                let mut said = format!("loaded: {set} set, {unset} unset");
                if *skipped > 0 {
                    let noun = if *skipped == 1 {
                        "variable"
                    } else {
                        "variables"
                    };
                    said.push_str(&format!("; skipped {skipped} {noun} with bad names"));
                }
                if *watched > watches.len() {
                    said.push_str(&format!("; watching {} of {watched} files", watches.len()));
                }
                said
            }
            Outcome::Blocked => "blocked".to_owned(),
            Outcome::Failed(message) => format!("failed: {message}"),
            Outcome::Missing => "failed: direnv is not on PATH".to_owned(),
        };
        self.log_run(root, "direnv export json", &said, &stderr);
        outcome
    }

    /// What `direnv export json` in `root` came to, and what it wrote on stderr.
    fn export(&self, root: &Path, access: &ProcessAccess, ticket: u64) -> (Outcome, String) {
        let mut command = ProcessCommand::new(self.config.program.clone())
            .args(["export", "json"])
            .dir(root)
            .runs_code_from(root);
        for name in DIRENV_STATE {
            command = command.env_remove(name);
        }
        for (name, value) in &self.config.env {
            command = command.env(name.clone(), value.clone());
        }
        let child = match access.spawn_as(&command, &Principal::Core(NAME).into()) {
            Ok(child) => child,
            Err(error) if error.kind == ProcessErrorKind::NotFound => {
                return (Outcome::Missing, String::new())
            }
            Err(error) => return (Outcome::Failed(error.message), String::new()),
        };
        self.started_child(root, ticket, &child.handle);
        // Read up to the limit; past it the child is stopped (R29).
        let mut bytes = Vec::new();
        let mut stdout = child.output;
        let read = stdout
            .by_ref()
            .take(STDOUT_LIMIT + 1)
            .read_to_end(&mut bytes);
        if bytes.len() as u64 > STDOUT_LIMIT {
            child.handle.kill();
            let exit = child.handle.wait();
            let message = "direnv printed more than 16 MiB".to_owned();
            return (Outcome::Failed(message), exit.stderr);
        }
        let exit = child.handle.wait();
        if exit.code != Some(0) {
            if is_blocked(&exit.stderr) {
                return (Outcome::Blocked, exit.stderr);
            }
            let message = direnv_error(&exit.stderr, exit.code);
            return (Outcome::Failed(message), exit.stderr);
        }
        let output = match read {
            Ok(_) => String::from_utf8(bytes).map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                let message = format!("Reading what direnv printed failed: {error}");
                return (Outcome::Failed(message), exit.stderr);
            }
        };
        // Whatever direnv watched, the `.envrc` is among the files that count.
        let envrc_watch = Watch::now(root.join(".envrc"), &self.files);
        let outcome = match parse_export(&output) {
            Ok(Export {
                env,
                watches,
                skipped,
            }) => {
                let (watches, watched) = cap_watches(envrc_watch, watches);
                Outcome::Ready {
                    env,
                    watches,
                    skipped,
                    watched,
                }
            }
            Err(message) => Outcome::Failed(message),
        };
        (outcome, exit.stderr)
    }

    /// Keep what run `ticket` came to, unless another run or a deny overtook it.
    fn finish(&self, root: PathBuf, ticket: u64, outcome: Outcome) {
        {
            let mut state = lock(&self.state);
            let (previous, forced) = match state.envs.get(&root) {
                Some(Entry::Loading {
                    previous,
                    ticket: current,
                    forced,
                }) if *current == ticket => (previous.clone(), *forced),
                _ => return,
            };
            if state.running.get(&root).is_some_and(|(t, _)| *t == ticket) {
                state.running.remove(&root);
            }
            let entry = match outcome {
                Outcome::Ready { env, watches, .. } => {
                    let changed = match &previous {
                        Some(previous) => **previous != env,
                        None => forced,
                    };
                    if changed {
                        lock(&self.changed_roots).push(root.clone());
                    }
                    self.forget_reported(&root);
                    Entry::Ready {
                        env: Arc::new(env),
                        watches,
                    }
                }
                Outcome::Blocked => Entry::Blocked {
                    denied: false,
                    envrc: Watch::now(root.join(".envrc"), &self.files),
                },
                Outcome::Failed(message) => Entry::Failed {
                    message,
                    at: self.now(),
                },
                Outcome::Missing => {
                    state.missing = true;
                    Entry::Failed {
                        message: "direnv is not on PATH".to_owned(),
                        at: self.now(),
                    }
                }
            };
            state.envs.insert(root, entry);
        }
        self.wake();
    }
}

enum Outcome {
    /// `skipped`: variables dropped for their names (R30); `watched`: how many files
    /// direnv watched, of which `watches` keeps the first (R31).
    Ready {
        env: EnvChanges,
        watches: Vec<Watch>,
        skipped: usize,
        watched: usize,
    },
    /// direnv refuses the `.envrc` until it is allowed.
    Blocked,
    Failed(String),
    Missing,
}

/// Whether direnv refused because the `.envrc` is not allowed ("… is blocked. Run `direnv
/// allow` to approve its content"): new, changed since it was allowed, or denied.
fn is_blocked(stderr: &str) -> bool {
    strip_ansi(stderr)
        .lines()
        .any(|line| line.contains(" is blocked"))
}

/// What direnv said when it refused, on one line, without its colours and prefix.
fn direnv_error(stderr: &str, code: Option<i32>) -> String {
    let plain = strip_ansi(stderr);
    let said = plain
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| line.contains("error"))
        .or_else(|| plain.lines().map(str::trim).rfind(|line| !line.is_empty()));
    match said {
        Some(line) => line
            .trim_start_matches("direnv: ")
            .trim_start_matches("error ")
            .to_owned(),
        None => match code {
            Some(code) => format!("direnv exited with status {code}"),
            None => "direnv was stopped".to_owned(),
        },
    }
}

/// `text` without its escape sequences (CSI, OSC, the other string sequences and any other
/// `ESC` sequence, in their 7-bit and 8-bit forms) and without control characters other
/// than tab and line feed (R36).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: ESC [ parameters final byte.
                Some('[') => skip_csi(&mut chars),
                // OSC, DCS, SOS, PM, APC: up to BEL or the string terminator.
                Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                // ESC, intermediate bytes, a final byte (`ESC ( B`, `ESC 7`).
                Some(' '..='/') => {
                    while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                    chars.next();
                }
                Some(_) | None => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            '\t' | '\n' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Past a CSI's parameters and its final byte.
fn skip_csi(chars: &mut impl Iterator<Item = char>) {
    for c in chars.by_ref() {
        if ('@'..='~').contains(&c) {
            break;
        }
    }
}

/// Past a string sequence's text and its end: BEL, `ESC \` or the 8-bit ST.
fn skip_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' | '\u{9c}' => break,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                break;
            }
            _ => {}
        }
    }
}

/// What `direnv export json` printed.
struct Export {
    /// The variables to set and unset.
    env: EnvChanges,
    /// The files it watched, as `DIRENV_WATCHES` lists them.
    watches: Vec<Watch>,
    /// How many variables were dropped for their names or values (R30).
    skipped: usize,
}

/// Whether a variable direnv names cannot be given to a program as it is: an empty name,
/// one with `=` or NUL, or a value with NUL (R30).
fn bad_variable(name: &str, value: Option<&str>) -> bool {
    name.is_empty() || name.contains(['=', '\0']) || value.is_some_and(|v| v.contains('\0'))
}

/// What `direnv export json` printed: the variables to set and unset, and the files it
/// watched. Empty output is no change at all.
fn parse_export(text: &str) -> Result<Export, String> {
    if text.trim().is_empty() {
        return Ok(Export {
            env: Vec::new(),
            watches: Vec::new(),
            skipped: 0,
        });
    }
    let json: Json =
        serde_json::from_str(text).map_err(|error| format!("direnv printed no JSON: {error}"))?;
    let Json::Object(members) = json else {
        return Err("direnv printed JSON that is not an object".to_owned());
    };
    let mut env = Vec::with_capacity(members.len());
    let mut watches = Vec::new();
    let mut skipped = 0;
    for (name, value) in members {
        let value = match value {
            Json::Null => None,
            Json::String(value) => Some(value),
            _ => continue,
        };
        if bad_variable(&name, value.as_deref()) {
            skipped += 1;
            continue;
        }
        if name == "DIRENV_WATCHES" {
            if let Some(encoded) = &value {
                watches = decode_watches(encoded).unwrap_or_default();
            }
        }
        env.push((name, value));
    }
    // What a program can be started with: `execve` takes 1 MiB of arguments and
    // environment together (R43).
    let size: usize = env
        .iter()
        .filter_map(|(name, value)| value.as_ref().map(|v| name.len() + 1 + v.len() + 1))
        .sum();
    if size > ENVIRONMENT_MAX {
        return Err(format!(
            "direnv: the environment is {} KiB, more than {} KiB; not used",
            size.div_ceil(1024),
            ENVIRONMENT_MAX / 1024
        ));
    }
    Ok(Export {
        env,
        watches,
        skipped,
    })
}

/// The most an `.envrc` may set, counted as `NAME=VALUE` and a NUL each (R43).
const ENVIRONMENT_MAX: usize = 256 * 1024;

/// `DIRENV_WATCHES`: URL-safe base64 of zlib-compressed JSON, a list of `{path, modtime,
/// exists}` (direnv's `gzenv`).
fn decode_watches(encoded: &str) -> Option<Vec<Watch>> {
    let compressed = base64_url(encoded)?;
    let bytes =
        miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&compressed, 1 << 20).ok()?;
    let json: Json = serde_json::from_slice(&bytes).ok()?;
    Some(
        json.as_array()?
            .iter()
            .filter_map(|watch| {
                Some(Watch {
                    path: PathBuf::from(watch["path"].as_str()?),
                    modtime: watch["modtime"].as_i64().unwrap_or(0),
                    exists: watch["exists"].as_bool().unwrap_or(false),
                })
            })
            .collect(),
    )
}

/// Decode URL-safe base64, padded or not.
fn base64_url(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut bits = 0u32;
    let mut count = 0;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            b'\n' | b'\r' => continue,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

/// The project environments as the process choke point asks for them.
struct Provider(Arc<ProjectEnvs>);

impl ProjectEnv for Provider {
    fn env_for(
        &self,
        dir: &Path,
        wait: Option<Duration>,
        access: &ProcessAccess,
    ) -> Option<Arc<EnvChanges>> {
        self.0.env_for(dir, wait, access)
    }

    fn status(&self, dir: &Path) -> Option<ProjectEnvStatus> {
        self.0.status(dir)
    }

    fn loading(&self, dir: &Path) -> bool {
        self.0.loading(dir)
    }
}

/// What the package keeps in the editor: the environments while they are on, and the
/// `envrc-allow` question waiting for trust.
#[derive(Default)]
struct EnvrcState {
    envs: Option<Arc<ProjectEnvs>>,
    /// The directory of an `.envrc` to ask about once it is trusted.
    pending_allow: Option<PathBuf>,
}

fn state<'a>(ed: &'a Ed) -> Option<&'a EnvrcState> {
    ed.package_state::<EnvrcState>()
}

fn state_mut<'a>(ed: &'a mut Ed) -> &'a mut EnvrcState {
    ed.package_state_or_default::<EnvrcState>()
}

/// What the envrc package adds to the editor's interface.
pub trait Envrc {
    /// Give every program the core starts the environment direnv computes for its
    /// directory, run as `config` says (`Some`), or stop doing so (`None`, the default).
    /// What was computed before is forgotten.
    fn set_project_env(&mut self, config: Option<DirenvConfig>);

    /// What `*envrc*` shows: each run of direnv, newest last, with what it wrote on stderr.
    fn envrc_log_text(&self) -> String;

    /// Time retries and rechecks by `clock` instead of [`Instant::now`] (for tests, which
    /// move it on rather than wait). Nothing without [`Envrc::set_project_env`].
    fn set_envrc_clock(&mut self, clock: fn() -> Instant);
}

impl Envrc for Ed<'_> {
    fn set_project_env(&mut self, config: Option<DirenvConfig>) {
        // `config.program` runs only if the package may run it: its manifest's `direnv`
        // (decision 0101).
        let waker = self.waker();
        let trust = self.trust().clone();
        let files = self.files().clone();
        // The runs of the environments forgotten now are stopped (R27, R28).
        if let Some(old) = envs_of(self) {
            old.stop_all();
        }
        let envs = config.map(|config| Arc::new(ProjectEnvs::new(config, waker, trust, files)));
        state_mut(self).envs = envs.clone();
        self.set_project_env_provider(
            envs.map(|envs| Arc::new(Provider(envs)) as Arc<dyn ProjectEnv>),
        );
    }

    fn set_envrc_clock(&mut self, clock: fn() -> Instant) {
        if let Some(envs) = state(self).and_then(|s| s.envs.as_ref()) {
            *lock(&envs.clock) = clock;
        }
    }

    fn envrc_log_text(&self) -> String {
        let runs = state(self)
            .and_then(|s| s.envs.as_ref())
            .map(|envs| envs.log_runs())
            .unwrap_or_default();
        if runs.is_empty() {
            return "direnv has not run.\n".to_owned();
        }
        let mut text = String::new();
        for run in runs {
            let shown = self.abbreviate_path(&run.root);
            text.push_str(&format!("{shown}: {}: {}\n", run.what, run.outcome));
            for line in run.lines {
                text.push_str("  ");
                text.push_str(&line);
                text.push('\n');
            }
            text.push('\n');
        }
        text
    }
}

fn envs_of(ed: &Ed) -> Option<Arc<ProjectEnvs>> {
    state(ed).and_then(|s| s.envs.clone())
}

/// Ask for the environment of the current buffer's directory, so that it is there when
/// a program is started from it, or whether to trust it. Called after every command; a
/// lookup when known.
fn after_command(ed: &mut Ed) {
    let Some(envs) = envs_of(ed) else {
        return;
    };
    // Below a prompt, the buffer it was opened from: the minibuffer's own directory is
    // only the editor's.
    // A buffer remote control opened, the owner not yet acting in it: its `.envrc` is the
    // project's code, loaded once he does (SEC-0104).
    if ed.remote_control_holds(ed.main_buffer()) {
        return;
    }
    // A remote directory's `.envrc` is its host's (phase 3): nothing here (remote-files R12).
    let Some(dir) = ed.local_default_directory(ed.main_buffer()) else {
        return;
    };
    // An `.envrc` in a directory not trusted: ask once whether to trust it.
    if let Some(root) = envs.envrc_root(&dir) {
        if !ed.is_trusted(&root) {
            ed.trusted_or_ask(&root, "direnv would load its .envrc");
            return;
        }
    }
    ed.prepare_project_env(&dir);
}

/// Whether an environment was finished since the last call; the language client then
/// tries the current buffer again, whose server may have been waiting for it.
fn poll(ed: &mut Ed) -> bool {
    let Some(envs) = envs_of(ed) else {
        return false;
    };
    if !envs.take_finished() {
        return false;
    }
    for notice in envs.take_notices() {
        ed.set_message(notice);
    }
    for root in envs.take_changed_roots() {
        ed.project_env_changed(&root);
    }
    let current = ed.current_buffer();
    // A refusal of the current buffer's `.envrc` (blocked, or failing) is said in the
    // echo area, once. A denied one is not: the owner just said so.
    let Some(dir) = ed.local_default_directory(current) else {
        return true;
    };
    if let Some(root) = envs.envrc_root(&dir) {
        let said = match ed.project_env_status_in(&dir) {
            Some(ProjectEnvStatus::Failed(message)) => Some(format!("direnv: {message}")),
            Some(ProjectEnvStatus::Blocked { denied: false }) => Some(format!(
                "direnv: {} is blocked (M-x envrc-allow)",
                ed.abbreviate_path(&root.join(".envrc"))
            )),
            _ => None,
        };
        if let Some(said) = said {
            if envs.first_report(&root, &said) {
                ed.set_message(said);
            }
        }
    }
    ed.project_env_ready();
    true
}

/// The project environments and the directory of the `.envrc` governing `buffer`'s
/// directory, for an envrc command.
fn target(ed: &Ed, buffer: BufferId) -> Result<(Arc<ProjectEnvs>, PathBuf), WireError> {
    let envs = envs(ed)?;
    let Some(dir) = ed.local_default_directory(buffer) else {
        return Err(WireError::new(
            ENVRC_ERROR,
            "envrc works on this machine's directories (a host's comes in a later edom)",
        ));
    };
    match envs.envrc_root_now(&dir) {
        Some(root) => Ok((envs, root)),
        None => Err(WireError::new(
            ENVRC_ERROR,
            format!("No .envrc in {} or above it", ed.abbreviate_path(&dir)),
        )),
    }
}

fn envs(ed: &Ed) -> Result<Arc<ProjectEnvs>, WireError> {
    envs_of(ed).ok_or_else(|| {
        WireError::new(
            ENVRC_ERROR,
            "Project environments from direnv are off in this edom",
        )
    })
}

/// Whether `root` is trusted; if not, the trust question is queued (once a session)
/// and the error says so.
fn trusted(ed: &mut Ed, root: &Path) -> Result<(), WireError> {
    if ed.trusted_or_ask(root, "direnv would load its .envrc") {
        return Ok(());
    }
    Err(ed.untrusted_error(root, "direnv"))
}

/// `envrc-allow`: ask the owner whether to allow the `.envrc` of `buffer`'s directory;
/// in a directory not trusted, whether to trust it first.
fn allow(ed: &mut Ed, buffer: BufferId) -> Result<(), WireError> {
    let (_, root) = target(ed, buffer)?;
    if ed.is_trusted(&root) {
        return ask_allow(ed, root);
    }
    if ed.trust().declined(&root) {
        return Err(ed.untrusted_error(&root, "direnv"));
    }
    // The trust question first; the allow question follows once it is trusted.
    ed.trusted_or_ask(&root, "direnv would load its .envrc");
    ed.set_message(format!(
        "{} is not trusted: asked first, then whether to allow its .envrc",
        ed.abbreviate_path(&root)
    ));
    state_mut(ed).pending_allow = Some(root);
    Ok(())
}

/// The question of `envrc-allow`, which only a typed key answers.
fn ask_allow(ed: &mut Ed, root: PathBuf) -> Result<(), WireError> {
    let shown = ed.abbreviate_path(&root.join(".envrc"));
    let question = format!("Allow {shown}? It runs as a shell script with your rights ");
    // The `.envrc` as it was when asked: only that one is allowed (R33).
    let asked = envrc_stamp(ed, &root);
    let prompt = Prompt::call(question, move |ed, answer| {
        let shown = ed.abbreviate_path(&root.join(".envrc"));
        if answer != "yes" {
            ed.set_message(format!("{shown} stays blocked"));
            return Ok(AfterPrompt::Done);
        }
        // Asked a moment ago, but trust may have been taken back meanwhile.
        trusted(ed, &root)?;
        // And the file may have changed under the question (a pull, a checkout): what
        // the owner did not see is not allowed.
        if envrc_stamp(ed, &root) != asked {
            ed.set_message(format!(
                "{shown} changed while you were asked; ask again (M-x envrc-allow)"
            ));
            return Ok(AfterPrompt::Done);
        }
        let envs = envs(ed)?;
        let access = ed.processes().bare();
        envs.reload(&root, &access, true);
        ed.set_message(format!("direnv: allowing and loading {shown}"));
        Ok(AfterPrompt::Done)
    })
    .candidates(vec![
        Candidate::annotated("no", "leave it blocked"),
        Candidate::annotated("yes", "run direnv allow, then load it"),
    ])
    .require_match(true)
    .owner_only();
    ed.prompt(prompt)
}

/// The length and modification time of `root`'s `.envrc` (none if it cannot be looked
/// at), through the broker's file access: what tells that it changed during the question.
fn envrc_stamp(ed: &Ed, root: &Path) -> Option<(u64, Option<i64>, Option<i64>)> {
    let meta = ed.files().metadata(&root.join(".envrc")).ok()?;
    Some((meta.len, meta.modified_ns, meta.modified))
}

/// Whether `envrc-allow` waits to ask, once a trust question is answered.
fn question_pending(ed: &Ed) -> bool {
    state(ed).is_some_and(|s| s.pending_allow.is_some())
}

/// Ask the question `envrc-allow` left waiting for trust, if its directory is trusted
/// now and nothing else is asked; forget it if the owner declined to trust it.
fn ask_next(ed: &mut Ed) {
    let Some(root) = state(ed).and_then(|s| s.pending_allow.clone()) else {
        return;
    };
    // Not while a prompt is open: the trust question counts as declined while it is
    // being asked.
    if ed.minibuffer().is_some() || !ed.pending_keys().is_empty() {
        return;
    }
    if ed.trust().declined(&root) {
        state_mut(ed).pending_allow = None;
        return;
    }
    if !ed.is_trusted(&root) {
        return;
    }
    state_mut(ed).pending_allow = None;
    if ask_allow(ed, root.clone()).is_err() {
        state_mut(ed).pending_allow = Some(root);
    }
}

/// `envrc-deny`: run `direnv deny` for the `.envrc` of `buffer`'s directory and drop its
/// environment.
fn deny(ed: &mut Ed, buffer: BufferId) -> Result<(), WireError> {
    let (envs, root) = target(ed, buffer)?;
    let access = ed.processes().bare();
    let had = envs.deny(&root, &access);
    ed.set_message(format!(
        "direnv: denied {}; programs started there get no environment",
        ed.abbreviate_path(&root.join(".envrc"))
    ));
    if had {
        ed.project_env_changed(&root);
    }
    Ok(())
}

/// `envrc-reload`: compute the environment of `buffer`'s directory again now.
fn reload(ed: &mut Ed, buffer: BufferId) -> Result<(), WireError> {
    let (envs, root) = target(ed, buffer)?;
    trusted(ed, &root)?;
    let access = ed.processes().bare();
    envs.reload(&root, &access, false);
    ed.set_message(format!(
        "direnv: reloading {}",
        ed.abbreviate_path(&root.join(".envrc"))
    ));
    Ok(())
}

/// `envrc-reload-all`: compute every environment asked for before again now, in the
/// directories still trusted. How many.
fn reload_all(ed: &mut Ed) -> Result<usize, WireError> {
    let envs = envs(ed)?;
    let access = ed.processes().bare();
    let roots: Vec<PathBuf> = envs
        .known_roots()
        .into_iter()
        .filter(|root| ed.is_trusted(root))
        .collect();
    for root in &roots {
        envs.reload(root, &access, false);
    }
    ed.set_message(match roots.len() {
        1 => "direnv: reloading 1 environment".to_owned(),
        n => format!("direnv: reloading {n} environments"),
    });
    Ok(roots.len())
}

/// `envrc-show-log`: `*envrc*`, read-only, at its end.
fn show_log(ed: &mut Ed) -> Result<(), WireError> {
    let text = ed.envrc_log_text();
    let id = match ed.find_buffer(ENVRC_LOG_BUFFER) {
        Some(id) => id,
        None => {
            let id = ed.create_text_node(ed.current_workspace(), ENVRC_LOG_BUFFER, "")?;
            ed.set_buffer_read_only(id, true)?;
            id
        }
    };
    ed.replace_buffer_text(id, &text, usize::MAX);
    ed.switch_to_buffer(id)
}

/// The package's name, and its principal's.
pub const NAME: &str = "edom-envrc";

/// The envrc package, for [`Ed::register_package`].
pub fn package() -> NativePackage {
    NativePackage {
        manifest,
        enable,
        disable: Some(|ed| {
            ed.set_project_env(None);
        }),
        on_set: None,
    }
}

fn manifest() -> Manifest {
    let mut manifest = Manifest::new(
        NAME,
        env!("CARGO_PKG_VERSION"),
        "Project environments from direnv for every program edom starts (envrc.el)",
    );
    // The .envrc files above the buffers it serves.
    manifest = manifest.power(edom_api::package::Power::file(
        "/",
        edom_api::package::Access::Read,
    ));
    manifest = manifest.power(edom_api::package::Power::service("questions"));
    // Named edom-envrc since decision 0182; the old name works for one version.
    manifest.formerly = Some("envrc");
    manifest.provides = vec![edom_api::package::Feature::new("envrc")];
    manifest = manifest.power(edom_api::package::Power::process("direnv"));
    // It attaches buffers to their servers once their environment is there.
    manifest
}

/// The mode that gives programs their project's environment (envrc.el's
/// `envrc-global-mode`, decision 0135): off until an init file turns it on.
const GLOBAL_MODE: &str = "envrc-global-mode";

/// The commands of envrc.el, for `M-x` (the owner binds no prefix for its command map),
/// and the hooks that keep environments ready.
/// The mode line's part: the project's environment from direnv, as envrc-mode's lighter
/// says it (`envrc[none]` is no part at all). A page has none, and asking costs a look at
/// the file system for a buffer with no file (14 µs).
fn mode_line_segment(ed: &Ed<'_>, buffer: BufferId) -> Vec<edom_api::mode_line::SegmentText> {
    use edom_api::mode_line::SegmentText;
    use edom_api::ProjectEnvStatus as Env;
    if ed.page(buffer).is_some() {
        return Vec::new();
    }
    let Some(dir) = ed.local_default_directory(buffer) else {
        return Vec::new();
    };
    let (text, face) = match ed.project_env_status_in(&dir) {
        Some(Env::Active) => ("envrc", Some("envrc-mode-line-on-face")),
        Some(Env::Loading) => ("envrc\u{2026}", None),
        Some(Env::Failed(_)) => ("envrc[error]", Some("envrc-mode-line-error-face")),
        Some(Env::Blocked { .. }) => ("envrc[blocked]", Some("envrc-mode-line-error-face")),
        Some(Env::Untrusted) => ("envrc?", None),
        None => return Vec::new(),
    };
    let failed = text == "envrc[error]";
    let mut segment = SegmentText::new(text).command(if failed {
        "envrc-show-log"
    } else {
        "envrc-status"
    });
    if let Some(face) = face {
        segment = segment.face(face);
    }
    vec![segment]
}

/// What `envrc-status` says of `buffer`'s directory.
fn envrc_status_message(ed: &Ed<'_>, buffer: BufferId) -> String {
    use edom_api::ProjectEnvStatus as Env;
    let Some(default) = ed.local_default_directory(buffer) else {
        return format!(
            "direnv: {} is on another machine",
            ed.shown_file_name(&ed.default_directory(buffer))
        );
    };
    let dir = ed.abbreviate_path(&default);
    match ed.project_env_status_in(&default) {
        Some(Env::Active) => format!("direnv: the environment of {dir} is loaded"),
        Some(Env::Loading) => format!("direnv: loading the environment of {dir}"),
        Some(Env::Blocked { denied }) => format!(
            "direnv: the .envrc of {dir} is {} (M-x envrc-allow)",
            if denied { "denied" } else { "blocked" }
        ),
        Some(Env::Failed(why)) => format!("direnv failed in {dir}: {why} (envrc-show-log)"),
        Some(Env::Untrusted) => {
            format!("direnv: {dir} is not trusted, so its .envrc is not run (trust-directory)")
        }
        None => format!("direnv: no environment for {dir}"),
    }
}

fn enable(ed: &mut Ed) -> Result<(), WireError> {
    ed.set_package_state(EnvrcState::default());
    // The mode line's part, coloured as envrc.el's faces colour its lighter (decision 0150).
    ed.define_face(
        edom_api::FaceSpec::new(
            "envrc-mode-line-on-face",
            "envrc's part when its environment is loaded.",
        )
        .inherit("mode-line-success"),
    )?;
    ed.define_face(
        edom_api::FaceSpec::new(
            "envrc-mode-line-error-face",
            "envrc's part when direnv failed or the .envrc is blocked.",
        )
        .inherit("mode-line-error"),
    )?;
    ed.define_mode_line_segment(
        "envrc",
        edom_api::mode_line::SegmentPlace::Right,
        90,
        40,
        mode_line_segment,
    );
    ed.define_command(
        Command::new(
            "envrc-status",
            Effect::Pure,
            "Say in the echo area whether direnv's environment applies to this buffer's \
             directory: loaded, loading, blocked or denied (envrc-allow), failed (with what \
             direnv said; envrc-show-log has the rest) or not trusted.",
            here!(),
        )
        .run(|ed, inv| {
            let message = envrc_status_message(ed, inv.buffer);
            ed.set_message(message);
            Ok(())
        }),
    );
    ed.define_mode(
        Mode::new(
            GLOBAL_MODE,
            "Give every program the environment direnv computes for its directory, once the \
             directory is trusted, as envrc.el's envrc-global-mode. Off unless an init file \
             turns it on: (envrc-global-mode 1).",
            here!(),
        )
        .global_state(
            |ed| ed.project_env_on(),
            |ed, on| {
                if on != ed.project_env_on() {
                    ed.set_project_env(on.then(DirenvConfig::default));
                }
                Ok(())
            },
        )
        .effect(Effect::External),
    )?;
    ed.add_hook::<event::PostCommand>(after_command)?;
    ed.add_hook::<event::BackgroundPoll>(poll)?;
    // spec: packages/envrc#R39
    ed.add_hook::<event::TrustChanged>(|ed| {
        let Some(envs) = envs_of(ed) else {
            return;
        };
        for root in envs.stop_untrusted(|root| ed.is_trusted(root)) {
            ed.set_message(format!(
                "direnv: {} is no longer trusted; its environment was stopped",
                root.display()
            ));
        }
    })?;
    ed.add_hook::<event::Waker>(|ed, waker| {
        if let Some(envs) = envs_of(ed) {
            envs.set_waker(Some(waker.clone()));
        }
    })?;
    ed.provide::<service::Questions>(service::Asker {
        pending: question_pending,
        ask: ask_next,
    })?;
    ed.define_command(
        Command::new(
            "envrc-allow",
            Effect::External,
            "Allow the .envrc of this buffer's directory (the nearest at or above it) with \
             `direnv allow`, then load its environment. Asks first, by a typed key only, since \
             the .envrc runs as a shell script with your rights; in a directory edom does not \
             trust, asks whether to trust it before that.",
            here!(),
        )
        .run(|ed, inv| allow(ed, inv.buffer)),
    );
    ed.define_command(
        Command::new(
            "envrc-deny",
            Effect::External,
            "Deny the .envrc of this buffer's directory with `direnv deny` and drop its \
             environment: programs started there from now on get none. Running ones keep theirs.",
            here!(),
        )
        .run(|ed, inv| deny(ed, inv.buffer)),
    );
    ed.define_command(
        Command::new(
            "envrc-reload",
            Effect::External,
            "Compute the environment of this buffer's directory again with direnv now, whether \
             or not the files it watches changed. Programs started afterwards get the new one; \
             running language servers are named for lsp-restart, terminals keep theirs.",
            here!(),
        )
        .run(|ed, inv| reload(ed, inv.buffer)),
    );
    ed.define_command(
        Command::new(
            "envrc-reload-all",
            Effect::External,
            "Compute every project environment edom has asked direnv for again now, in the \
             directories still trusted.",
            here!(),
        )
        .run(|ed, _| reload_all(ed).map(|_| ())),
    );
    ed.define_command(
        Command::new(
            "envrc-show-log",
            Effect::Local,
            "Show *envrc*: the latest runs of direnv, newest last, each with its directory, what \
             it came to and what direnv wrote on stderr (variable names, never their values).",
            here!(),
        )
        .run(|ed, _| show_log(ed)),
    );
    functions::define(ed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: packages/envrc#R7
    #[test]
    fn watches_decode_from_what_direnv_printed() {
        // As direnv 2.37.1 writes it (paths shortened): `.envrc` and `extra.txt` watched,
        // the allow entry, a deny entry that does not exist.
        let encoded = "eJyVz00OwiAQhuG7zJp0lFSxXMW4GMuoGFoIjIox3l3jxp-40AN8T753eYFEsgMLmDDluMeGx2PuQcEQnfiBwU5N15puprVRwNUXKWAlH_iqXsfVbdGREDqf7wRSCPGEWq_nX63FP5bj8Yx9a95uTZ7ChkL5IB4tXCVTI1V-ylndALxbV2g=";
        let watches = decode_watches(encoded).unwrap();
        assert_eq!(watches.len(), 4);
        assert_eq!(watches[0].path, Path::new("/p/proj/.envrc"));
        assert!(watches[0].exists);
        assert_eq!(watches[0].modtime, 1_794_795_227);
        assert!(!watches[2].exists);
        assert_eq!(watches[3].path, Path::new("/p/proj/extra.txt"));
    }

    // spec: packages/envrc#R7
    #[test]
    fn base64_url_decodes_with_and_without_padding() {
        assert_eq!(base64_url("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_url("aGVsbG8").unwrap(), b"hello");
        assert_eq!(base64_url("-_8").unwrap(), vec![0xfb, 0xff]);
        assert!(base64_url("a b").is_none());
    }

    // spec: packages/envrc#R7, packages/envrc#R43
    #[test]
    fn the_export_sets_and_unsets_and_the_command_wins() {
        let Export { env, watches, .. } =
            parse_export(r#"{"PATH": "/nix/bin:/usr/bin", "GONE": null, "X": "1"}"#).unwrap();
        assert!(watches.is_empty());
        let command = ProcessCommand::new("rg")
            .env("X", "mine")
            .env_remove("PATH");
        let applied = edom_api::apply_env(&command, &env);
        assert_eq!(
            applied.env,
            vec![("X".to_owned(), "mine".to_owned())],
            "the command's own X and unset PATH are kept"
        );
        assert_eq!(applied.unset, vec!["GONE".to_owned(), "PATH".to_owned()]);
        assert_eq!(parse_export("").unwrap().env, Vec::new());
        assert!(parse_export("[1]").is_err());
        // See spec/packages/envrc#R43.
        let large = format!(r#"{{"BIG": "{}"}}"#, "x".repeat(ENVIRONMENT_MAX));
        let refused = parse_export(&large).err().expect("refused");
        assert!(refused.contains("more than 256 KiB; not used"), "{refused}");
    }

    // spec: packages/envrc#R8
    #[test]
    fn direnv_errors_lose_their_colours_and_prefix() {
        let said = "\u{1b}[31mdirenv: error /p/.envrc is blocked. Run `direnv allow` to approve its content\u{1b}[0m\n";
        assert_eq!(
            direnv_error(said, Some(1)),
            "/p/.envrc is blocked. Run `direnv allow` to approve its content"
        );
        assert_eq!(direnv_error("", Some(2)), "direnv exited with status 2");
    }

    // spec: packages/envrc#R30
    #[test]
    fn variables_with_bad_names_are_dropped_and_counted() {
        let export = parse_export(
            r#"{"": "x", "A=B": "y", "C": "a\u0000b", "N\u0000": null, "OK": "1", "GONE": null}"#,
        )
        .unwrap();
        assert_eq!(
            export.env,
            vec![
                ("OK".to_owned(), Some("1".to_owned())),
                ("GONE".to_owned(), None)
            ]
        );
        assert_eq!(export.skipped, 4);
    }

    fn watch(path: &str) -> Watch {
        Watch {
            path: PathBuf::from(path),
            modtime: 1,
            exists: true,
        }
    }

    // spec: packages/envrc#R31, packages/envrc#P3
    #[test]
    fn watches_are_capped_with_the_envrc_first() {
        let envrc = Watch {
            modtime: 7,
            ..watch("/p/.envrc")
        };
        let mut decoded: Vec<Watch> = (0..2000).map(|i| watch(&format!("/p/f{i}"))).collect();
        decoded.insert(5, watch("/p/.envrc"));
        let (kept, total) = cap_watches(envrc.clone(), decoded);
        assert_eq!(total, 2001);
        assert_eq!(kept.len(), MAX_WATCHES);
        assert_eq!(
            kept[0],
            watch("/p/.envrc"),
            "direnv's own record of the .envrc"
        );
        assert_eq!(kept[1].path, Path::new("/p/f0"));
        assert_eq!(kept[MAX_WATCHES - 1].path, Path::new("/p/f1022"));
        // Not listed by direnv: ours, still first.
        let (kept, total) = cap_watches(envrc.clone(), vec![watch("/p/a")]);
        assert_eq!((kept, total), (vec![envrc, watch("/p/a")], 2));
    }

    // spec: packages/envrc#R36
    #[test]
    fn every_escape_sequence_and_control_character_is_removed() {
        let said = "a\u{1b}]0;title\u{7}b\u{1b}]8;;http://x\u{1b}\\c\u{1b}(Bd\u{1b}Pq#0\u{1b}\\e\rf\u{9b}31mg\u{1}\th\u{1b}7i\n";
        assert_eq!(strip_ansi(said), "abcdefg\thi\n");
        // An OSC's text no longer reaches the log, as it did when only CSI was removed.
        assert_eq!(strip_ansi("\u{1b}]0;TOKEN\u{7}ok"), "ok");
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
    }
}
