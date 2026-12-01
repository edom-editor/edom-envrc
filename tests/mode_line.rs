//! envrc's part of the mode line, as the engine draws it (moved from
//! `engine/src/view/tests/mode_line.rs` by edom decision 0182).

use std::sync::Arc;
use std::time::{Duration, Instant};

use edom_core::{Editor, MemFs, MemProcesses};

/// Poll the editor's background work until `done` holds, for up to five seconds.
fn wait(editor: &mut Editor, what: &str, done: impl Fn(&Editor) -> bool) {
    let started = Instant::now();
    loop {
        editor.poll_background();
        editor.update_syntax(edom_core::SYNTAX_BUDGET);
        if done(editor) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// How the `envrc` part is coloured, as envrc.el's faces colour its lighter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvrcTone {
    Plain,
    On,
    Error,
}

/// What the `envrc` part says and how it is coloured, if it is there.
fn envrc_part(editor: &Editor) -> Option<(EnvrcTone, String)> {
    let palette = editor.theme().palette;
    let parts = petra::testing::mode_line_parts(editor);
    let part = parts.iter().find(|s| s.name == "envrc")?;
    let tone = match part.color {
        None => EnvrcTone::Plain,
        Some(c) if c == palette.success => EnvrcTone::On,
        Some(c) if c == palette.error => EnvrcTone::Error,
        Some(c) => panic!("envrc in {c:06x}"),
    };
    Some((tone, part.text.clone()))
}

// spec: engine/faces-themes#R56
#[test]
fn the_envrc_part_says_what_envrc_els_lighter_does() {
    use std::sync::atomic::{AtomicU8, Ordering};
    // The project is a real temporary directory; envrc looks for its `.envrc` through the
    // editor's file system, which has it too.
    let made = std::env::temp_dir().join(format!("edom-envrc-mode-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&made);
    std::fs::create_dir_all(&made).unwrap();
    let project = made.canonicalize().unwrap();
    std::fs::write(project.join(".envrc"), "use flake\n").unwrap();
    // 0 loads, 1 fails, 2 is blocked.
    let mode = Arc::new(AtomicU8::new(0));
    let processes = Arc::new(MemProcesses::new());
    let said = mode.clone();
    processes.program("direnv", move |_| match said.load(Ordering::SeqCst) {
        0 => edom_core::FakeRun::prints(r#"{"EDOM_PROJECT": "yes"}"#),
        1 => edom_core::FakeRun::fails(1, "./.envrc:1: nope: command not found\n"),
        _ => edom_core::FakeRun::fails(1, "direnv: error .envrc is blocked. Run `direnv allow`\n"),
    });
    let fs = Arc::new(MemFs::new());
    fs.add_file(project.join("notes.txt"), "hi\n");
    fs.add_file(project.join(".envrc"), "use flake\n");
    fs.add_file("/elsewhere/a.txt", "hi\n");
    let mut editor = edom_example_config::editor_with(crate::packages());
    editor.set_file_system(fs);
    editor.set_process_runner(processes.clone());
    {
        use edom_envrc::Envrc;
        edom_api::host::Host::api(&mut editor)
            .set_project_env(Some(edom_envrc::DirenvConfig::default()));
    }

    // envrc.el's `envrc[none]`: no part at all.
    editor.open_file("/elsewhere/a.txt").unwrap();
    assert_eq!(envrc_part(&editor), None);
    editor.open_file(project.join("notes.txt")).unwrap();
    assert_eq!(
        envrc_part(&editor),
        Some((EnvrcTone::Plain, "envrc?".to_owned())),
        "not trusted"
    );
    editor.trust_directory(&project, false).unwrap();
    editor.prepare_project_env(&project);
    wait(&mut editor, "the environment", |editor| {
        envrc_part(editor) == Some((EnvrcTone::On, "envrc".to_owned()))
    });
    mode.store(1, Ordering::SeqCst);
    editor.run_command("envrc-reload", None);
    wait(&mut editor, "the failure", |editor| {
        envrc_part(editor) == Some((EnvrcTone::Error, "envrc[error]".to_owned()))
    });
    mode.store(2, Ordering::SeqCst);
    editor.run_command("envrc-reload", None);
    wait(&mut editor, "the block", |editor| {
        envrc_part(editor) == Some((EnvrcTone::Error, "envrc[blocked]".to_owned()))
    });
    let _ = std::fs::remove_dir_all(&made);
}
