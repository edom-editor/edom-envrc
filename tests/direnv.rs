//! The environment of a project from direnv, applied at the process choke point: with a
//! scripted direnv, and with the real one when it is on `PATH`, in temporary directories
//! whose allow list is the test's own (the user's is never read or written).

use edom_api::host::Host;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use edom_core::{
    Editor, FakePiped, FakeRun, KeySeq, MemFs, MemProcesses, Principal, ProcessCommand,
    ProjectEnvStatus, RealProcesses,
};

use edom_envrc::{DirenvConfig, Envrc};
use edom_lsp::Lsp;

/// A new editor with the envrc package and the lsp package it needs, as edom's sessions
/// have them (decisions 0039, 0043).
fn new_editor() -> Editor {
    let mut ed = Editor::new();
    // The tests' Lisp package is the owner's, as a fake peer's are (principals R39).
    ed.set_every_package_owner_for_tests();
    ed.register_package(edom_api::host::native(edom_lsp::package()));
    ed.register_package(edom_api::host::native(edom_envrc::package()));
    ed
}

/// A directory of its own under the system's temporary directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "edom-direnv-{name}-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The canonical path: direnv reports /private/var for /var on macOS.
        TempDir(dir.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TEST_PACKAGE: &str = "tests/direnv.rkt";
const PROGRAMS: &[&str] = &["tool", "/bin/sh"];

fn lisp() -> Principal {
    Principal::lisp(TEST_PACKAGE, None)
}

/// The test package may run every program these tests start (P-16: a Lisp package runs
/// only what it was granted).
fn grant_test_programs(ed: &mut Editor) {
    for program in PROGRAMS {
        ed.grant(
            edom_core::Grant::new(TEST_PACKAGE, edom_core::GrantKind::Process, *program),
            false,
        );
        // Granted for good, without a file: kept in memory.
        ed.grant(
            edom_core::Grant::new(TEST_PACKAGE, edom_core::GrantKind::Process, *program),
            true,
        );
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Move a file's modification time a minute on, as an edit a second later would.
fn touch_later(path: &Path) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    let then = std::fs::metadata(path).unwrap().modified().unwrap();
    file.set_modified(then + Duration::from_secs(60)).unwrap();
}

/// A project with an `.envrc` and a directory below it, and a direnv that says to set
/// `EDOM_PROJECT` and a `PATH` and to unset `GONE`, counting its runs.
fn scripted(delay: Duration) -> (Editor, Arc<MemProcesses>, TempDir, Arc<AtomicUsize>) {
    let project = TempDir::new("scripted");
    std::fs::write(project.path().join(".envrc"), "use flake\n").unwrap();
    std::fs::create_dir(project.path().join("src")).unwrap();
    let processes = Arc::new(MemProcesses::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    processes.program("direnv", move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        FakeRun::prints(r#"{"PATH": "/project/bin:/usr/bin", "EDOM_PROJECT": "yes", "GONE": null}"#)
            .slowly(delay)
    });
    processes.piped_program("tool", |_| FakePiped::cat());
    let mut ed = new_editor();
    grant_test_programs(&mut ed);
    ed.set_process_runner(processes.clone());
    ed.api().set_project_env(Some(DirenvConfig::default()));
    ed.trust_directory(project.path(), false).unwrap();
    (ed, processes, project, runs)
}

fn started_with(processes: &MemProcesses, program: &str) -> ProcessCommand {
    processes
        .spawned()
        .into_iter()
        .rfind(|command| command.program == program)
        .unwrap()
}

// spec: packages/envrc#R3, packages/envrc#R5, packages/envrc#R6
#[test]
fn a_child_in_a_project_gets_its_environment_computed_once() {
    let (mut ed, processes, project, runs) = scripted(Duration::ZERO);
    let src = project.path().join("src");
    assert_eq!(ed.project_env_status_in(&src), None, "nothing asked yet");
    ed.prepare_project_env(&src);
    wait_for("the environment", || {
        ed.project_env_status_in(&src) == Some(ProjectEnvStatus::Active)
    });
    assert!(ed.poll_background(), "a finished environment is news");
    // direnv ran in the project, asked for JSON, without the editor's own direnv state.
    let direnv = started_with(&processes, "direnv");
    assert_eq!(direnv.args, ["export", "json"]);
    assert_eq!(direnv.dir.as_deref(), Some(project.path()));
    assert!(direnv.unset.iter().any(|name| name == "DIRENV_DIFF"));

    let command = ProcessCommand::new("tool")
        .dir(&src)
        .env("EDOM_PROJECT", "mine");
    ed.start_process(&command, &lisp()).unwrap();
    let tool = started_with(&processes, "tool");
    assert!(tool
        .env
        .contains(&("PATH".to_owned(), "/project/bin:/usr/bin".to_owned())));
    // What the caller set wins over the project's.
    assert_eq!(
        tool.env
            .iter()
            .filter(|(name, _)| name == "EDOM_PROJECT")
            .collect::<Vec<_>>(),
        [&("EDOM_PROJECT".to_owned(), "mine".to_owned())]
    );
    assert_eq!(tool.unset, ["GONE"]);

    // Once per `.envrc`, however many children start.
    ed.start_process(&ProcessCommand::new("tool").dir(project.path()), &lisp())
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // Outside the project nothing changes.
    let elsewhere = TempDir::new("elsewhere");
    ed.start_process(&ProcessCommand::new("tool").dir(elsewhere.path()), &lisp())
        .unwrap();
    assert!(started_with(&processes, "tool").env.is_empty());
    assert_eq!(ed.project_env_status_in(elsewhere.path()), None);

    // An edit of the `.envrc` has it computed again.
    touch_later(&project.path().join(".envrc"));
    ed.prepare_project_env(&src);
    wait_for("the second run", || {
        runs.load(Ordering::SeqCst) == 2
            && ed.project_env_status_in(&src) == Some(ProjectEnvStatus::Active)
    });
}

// spec: packages/envrc#R12, packages/envrc#R25, platform/processes#R3
#[test]
fn a_child_started_while_the_environment_is_computed_does_not_wait() {
    let (mut ed, processes, project, _) = scripted(Duration::from_millis(300));
    ed.prepare_project_env(project.path());
    assert_eq!(
        ed.project_env_status_in(project.path()),
        Some(ProjectEnvStatus::Loading)
    );
    assert!(ed.project_env_loading(project.path()));
    let started = Instant::now();
    ed.start_process(&ProcessCommand::new("tool").dir(project.path()), &lisp())
        .unwrap();
    edom_test_support::timing_assert!(
        started.elapsed() < Duration::from_millis(200),
        "the start took {:?}",
        started.elapsed()
    );
    assert!(started_with(&processes, "tool").env.is_empty());
    wait_for("the environment", || {
        !ed.project_env_loading(project.path())
    });
}

// spec: packages/envrc#R4, packages/envrc#R8, packages/envrc#R34
#[test]
fn a_blocked_envrc_is_reported_and_its_children_get_nothing() {
    let project = TempDir::new("blocked");
    std::fs::write(project.path().join(".envrc"), "export A=1\n").unwrap();
    let processes = Arc::new(MemProcesses::new());
    processes.program("direnv", |command| {
        let envrc = command.dir.clone().unwrap().join(".envrc");
        FakeRun::fails(
            1,
            format!(
                "\u{1b}[31mdirenv: error {} is blocked. Run `direnv allow` to approve its content\u{1b}[0m\n",
                envrc.display()
            ),
        )
    });
    processes.piped_program("tool", |_| FakePiped::cat());
    let mut ed = new_editor();
    grant_test_programs(&mut ed);
    ed.set_process_runner(processes.clone());
    ed.api().set_project_env(Some(DirenvConfig::default()));
    ed.trust_directory(project.path(), false).unwrap();
    ed.prepare_project_env(project.path());
    wait_for("direnv's refusal", || {
        ed.project_env_status_in(project.path())
            == Some(ProjectEnvStatus::Blocked { denied: false })
    });
    ed.start_process(&ProcessCommand::new("tool").dir(project.path()), &lisp())
        .unwrap();
    assert!(started_with(&processes, "tool").env.is_empty());
    // Nothing but `direnv export json` was ever run: never `direnv allow`.
    assert!(processes
        .spawned()
        .iter()
        .filter(|command| command.program == "direnv")
        .all(|command| command.args == ["export", "json"]));
}

// spec: packages/envrc#R10
#[test]
fn without_direnv_installed_nothing_is_shown_or_tried_again() {
    let project = TempDir::new("missing");
    std::fs::write(project.path().join(".envrc"), "export A=1\n").unwrap();
    let processes = Arc::new(MemProcesses::new());
    processes.piped_program("tool", |_| FakePiped::cat());
    let mut ed = new_editor();
    grant_test_programs(&mut ed);
    ed.set_process_runner(processes.clone());
    ed.api().set_project_env(Some(DirenvConfig::default()));
    ed.trust_directory(project.path(), false).unwrap();
    ed.prepare_project_env(project.path());
    wait_for("direnv's absence", || {
        !ed.project_env_loading(project.path())
    });
    assert_eq!(ed.project_env_status_in(project.path()), None);
    ed.start_process(&ProcessCommand::new("tool").dir(project.path()), &lisp())
        .unwrap();
    assert!(started_with(&processes, "tool").env.is_empty());
}

// spec: packages/envrc#R12, packages/envrc#R25, platform/processes#R3
#[test]
fn a_reader_off_the_editors_thread_waits_for_the_environment() {
    // The pickers' `rg` and jj and git read on worker threads: their programs wait for the
    // project's environment. A picker's file listing is one.
    let (mut ed, processes, project, _) = scripted(Duration::from_millis(100));
    processes.program("rg", |_| FakeRun::prints("a.txt\n"));
    let fs = Arc::new(MemFs::new());
    fs.set_current_dir(project.path());
    fs.add_dir(project.path().join(".git"));
    ed.set_file_system(fs);
    ed.set_evil(true);
    let keys: KeySeq = "SPC SPC".parse().unwrap();
    for chord in keys.chords() {
        ed.handle_key(*chord);
    }
    assert!(ed.minibuffer().unwrap().prompt().contains("Find file"));
    wait_for("rg", || {
        processes.spawned().iter().any(|c| c.program == "rg")
    });
    let rg = started_with(&processes, "rg");
    assert!(rg
        .env
        .contains(&("EDOM_PROJECT".to_owned(), "yes".to_owned())));
}

/// The real direnv, if it is on `PATH`, with an allow list of the test's own.
// spec: packages/envrc#R5
#[test]
fn the_real_direnv_sets_a_variable_and_a_changed_envrc_is_blocked_again() {
    if std::process::Command::new("direnv")
        .arg("version")
        .output()
        .is_err()
    {
        edom_test_support::skip("direnv", "direnv is not on PATH");
        return;
    }
    let home = TempDir::new("real");
    let project = home.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join(".envrc"), "export EDOM_DIRENV_TEST=hello\n").unwrap();
    let xdg: Vec<(String, String)> = ["data", "config", "cache"]
        .iter()
        .map(|kind| {
            let dir = home.path().join(kind);
            std::fs::create_dir(&dir).unwrap();
            (
                format!("XDG_{}_HOME", kind.to_uppercase()),
                dir.display().to_string(),
            )
        })
        .collect();
    // Allowed in the test's own allow list only: XDG_DATA_HOME is the temporary one.
    let allowed = std::process::Command::new("direnv")
        .arg("allow")
        .arg(&project)
        .envs(xdg.iter().map(|(k, v)| (k, v)))
        .env_remove("DIRENV_DIR")
        .env_remove("DIRENV_FILE")
        .env_remove("DIRENV_DIFF")
        .env_remove("DIRENV_WATCHES")
        .output()
        .unwrap();
    assert!(allowed.status.success(), "{allowed:?}");
    assert!(home.path().join("data/direnv/allow").is_dir());

    let mut ed = new_editor();
    grant_test_programs(&mut ed);
    ed.set_process_runner(Arc::new(RealProcesses));
    ed.api().set_project_env(Some(DirenvConfig {
        program: "direnv".to_owned(),
        env: xdg,
    }));
    ed.trust_directory(&project, false).unwrap();
    ed.prepare_project_env(&project);
    wait_for("direnv", || !ed.project_env_loading(&project));
    assert_eq!(
        ed.project_env_status_in(&project),
        Some(ProjectEnvStatus::Active)
    );
    let shell = ProcessCommand::new("/bin/sh")
        .args(["-c", "printf %s \"$EDOM_DIRENV_TEST\""])
        .dir(&project);
    let process = ed.start_process(&shell, &lisp()).unwrap();
    let mut printed = String::new();
    wait_for("the shell", || {
        for event in ed.take_process_events() {
            match event {
                edom_core::ProcessEvent::Output { text, .. } => printed.push_str(&text),
                edom_core::ProcessEvent::Exit { process: p, .. } => assert_eq!(p, process),
            }
        }
        printed == "hello"
    });

    // A changed `.envrc` is no longer allowed: direnv says so, and edom never allows it.
    std::fs::write(project.join(".envrc"), "export EDOM_DIRENV_TEST=changed\n").unwrap();
    touch_later(&project.join(".envrc"));
    ed.prepare_project_env(&project);
    wait_for("direnv again", || {
        ed.project_env_status_in(&project) == Some(ProjectEnvStatus::Blocked { denied: false })
    });
    assert!(ed
        .api()
        .envrc_log_text()
        .contains("direnv export json: blocked"));
}

// spec: packages/envrc#R15, packages/lsp#R3
#[test]
fn a_language_server_waits_for_its_projects_environment() {
    // tinymist lives in the project's devShell: started before direnv has answered, it
    // would not be found.
    let (mut ed, processes, project, _) = scripted(Duration::from_millis(150));
    processes.piped_program("rust-analyzer", |_| FakePiped::new(|_| Default::default()));
    let fs = Arc::new(MemFs::new());
    fs.add_file(project.path().join("Cargo.toml"), "[package]\n");
    fs.add_file(project.path().join("src/main.rs"), "fn main() {}\n");
    ed.set_file_system(fs);
    ed.api().set_lsp(true);
    ed.open_file(project.path().join("src/main.rs")).unwrap();
    assert!(processes
        .spawned()
        .iter()
        .all(|command| command.program != "rust-analyzer"));
    wait_for("the server", || {
        ed.poll_background();
        processes
            .spawned()
            .iter()
            .any(|command| command.program == "rust-analyzer")
    });
    let server = started_with(&processes, "rust-analyzer");
    assert_eq!(server.dir.as_deref(), Some(project.path()));
    assert!(server
        .env
        .contains(&("PATH".to_owned(), "/project/bin:/usr/bin".to_owned())));
}
