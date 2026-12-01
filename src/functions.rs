//! The function of this package other code calls, exported to the registry (edom decision
//! 0184, docs/spec/packages/envrc.md R44). envrc.el has no public function its users call
//! for the state of a buffer (its `envrc--status` is internal), so the one export is
//! edom's own, named `edom-envrc-...` (design §8.7).

use edom_api::{here, Ed, Effect, Function, ProjectEnvStatus, Value, WireError, BAD_INPUT};

pub(crate) fn define(ed: &mut Ed) -> Result<(), WireError> {
    ed.define_function(
        Function::new(
            "edom-envrc-status",
            "The state of direnv's environment for the current buffer's directory, as a \
             string: \"on\" (loaded), \"loading\", \"error\" (direnv failed), \"blocked\" or \
             \"denied\" (the .envrc is not allowed), \"untrusted\" (edom does not trust the \
             directory), or \"none\" (no environment: no .envrc, envrc-global-mode off, or a \
             directory on another machine). \"on\", \"error\" and \"none\" are envrc.el's \
             three states.",
            here!(),
        )
        .effect(Effect::Pure)
        .run(|ed, args| {
            if !args.is_empty() {
                return Err(WireError::new(
                    BAD_INPUT,
                    "edom-envrc-status takes no arguments",
                ));
            }
            let buffer = ed.current_buffer();
            let status = ed
                .local_default_directory(buffer)
                .and_then(|dir| ed.project_env_status_in(&dir));
            Ok(Value::Str(
                match status {
                    Some(ProjectEnvStatus::Active) => "on",
                    Some(ProjectEnvStatus::Loading) => "loading",
                    Some(ProjectEnvStatus::Failed(_)) => "error",
                    Some(ProjectEnvStatus::Blocked { denied: false }) => "blocked",
                    Some(ProjectEnvStatus::Blocked { denied: true }) => "denied",
                    Some(ProjectEnvStatus::Untrusted) => "untrusted",
                    None => "none",
                }
                .to_owned(),
            ))
        }),
    )
}
