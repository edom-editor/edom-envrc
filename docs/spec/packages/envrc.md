# The envrc package

The package `envrc` (`packages/envrc`) gives every program edom starts the environment that
direnv computes for the program's directory, as envrc.el's `envrc-global-mode` does for
Emacs (decision 0135; SEC-0003, SEC-0012, SEC-0104).

## 1. Scope

In scope: finding the `.envrc` that governs a directory; running `direnv export json`,
`direnv allow` and `direnv deny`; keeping and invalidating each environment; what the
process choke point is handed; the trust and allow questions; the commands, the
`*envrc*` log, the mode-line segment and `envrc-global-mode`.

Not in scope: how the process choke point applies an environment to a child
(`edom_api::apply_env`: the caller's own variables win); trusting directories (the core's
trust); starting language servers (`spec/packages/lsp.md`). The leader keys `SPC p e ...`
are the example configuration's, not the package's.

## 2. Terms

- **Root**: for a directory D, the nearest ancestor of D (D included) that has a regular
  file `.envrc`.
- **Environment**: `EnvChanges`, a list of `(NAME, Some(VALUE))` to set and `(NAME, None)`
  to unset, as `direnv export json` printed it.
- **Watch**: a file direnv watched, with its modification time (whole seconds since 1970)
  and whether it existed. Unchanged means: it exists now iff it did, and its modification
  time is the same.
- **Entry** of a root: `Loading` (with the previous environment, a ticket and whether the
  owner forced it), `Ready` (environment and watches), `Failed` (message and when),
  `Blocked` (denied or not, and the `.envrc`'s watch).
- **On**: `envrc-global-mode` is on; the package has a provider installed with the core.
- **Clock**: the package's clock for retries and rechecks: `Instant::now` or a test's
  (`set_envrc_clock`). Waits for a run are real time.

## 3. Interface

Manifest: `envrc`, on by default, programs `direnv`, depends on nothing (decision 0179: it
tells the core, and the language client hears the core's events).

| Command | Effect | Keys |
|---|---|---|
| `envrc-global-mode` | `external` (global minor mode, off) | none |
| `envrc-allow` | `external` | none |
| `envrc-deny` | `external` | none |
| `envrc-reload` | `external` | none |
| `envrc-reload-all` | `external` | none |
| `envrc-show-log` | `local` | none |
| `envrc-status` | `pure` | none (the mode-line segment's click) |

`envrc-global-mode` is also readable and settable as the setting `envrc-global-mode`
(boolean) while the package is enabled; the owner turns it on with `(envrc-global-mode 1)`.

Faces: `envrc-mode-line-on-face` (inherits `mode-line-success`),
`envrc-mode-line-error-face` (inherits `mode-line-error`).

Mode-line segment `envrc`: place right, order 90, priority 40.

Events used: `PostCommand`, `BackgroundPoll`, `Waker`. Services provided: `Questions`.
Core interface used: `set_project_env_provider` (a `ProjectEnv` with `env_for`, `status`,
`loading`), `prepare_project_env`, `project_env_status_in`, `trusted_or_ask`,
`project_env_changed` (the event `ProjectEnvChanged` for a changed root) and
`project_env_ready` (`ProjectEnvReady` once an environment was computed).

Rust: trait `Envrc` on `Ed` (`set_project_env(Option<DirenvConfig>)`, `envrc_log_text`,
`set_envrc_clock`), `DirenvConfig { program, env }` (default `direnv`, no variables),
`ENVRC_ERROR = "envrc"`, `ENVRC_LOG_BUFFER = "*envrc*"`, `DIRENV_WAIT` (=
`PROJECT_ENV_WAIT`, 60 s), `NAME`.

Function of the registry (edom decision 0184): `edom-envrc-status` (R44). envrc.el has no
public function its users call for a buffer's state, so the one export is edom's own name.

### envrc.el's options and hooks

The audit of step 11 of edom's package model (2026-11-30): each user option and hook of
envrc.el, as its README and docstrings describe them, and what this package does about it.
**Provided** names edom's equivalent; **hard-coded** says what the package does instead, on
purpose; **out** says why there is nothing. The package has no settings of its own, so no
upstream option is an alias (design §8.7).

| Option or hook | Status | What edom does, or why not |
|---|---|---|
| `envrc-global-mode` (the mode's variable) | provided | `envrc-global-mode`, the mode and the boolean setting of the same name (R1) |
| `envrc-global-mode-hook` | provided | the core runs a mode's `MODE-hook` when `envrc-global-mode` is turned on or off |
| `envrc-mode-hook` | out | there is no per-buffer `envrc-mode`: the global mode serves every buffer, and the core hands each program its directory's environment (R12) |
| `envrc-file-mode-hook` | out | no `envrc-file-mode` for editing `.envrc` files |
| `envrc-direnv-executable` | hard-coded | `direnv`, found on `PATH`: the one program the manifest names (section 7); `DirenvConfig::program` is Rust's, for tests |
| `envrc-debug` | hard-coded | always on: the last 50 runs and what direnv wrote on stderr are kept in `*envrc*` (`envrc-show-log`, R35) |
| `envrc-show-summary-in-minibuffer` | hard-coded | the echo area says only refusals and failures (R15); what was loaded is in `*envrc*` |
| `envrc-none-lighter`, `envrc-on-lighter`, `envrc-error-lighter` | hard-coded | the mode-line segment's texts and faces (R24); none shows nothing |
| `envrc-async-processing` | hard-coded | always: direnv never runs on the editor's thread (R12, P1) |
| `envrc-remote` | hard-coded | nil: a directory on another machine gets no environment (`envrc-status` says so) |
| `envrc-supported-tramp-methods` | out | remote environments are not computed (above) |

Totals: 2 provided, 6 hard-coded, 3 out (rows; the function of R44 besides).

## 4. Behaviour

### On and off

- **R1.** `envrc-global-mode` MUST be off when the package is enabled. Turning it on
  installs a provider with `DirenvConfig::default()`; turning it off removes it and forgets
  every environment. Setting it to a non-boolean MUST be refused. Disabling the package
  MUST turn it off and take the setting away.

### Roots and environments

- **R2.** The root of a directory MUST be looked up again at most every 2 s (on the
  clock); in between the cached answer is used. Roots, watches (R5, R11) and the `.envrc`
  of the allow question (R33) MUST be looked at through the broker's file access
  (`Ed::broker().files()`, spec/packages/api.md R34), as it was when the mode was turned
  on, never through `std::fs`.
- **R3.** For a directory with no root, or while direnv is known missing (R10), the
  provider MUST answer no environment and no status.
- **R4.** For a root the owner does not trust, the provider MUST answer no environment
  (nothing computed before is handed out) and status `Untrusted`, and MUST NOT run direnv.
- **R5.** An environment MUST be computed once per root and kept: a `Ready` entry whose
  watches are all unchanged is answered as it is. If any watch changed, it is computed
  again with the old environment as `previous`. The `.envrc` MUST be among the watches
  whether or not direnv listed it.
- **R6.** Computing MUST run `direnv export json` on a thread of its own (`edom-direnv`),
  in the root, as principal `envrc`, marked as running code from the root, with
  `DIRENV_DIR`, `DIRENV_FILE`, `DIRENV_DIFF` and `DIRENV_WATCHES` removed from its
  environment and `DirenvConfig::env` set on top.
- **R7.** Its stdout MUST be read as a JSON object: string values set, `null` unsets,
  other values are skipped; empty output is no change. `DIRENV_WATCHES` MUST be decoded as
  URL-safe base64 (padded or not, `+`/`/` accepted) of zlib data, at most 1 MiB
  inflated, holding a JSON list of `{path, modtime, exists}`; undecodable watches are none.
  Output that is not JSON: `Failed` `direnv printed no JSON: ...`; JSON that is not an
  object: `Failed` `direnv printed JSON that is not an object`.
- **R8.** A non-zero exit whose stderr (colours removed) has a line containing
  ` is blocked` MUST make the entry `Blocked`; any other non-zero exit `Failed` with the
  first line of stderr containing `error` (else the last non-empty line), with the prefixes
  `direnv: ` and `error ` removed, or `direnv exited with status N` /
  `direnv was stopped` when stderr is empty.
- **R9.** Only the run that holds the entry's current ticket MAY finish it: a run overtaken
  by a reload or a deny changes nothing.
- **R10.** If direnv cannot be found (`not found` from the choke point), the entry MUST be
  `Failed` `direnv is not on PATH` and direnv marked missing: no root is looked up and
  nothing is run again until a command of the owner's (R16 to R19) clears the mark.
- **R11.** A `Failed` entry MUST be tried again only after 5 s (on the clock); a `Blocked`
  one only once its `.envrc` changed.
- **R12.** A program started off the editor's thread MAY wait for its root's environment,
  at most `DIRENV_WAIT`, and gets it or the previous one. A program started from the editor's
  thread MUST NOT wait: it gets the previous environment, if any.
- **R13.** If a thread cannot be started the entry MUST be `Failed`
  `Cannot start a thread for direnv`, not left loading.

### After each command

- **R14.** After every command, while on, for the main buffer's default directory (not a
  prompt's): if remote control holds the buffer, nothing; if it has a root that is not
  trusted, ask (once a session, through the core) whether to trust it, reason
  `direnv would load its .envrc`; else ask the core to prepare its environment.
- **R15.** On `BackgroundPoll`, when an environment finished since the last poll: show
  each queued notice; for each root whose environment changed (R20), R21; if the current
  buffer's root is `Failed` say `direnv: MESSAGE`, if blocked and not denied say
  `direnv: PATH/.envrc is blocked (M-x envrc-allow)`, each refusal once per root until that
  root loads or is reloaded; then ask the language client to attach the current buffer.

### Commands

- **R16.** Every command below MUST fail with kind `envrc` and
  `Project environments from direnv are off in this edom` while off, and with
  `No .envrc in DIR or above it` when the buffer's directory has no root (looked up anew).
- **R17.** `envrc-allow` in a trusted root MUST ask
  `Allow PATH/.envrc? It runs as a shell script with your rights `, candidates `no` and
  `yes`, a match required, answerable only by the owner's typed keys. On `yes` it checks
  trust again, runs `direnv allow ROOT` (marked as running code from the root) and then
  R6, saying `direnv: allowing and loading PATH`; any other answer says
  `PATH stays blocked`. In a root whose trust the owner declined: the core's untrusted error.
  In an untrusted root: ask the trust question first, say
  `DIR is not trusted: asked first, then whether to allow its .envrc`, and ask the allow
  question once the root is trusted and no prompt or key sequence is pending; forget it if
  trust is declined.
- **R18.** `envrc-deny` MUST make the root `Blocked { denied }` at once (programs started
  there afterwards get nothing), run `direnv deny ROOT` on a thread (a failure is queued as
  `direnv deny failed: MESSAGE`), say
  `direnv: denied PATH/.envrc; programs started there get no environment`, and, if there was
  an environment, R21.
- **R19.** `envrc-reload` MUST require the root to be trusted (else ask and fail with the
  core's untrusted error), then compute it again now whatever its watches say, saying
  `direnv: reloading PATH/.envrc`. `envrc-reload-all` does so for every root asked for
  before that is still trusted, saying `direnv: reloading N environment(s)`.
- **R20.** A forced computation (reload, allow) whose result differs from the previous
  environment, or that had none, MUST count the root as changed; an unforced one only when
  it differs from a previous one.
- **R21.** For a changed root the package MUST run `ProjectEnvChanged`, whose `lsp`
  subscriber says `environment changed: restart A, B? (lsp-restart)` when language
  servers run at or below it, and restarts nothing.
- **R22.** `envrc-show-log` MUST show `*envrc*`, read-only: for each kept run, oldest
  first, `DIR: WHAT: OUTCOME` (WHAT `direnv export json`, `direnv allow` or `direnv deny`;
  OUTCOME `loaded: N set, M unset`, `blocked`, `allowed`, `denied` or `failed: ...`), its
  stderr lines without colours or blank lines, each indented two spaces, and a blank line;
  `direnv has not run.` when there is none. At most 50 runs and the last 200 stderr lines of
  each are kept. Stdout (the values) MUST never be kept.
- **R23.** `envrc-status` MUST say, for the buffer's default directory:
  `direnv: the environment of DIR is loaded` / `direnv: loading the environment of DIR` /
  `direnv: the .envrc of DIR is blocked|denied (M-x envrc-allow)` /
  `direnv failed in DIR: WHY (envrc-show-log)` /
  `direnv: DIR is not trusted, so its .envrc is not run (trust-directory)` /
  `direnv: no environment for DIR`.

### The mode line

- **R24.** The segment MUST show nothing for a web page or a directory with no status;
  else `envrc` (face on) when active, `envrc…` when loading, `envrc[error]` (face error)
  when failed, `envrc[blocked]` (face error) when blocked or denied, `envrc?` when not
  trusted. A click runs `envrc-show-log` on `envrc[error]`, `envrc-status` otherwise.
- **R25.** Whether a program waits (R12) MUST be the core's process choke point's to say:
  it passes the provider `wait` or not, and the package waits exactly when told. Which
  programs are started from the editor's thread (language servers, terminals, Lisp's
  processes today) is the core's list, not the package's.
- **R26.** `envrc-status` (R23) and the segment (R24) are edom's own, beside envrc.el's
  commands (`envrc-allow`, `envrc-deny`, `envrc-reload`, `envrc-reload-all`,
  `envrc-show-log`); envrc.el has neither. The package is enabled by default and
  `envrc-global-mode` is off until an init file turns it on (R1); the app does not turn it
  on.

### Hardening (bounds, errors, ordering, security)

- **R27.** The state of a root MUST move only along: none → `Loading`; `Loading` →
  `Ready` | `Blocked` | `Failed` (by the run holding the ticket, R9); `Ready` → `Loading`
  (a watch changed, or forced); `Failed` → `Loading` (after 5 s, or forced); `Blocked` →
  `Loading` (its `.envrc` changed, or forced by `envrc-allow`); any → `Blocked { denied }`
  (`envrc-deny`); any → none (the mode turned off). `Untrusted` is not a state but an
  answer (R4): trust is checked on every answer, so a root whose trust is taken back
  answers nothing at once, whatever its state.
- **R28.** At most one direnv run MUST be in flight per root. A reload or allow that
  overtakes a run MUST stop its child before starting the next; a run overtaken by a deny
  likewise; turning the mode off stops every run in flight. A run whose child is started
  after it was overtaken stops it at once. No run has a time limit: a first `use flake`
  may build for many minutes, and `envrc-reload` stops one that hangs.
- **R29.** What `direnv export json` prints MUST be read up to 16 MiB; past that the child
  is stopped and the root is `Failed` `direnv printed more than 16 MiB`. What `direnv allow`
  and `direnv deny` print MUST be read and dropped as it comes, not kept. Stderr is the
  process choke point's: its first 64 KiB (`STDERR_LIMIT`), the rest read and dropped.
- **R30.** A variable direnv names MUST be dropped from the environment, with
  `; skipped N variable(s) with bad names` after the run's outcome (R22), when its name is empty or
  holds `=` or NUL, or its value holds NUL: such a pair would make every program started
  in the root fail to start (a NUL) or set another variable than the one named (`=`).
- **R31.** Watches MUST be at most 1024 per root: the `.envrc` (R5) and the first 1023
  others decoded are kept, the rest dropped (a change to one of them is not seen until a
  reload), and the run's outcome ends `; watching 1024 of N files`; so the editor's thread
  never stats more than 1024 files for one answer.
- **R32.** A failure to start the thread of `envrc-deny` MUST be said in the echo area as
  `direnv deny failed: Cannot start a thread for direnv` (R18's notice); the root stays
  `Blocked { denied }`.
- **R33.** `envrc-allow` MUST allow only the `.envrc` the owner was asked about: the
  question records the file's modification time and size, and if either differs when
  `yes` is answered the package MUST NOT run `direnv allow`, MUST say
  `PATH/.envrc changed while you were asked; ask again (M-x envrc-allow)`, and leaves it
  blocked. Otherwise a repository updated during the question (a pull, a checkout) would
  have its new script allowed unseen.
- **R34.** A root MUST run direnv only when both hold: the owner trusts it in edom (R4) and
  direnv's own allow list allows it; edom MUST NOT run `direnv allow` except after the
  owner's typed `yes` (R17). An `.envrc` in a subdirectory of a trusted directory (a vendored
  or submodule repository) is therefore blocked by direnv until the owner allows it.
- **R35.** Values direnv computes MUST reach only the programs started in the root: they
  MUST NOT be written to `*envrc*`, the echo area, the session, a file, or any reply to
  Lisp or the remote-control client (the status, R23 and R24, names no variable). The
  `.envrc` is a secret file (SEC-0115): no undo history or auto-save is kept of it.
- **R36.** `*envrc*` keeps what direnv and the `.envrc` wrote to stderr, which the script
  chooses (R22's "names, never values" holds for direnv's own lines, not for an
  `echo $TOKEN >&2`). Stderr lines MUST be shown with escape sequences (CSI, OSC and any
  other `ESC` sequence) and other control characters but tab removed.
- **R37.** The root of a directory MUST be an absolute path (the buffer's default directory
  expanded), passed to `direnv allow` and `direnv deny` as one argument; a root whose
  `.envrc` is not a regular file (a directory, a broken link) is no root.
- **R38.** A buffer remote control opened MUST NOT cause a trust question or a direnv run
  until the owner acts in it (R14; SEC-0104); a remote-control client can run
  `envrc-allow`, `envrc-deny`, `envrc-reload` and `envrc-reload-all` only as `external`
  commands under its grants, and its keys never answer the allow question (R17).

### Third pass (2026-11-21)

- **R39.** When the owner takes trust back (`TrustChanged`, which `untrust-directory` runs),
  every run in flight in a root no longer trusted MUST be stopped (its child killed, as
  R28 stops an overtaken one) and its outcome not kept, and the pending allow question of
  such a root (R17) forgotten. R4 already hands nothing out there; this ends the
  repository's code that is still running (a `use flake` building for minutes).
- **R40.** `direnv allow` and `direnv deny` for one root MUST reach direnv in the order the
  owner asked: a deny MUST wait for an allow in flight for that root to have ended
  (stopped and reaped, or exited) before it runs `direnv deny`. Otherwise the deny's
  `direnv deny` can finish before the allow's, killed too late, writes direnv's allow
  file, and direnv's list ends allowed while edom says denied; the next `export` after
  the mode is turned off and on, and any shell outside edom, then runs the `.envrc`.
- **R41.** A failure message taken from stderr (R8), as the echo area (R15), the status
  (R23) and the mode line's click show it, MUST be one line of at most 256 characters
  (cut with `…`), with R36's removals and the format characters of SEC-0087
  (bidirectional embeddings, overrides and isolates, zero-width characters) removed as
  well: the line is the `.envrc`'s choice.
- **R42.** The process choke point MUST check that the requesting principal may run its
  program before it asks the provider for the environment (`env_for`), so that a request
  the choke point refuses starts no `direnv` and runs no `.envrc`. Every program the
  choke point lets start in a root gets that root's environment, whatever its principal;
  for a guarded package's program the owner granted this adds nothing to what the grant
  gives (threat model: a process grant is a code-execution grant).

### Hardening, third pass (2026-11-22)

- **R43.** An environment MUST fit what a program can be started with: macOS's `execve`
  takes at most `kern.argmax` (1 MiB) of arguments and environment together, so an
  environment whose names and values (each counted as `NAME=VALUE` and its NUL) add up to
  more than 256 KiB beyond the editor's own MUST be refused whole as a failed run (its
  outcome in the log, R22: `direnv: the environment is N KiB, more than 256 KiB; not used`), the previous environment kept.
  Otherwise every program started in the root (language servers, `compile`, git) fails
  with `Argument list too long`, far from its cause.

### Functions (audit, 2026-11-30)

- **R44.** `edom-envrc-status` MUST give, for the current buffer's directory, the string
  `on` (loaded), `loading`, `error` (failed), `blocked`, `denied`, `untrusted`, or `none`
  (no status: no root, the mode off, direnv missing, or a directory on another machine),
  as `envrc-status` (R23) and the segment (R24) see it; it takes no arguments (`bad-input`
  otherwise), starts nothing and changes nothing (`pure`). `on`, `error` and `none` are
  envrc.el's own three states.

## 5. State and persistence

In memory: per directory its root and when it was looked up; per root its entry; the
missing mark; the refusals said; the last 50 runs; queued notices; changed roots; the
pending allow question. Nothing is written by the package; direnv's own allow list
(`direnv allow`/`deny`) is direnv's, under its `XDG_DATA_HOME`.

## 6. Errors

| Kind | Message | When |
|---|---|---|
| `envrc` | `Project environments from direnv are off in this edom` | R16 |
| `envrc` | `No .envrc in DIR or above it` | R16 |
| `bad-input` | `edom-envrc-status takes no arguments` | R44 |
| the core's untrusted kind | the core's message for `direnv` | R17, R19 |
| (echo area) | `direnv: MESSAGE`, `... is blocked (M-x envrc-allow)` | R15 |
| (echo area) | `direnv deny failed: MESSAGE` | R18 |
| (entry) | `direnv allow failed: MESSAGE` | R17's allow refused |
| (entry) | `direnv printed more than 16 MiB` | R29 |
| (echo area) | `PATH/.envrc changed while you were asked; ask again (M-x envrc-allow)` | R33 |
| (echo area) | `direnv deny failed: Cannot start a thread for direnv` | R32 |

## 7. Security

An `.envrc` is a shell script. direnv runs as principal `envrc`, which may run only
`direnv` (its manifest), through the process choke point. No direnv runs for a root the
owner has not trusted, whatever direnv's own allow list says (R4, R17, R19), and the choke
point is told the run executes the root's code (`runs_code_from`). Allowing is asked by a
prompt only the owner's typed keys answer (R17), never by a package, a macro or the remote
client. A buffer remote control opened starts nothing until the owner acts in it (R14).
The log keeps only stderr, which names variables but not their values when direnv writes
it; what the `.envrc` itself writes there is its own (R36). A malicious repository's
`.envrc` runs nothing until the owner trusts the directory and allows the file (R34), and
an allow approves only the content asked about (R33); once both are given it runs with
the owner's rights (threat model, "a process grant is a code-execution grant"). Its
output is bounded (R29 to R31) and its values go only to programs started there (R35).
Taking trust back ends what still runs there (R39); a deny is never overtaken by the allow
it follows (R40); what the script writes to stderr reaches the echo area cleaned and cut
(R41); and a refused process request starts no direnv (R42).

## 8. Performance

- **P1.** The editor's thread MUST never wait for direnv (R12); after a command it looks
  up a cached root (R2) and stats the root's watches (P3). Unchecked by a bench.
- **P2.** The segment's status costs a cached lookup; the source notes 14 µs for a buffer
  with no file (a root lookup). Not measured by a test.
- **P3.** After each command the editor's thread MUST do at most: one root lookup (a
  `stat` per ancestor, at most every 2 s, R2) and, for a `Ready` root, one `stat` per watch
  (at most 1024, R31). It holds the package's lock meanwhile, and so does a worker thread
  in `env_for`, so a slow file system under a watch stalls the editor.

## 9. Conformance

Tests are in `tests/envrc.rs` (E) and `tests/direnv.rs` (D);
unit tests in `src/lib.rs` (U).

| Rule | Test |
|---|---|
| R1 | E `envrc_global_mode_turns_environments_on_and_off` |
| R2 | unchecked |
| R3 | D `a_child_in_a_project_gets_its_environment_computed_once` (outside the project) |
| R4 | D `a_blocked_envrc_is_reported_and_its_children_get_nothing`; E `trust_declined_means_no_allow_question_and_no_direnv` |
| R5 | D `a_child_in_a_project_gets_its_environment_computed_once`, `the_real_direnv_sets_a_variable_and_a_changed_envrc_is_blocked_again` |
| R6 | D `a_child_in_a_project_gets_its_environment_computed_once` |
| R7 | U `watches_decode_from_what_direnv_printed`, `base64_url_decodes_with_and_without_padding`, `the_export_sets_and_unsets_and_the_command_wins` |
| R8 | U `direnv_errors_lose_their_colours_and_prefix`; D `a_blocked_envrc_is_reported_and_its_children_get_nothing` |
| R9 | unchecked |
| R10 | D `without_direnv_installed_nothing_is_shown_or_tried_again` |
| R11 | E `a_blocked_envrc_is_said_once_with_the_way_to_allow_it` (blocked); the 5 s retry unchecked |
| R12 | D `a_child_started_while_the_environment_is_computed_does_not_wait`, `a_reader_off_the_editors_thread_waits_for_the_environment` |
| R13 | unchecked |
| R14 | E `allow_in_an_untrusted_directory_asks_for_trust_first`; remote control's hold unchecked here |
| R15 | E `a_blocked_envrc_is_said_once_with_the_way_to_allow_it`; D `a_language_server_waits_for_its_projects_environment` |
| R16 | unchecked |
| R17 | E `allow_asks_by_a_typed_key_and_runs_direnv_allow_for_the_envrc_directory`, `no_is_the_first_answer_and_allows_nothing`, `allow_in_an_untrusted_directory_asks_for_trust_first`, `trust_declined_means_no_allow_question_and_no_direnv` |
| R18 | E `deny_drops_the_environment_at_once` |
| R19 | E `reload_computes_again_without_a_change_and_new_programs_get_the_new_environment`, `reload_all_computes_every_known_environment` |
| R20 | E `a_reload_that_changes_the_environment_names_the_servers_running_in_it` |
| R21 | E `a_reload_that_changes_the_environment_names_the_servers_running_in_it` |
| R22 | E `the_log_keeps_what_direnv_wrote_and_no_values`; the 50/200 limits unchecked |
| R23 | E `envrc_status_says_what_direnv_did_for_the_buffers_directory` (blocked and loaded) |
| R24 | unchecked |
| R25 | D `a_child_started_while_the_environment_is_computed_does_not_wait`, `a_reader_off_the_editors_thread_waits_for_the_environment` |
| R26 | E `envrc_global_mode_turns_environments_on_and_off` (on by default, mode off) |
| P1, P2 | unchecked |

| R27 | unchecked as a whole; its transitions partly by the tests of R5, R10, R11, R18, R19 |
| R28 | E `a_reload_stops_the_run_it_overtakes` |
| R29 | E `more_than_16_mib_of_output_fails_the_run` (export; allow and deny unchecked) |
| R30 | U `variables_with_bad_names_are_dropped_and_counted` |
| R31 | U `watches_are_capped_with_the_envrc_first` |
| R32 | unchecked (a thread that cannot start cannot be made in a test) |
| R33 | E `an_envrc_changed_during_the_allow_question_is_not_allowed` |
| R34 | E `trust_declined_means_no_allow_question_and_no_direnv`, D `a_blocked_envrc_is_reported_and_its_children_get_nothing` |
| R35 | E `the_log_keeps_what_direnv_wrote_and_no_values` (the log only) |
| R36 | U `every_escape_sequence_and_control_character_is_removed` |
| R37 | unchecked |
| R38 | unchecked here |
| P3 | U `watches_are_capped_with_the_envrc_first` (the bound); the stats unchecked |
| R39 | unchecked |
| R40 | unchecked |
| R41 | unchecked |
| R42 | unchecked |
| R43 | `src/lib.rs::tests::the_export_sets_and_unsets_and_the_command_wins` |
| R44 | E `edom_envrc_status_names_the_state_of_the_buffers_environment` |

Unchecked: R2, R9, R13, R16, R24, R32, R37 to R42, P1, P2 wholly; R11's retry, R14's hold,
R22's limits, R23's other states, R27, R29's allow and deny, R35 beyond the log, P3's stats
partly.

## 10. Divergences

Resolved on 2026-11-21 (branch `package-fixes`):

- **D2 (resolved).** Roots, watches and the allow question's `.envrc` are looked at through
  the broker's file access (R2), and the facade test forbids `std::fs` and `std::net` in
  packages (`packages/api/tests/facade.rs::packages_reach_files_and_the_network_only_through_the_broker`).
- **D3 (resolved).** A reload, an allow or a deny stops the run it overtakes, and turning
  the mode off stops every run (R28; E `a_reload_stops_the_run_it_overtakes`). No time
  limit was added (R28 says why).
- **D4 (resolved).** `export json` is read up to 16 MiB, and what allow and deny print is
  dropped as it comes (R29; E `more_than_16_mib_of_output_fails_the_run`).
- **D5 (resolved).** Bad names are dropped and counted (R30;
  U `variables_with_bad_names_are_dropped_and_counted`).
- **D6 (resolved).** Watches are capped at 1024, the `.envrc` first (R31;
  U `watches_are_capped_with_the_envrc_first`); P1 now says the watches are stat'd.
- **D7 (resolved).** A deny thread that cannot start is said (R32); unchecked by a test.
- **D8 (resolved).** The `yes` compares the `.envrc`'s length and modification time with
  those when asked (R33; E `an_envrc_changed_during_the_allow_question_is_not_allowed`).
  A change between that check and direnv's own reading of the file is not seen.
- **D9 (resolved).** Every escape sequence and control character but tab is removed (R36;
  U `every_escape_sequence_and_control_character_is_removed`).

Found in the third pass (2026-11-21); the rules stand, the code is to follow.

- **D10: resolved on 2026-11-22 (branch `data-and-packages`), untested.** A
  `TrustChanged` hook stops every run in flight in a root no longer trusted, drops its
  `Loading` entry so its outcome finds nothing to finish, and says so; the pending allow
  question is not forgotten yet. The text as found:
- **D10 (R39).** The package subscribes to no `TrustChanged` (`enable`,
  `src/lib.rs:1567-1574`: `PostCommand`, `BackgroundPoll`, `Waker`,
  `Questions`): a run in flight keeps running after `untrust-directory`, and `finish`
  (`:798-863`) stores its outcome. R4's check on every answer keeps the values from
  programs; the code keeps running.
- **D11 (R40).** `deny` kills the run in flight (`stop_run`, `lib.rs:416`) and at once
  starts `direnv deny` on a new thread (`:426-433`) without waiting for the killed
  `direnv allow` child (`reload`'s thread, `:382-386`) to end.
- **D12 (R41).** `direnv_error` (`lib.rs:873-891`) keeps the whole line, and `strip_ansi`
  (`:896-922`) keeps format characters; `poll` shows it as `direnv: MESSAGE` (`:1208`).
- **D13 (R42).** `ProcessAccess::spawn_as` computes the environment before it checks the
  principal (`core/src/process.rs:586-587`: `in_project` then `check`), so a guarded
  package's refused request in a trusted root whose watches changed starts `direnv
  export json`.

Found in the third pass of 2026-11-22, by reading the code; the rule stands, the code is
to follow:

- **D14 (R43).** Resolved (fourth round): `parse_export` refuses an environment whose variables set (`NAME=VALUE` and a NUL each) add up to more than 256 KiB, `direnv: the environment is N KiB, more than 256 KiB; not used`, as a failed run. As found: `parse_export` (`src/lib.rs:984-1021`) bounds the
  output at 16 MiB (R29) and checks names and NULs (R30) but not the environment's size:
  an `.envrc` that exports a few MiB (a large `PATH`-like list, a file's contents read into
  a variable) is taken, and each program then started in the root fails to start.

### Ninth pass (2026-11-24)

The code was read again for a missing directory or principal that falls back to running
direnv: every run that executes an `.envrc` (`export`, `allow`) is marked
`runs_code_from(root)` (`src/lib.rs:520`, `:749`) and goes through the
process choke point, which refuses it for an untrusted root whoever asks. The tests use
`MemProcesses` below that choke point, so the trust rules (R4, R34, R42) are tested at the
real boundary.

- **D15 (R17, R14; test does not cross the boundary).** R17's test
  (`tests/envrc.rs::allow_asks_by_a_typed_key_and_runs_direnv_allow_for_the_envrc_directory`)
  shows that `exit-minibuffer` run in the core without a key does not answer the allow
  question, and that the owner's `RET` does. The ways another principal types are not
  tried: the Lisp host's `run-command`, keys a remote-control client feeds, a keyboard
  macro's keys, system text. R14's hold (a buffer remote control opened) is unchecked
  here. Found by reading.
