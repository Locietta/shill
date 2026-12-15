//! shill: persistent warm shell engine for `shill --mcp-worker`.
//!
//! Keeps a pristine template `brush_core::Shell` initialized inside a dedicated worker
//! process so MCP `bash` calls avoid per-command `CreateProcessW`, Tokio runtime creation,
//! builtin registration, and temp-file state round trips while running every command inside
//! a clean top-level shell clone (`depth == 0`) with zero command-local state leakage.

use std::path::{Path, PathBuf};

use brush_builtins::ShellBuilderExt as _;
use brush_core::openfiles::{OpenFile, OpenFiles};
use brush_core::options::RuntimeOptions;
use brush_core::traps::TrapSignal;
use brush_core::variables::ShellVariable;

use crate::brushctl::ShellBuilderBrushBuiltinExt as _;
use crate::{bundled, error_formatter, productinfo, session_state};

type BrushShellExtensions = brush_core::extensions::ShellExtensionsImpl<error_formatter::Formatter>;
type BrushShell = brush_core::Shell<BrushShellExtensions>;

/// Result of executing one command inside [`WorkerShell`].
pub struct WorkerExecResult {
    /// Exit status of the command (after any `EXIT` trap).
    pub exit_code: i32,
    /// Working directory after the command finished.
    pub cwd: PathBuf,
    /// Exported environment snapshot (present when `capture_state` is true).
    pub env: Option<Vec<(String, String)>>,
    /// Serialized functions, aliases, and non-default options (when `capture_state` is true).
    pub state: Option<String>,
    /// Names of currently defined shell functions and aliases (when `capture_state` is true).
    pub defined_commands: Option<Vec<String>>,
}

/// Persistent warm shell host inside `--mcp-worker`.
pub struct WorkerShell {
    /// Pristine initialized shell (no host env, O(1) shared `Arc` builtin registry) used to
    /// materialize clean top-level shells without retaining command-local state.
    template: BrushShell,
    /// Current committed session shell (pristine template + session cwd/exports/funcs/aliases/options).
    base_shell: BrushShell,
    /// Baseline options captured from the fully initialized template (e.g. `extglob = true`)
    /// so `serialize_state` accurately tracks both `shopt -s` and `shopt -u` changes.
    baseline_options: RuntimeOptions,
    /// Last Windows drive prefix for which `\tmp` was ensured.
    #[cfg(windows)]
    last_tmp_drive: Option<std::ffi::OsString>,
}

impl WorkerShell {
    /// Builds a fresh warm `WorkerShell` with bundled coreutils shims registered.
    pub async fn new(cwd: &Path, restore_state: &str) -> std::io::Result<Self> {
        bundled::install_default_providers();

        // Build an env-free pristine template once (shares the O(1) Arc builtin registry).
        let template_builder =
            brush_core::Shell::builder_with_extensions::<BrushShellExtensions>()
                .command_string_mode(true)
                .profile(brush_core::ProfileLoadBehavior::Skip)
                .rc(brush_core::RcLoadBehavior::Skip)
                .do_not_inherit_env(true)
                .working_dir(cwd.to_path_buf())
                .maybe_shell_name(Some("bash".to_owned()))
                .shell_product_display_str(productinfo::get_product_display_str())
                .error_formatter(error_formatter::Formatter { use_color: false })
                .shell_version(env!("CARGO_PKG_VERSION").to_owned())
                .default_builtins(brush_builtins::BuiltinSet::BashMode)
                .brush_builtins();

        let mut template = template_builder.build().await.map_err(std::io::Error::other)?;
        bundled::register_shims(&mut template);
        set_null_std_fds(&mut template);

        // Capture baseline options from the fully initialized shell (includes `extglob = true`).
        let baseline_options = template.options().clone();

        // Build the initial base_shell inheriting the worker process's environment.
        let mut base_shell = template.clone_top_level();
        let initial_env: Vec<(String, String)> = std::env::vars().collect();
        apply_exported_env(&mut base_shell, &initial_env);
        let _ = base_shell.set_working_dir(cwd);

        let mut worker = Self {
            template,
            base_shell,
            baseline_options,
            #[cfg(windows)]
            last_tmp_drive: None,
        };

        if !restore_state.is_empty() {
            worker.apply_restore_state(restore_state).await;
        }

        Ok(worker)
    }

    /// Replaces the worker's committed `base_shell` from a parent snapshot (cwd, exported env,
    /// and serialized functions/aliases/options).
    pub async fn sync_base(
        &mut self,
        cwd: &Path,
        env: &[(String, String)],
        restore_state: &str,
    ) -> std::io::Result<()> {
        let mut shell = self.template.clone_top_level();
        apply_exported_env(&mut shell, env);
        shell
            .set_working_dir(cwd)
            .or_else(|err| {
                // shill: a saved directory may have disappeared between workers.
                // Recover only on sync, leaving explicit per-call cwd overrides strict.
                if err
                    .as_io_error()
                    .is_none_or(|e| e.kind() != std::io::ErrorKind::NotFound)
                {
                    return Err(err);
                }
                let path = shell.absolute_path(cwd);
                match path.ancestors().skip(1).find(|dir| dir.is_dir()) {
                    Some(parent) => shell.set_working_dir(parent),
                    None => shell.set_working_dir(std::env::temp_dir()),
                }
            })
            .map_err(|e| std::io::Error::other(format!("failed to set working directory: {e}")))?;
        self.base_shell = shell;

        if !restore_state.is_empty() {
            self.apply_restore_state(restore_state).await;
        }

        Ok(())
    }

    async fn apply_restore_state(&mut self, state: &str) {
        let mut params = self.base_shell.default_exec_params();
        if let Ok(null) = brush_core::openfiles::null() {
            params.set_fd(OpenFiles::STDIN_FD, null.clone());
            params.set_fd(OpenFiles::STDOUT_FD, null.clone());
            params.set_fd(OpenFiles::STDERR_FD, null);
        }
        self.base_shell.options_mut().exit_on_nonzero_command_exit = false;
        self.base_shell.options_mut().expand_aliases = true;
        let _ = self
            .base_shell
            .run_string(
                state.to_owned(),
                &brush_core::SourceInfo::from("shill-mcp-restore"),
                &params,
            )
            .await;
        self.base_shell.options_mut().exit_on_nonzero_command_exit = false;
        self.base_shell.options_mut().expand_aliases = true;
        self.base_shell.traps_mut().remove_handlers(TrapSignal::Exit);
    }

    #[cfg(windows)]
    fn ensure_drive_tmp(&mut self, dir: &Path) {
        let Some(std::path::Component::Prefix(prefix)) = dir.components().next() else {
            return;
        };
        let p = prefix.as_os_str();
        if self.last_tmp_drive.as_deref() == Some(p) {
            return;
        }
        let mut tmp = p.to_owned();
        tmp.push("\\tmp");
        let tmp_path = PathBuf::from(tmp);
        if !tmp_path.is_dir() {
            let _ = std::fs::create_dir(&tmp_path);
        }
        self.last_tmp_drive = Some(p.to_owned());
    }

    /// Executes a command inside a fresh top-level shell clone (`depth == 0`) so command-local
    /// state (`set --`, `readonly`, `declare -n`, `unset IFS`, `trap ... ERR`, extra fds) never
    /// leaks across calls.
    ///
    /// When `!isolated`, commits only the documented session state (`cwd`, exported env,
    /// functions, aliases, and shell options) onto `self.base_shell`.
    pub async fn exec_command(
        &mut self,
        command: &str,
        cwd_override: Option<&Path>,
        out_path: &Path,
        err_path: &Path,
        isolated: bool,
        capture_state: bool,
    ) -> std::io::Result<WorkerExecResult> {
        // Clone a fresh top-level shell (`depth == 0`) for every command so `exec`,
        // `BASH_SUBSHELL`, positional args, traps, readonly locals, and fds are 100% isolated.
        let mut run_shell = self.base_shell.clone_top_level();

        if let Some(dir) = cwd_override {
            run_shell.set_working_dir(dir).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("`cwd` does not exist or cannot be entered: {} ({e})", dir.display()),
                )
            })?;
        }
        #[cfg(windows)]
        self.ensure_drive_tmp(run_shell.working_dir());

        let out_file = std::fs::File::create(out_path)?;
        let err_file = std::fs::File::create(err_path)?;

        let exit_code = run_one_command(&mut run_shell, command, out_file, err_file).await;
        // Cancel any unopened process-substitution listeners so `true <(:)` never leaks handles,
        // and let any connected `>(cmd)` output substitutions finish flushing stdout.
        brush_core::sys::cancel_unconnected_psubs();
        brush_core::sys::wait_for_write_psubs(std::time::Duration::from_secs(2));

        let cwd = run_shell.working_dir().to_path_buf();

        if isolated {
            drop(run_shell);
            return Ok(WorkerExecResult {
                exit_code,
                cwd,
                env: None,
                state: None,
                defined_commands: None,
            });
        }

        // Commit ONLY the documented session state (cwd, exported env, funcs, aliases, options)
        // onto a fresh top-level clone of `self.template` — zero leakage of command-local state.
        let exported_env = run_shell.exported_environment();
        let state_script = if capture_state {
            Some(session_state::serialize_state(
                &run_shell,
                &self.baseline_options,
            ))
        } else {
            None
        };
        let defined_commands = if capture_state {
            let mut defs: Vec<String> = run_shell
                .funcs()
                .iter()
                .map(|(k, _)| k.clone())
                .chain(run_shell.aliases().keys().cloned())
                .collect();
            defs.sort_unstable();
            defs.dedup();
            Some(defs)
        } else {
            None
        };

        let mut next_base = self.template.clone_top_level();
        apply_exported_env(&mut next_base, &exported_env);
        let _ = next_base.set_working_dir(&cwd);
        *next_base.funcs_mut() = run_shell.funcs().clone();
        *next_base.aliases_mut() = run_shell.aliases().clone();
        *next_base.options_mut() = run_shell.options().clone();
        next_base.options_mut().exit_on_nonzero_command_exit = false;
        next_base.options_mut().expand_aliases = true;
        self.base_shell = next_base;
        drop(run_shell);

        Ok(WorkerExecResult {
            exit_code,
            cwd,
            env: capture_state.then_some(exported_env),
            state: state_script,
            defined_commands,
        })
    }
}

fn set_null_std_fds(shell: &mut BrushShell) {
    if let Ok(null) = brush_core::openfiles::null() {
        let fds = shell.open_files_mut();
        fds.set_fd(OpenFiles::STDIN_FD, null.clone());
        fds.set_fd(OpenFiles::STDOUT_FD, null.clone());
        fds.set_fd(OpenFiles::STDERR_FD, null);
    }
}

fn apply_exported_env(shell: &mut BrushShell, env: &[(String, String)]) {
    let filtered: Vec<(String, String)> = env
        .iter()
        .filter(|(k, _)| {
            !matches!(k.as_str(), "PWD" | "OLDPWD" | "SHLVL" | "_")
                && !(k.starts_with("BASH_FUNC_") && k.ends_with("%%"))
        })
        .cloned()
        .collect();
    for (k, v) in brush_core::sys::normalize_exported_env(filtered) {
        let mut var = ShellVariable::new(v);
        var.export();
        let _ = shell.set_env_global(&k, var);
    }
}

async fn run_one_command(
    shell: &mut BrushShell,
    command: &str,
    out_file: std::fs::File,
    err_file: std::fs::File,
) -> i32 {
    let out_open = OpenFile::from(out_file);
    let err_open = OpenFile::from(err_file);
    let null_in = brush_core::openfiles::null().ok();

    {
        let fds = shell.open_files_mut();
        if let Some(ref null) = null_in {
            fds.set_fd(OpenFiles::STDIN_FD, null.clone());
        }
        fds.set_fd(OpenFiles::STDOUT_FD, out_open.clone());
        fds.set_fd(OpenFiles::STDERR_FD, err_open.clone());
    }

    let mut params = shell.default_exec_params();
    if let Some(null) = null_in {
        params.set_fd(OpenFiles::STDIN_FD, null);
    }
    params.set_fd(OpenFiles::STDOUT_FD, out_open);
    params.set_fd(OpenFiles::STDERR_FD, err_open.clone());

    shell.options_mut().exit_on_nonzero_command_exit = false;
    shell.options_mut().expand_aliases = true;
    shell.traps_mut().remove_handlers(TrapSignal::Exit);
    shell.set_last_exit_status(0);

    // Push a command-string call-stack frame so multiline `$LINENO` and diagnostics match `-c`.
    shell.start_command_string_mode();
    let run_res = shell
        .run_string(
            command.to_owned(),
            &brush_core::SourceInfo::from("bash"),
            &params,
        )
        .await;
    let _ = shell.end_command_string_mode();

    let mut exit_code = match run_res {
        Ok(res) => i32::from(u8::from(res.exit_code)),
        Err(e) => {
            let mut err_writer = err_open;
            let _ = shell.display_error(&mut err_writer, &e);
            shell.set_last_exit_status(1);
            1
        }
    };

    if let Ok(Some(trap_status)) = shell.run_exit_trap().await {
        exit_code = i32::from(trap_status);
    }

    drop(params);
    set_null_std_fds(shell);

    exit_code
}

#[cfg(test)]
mod tests {
    use super::WorkerShell;

    #[test]
    fn missing_session_directory_recovers_but_override_fails() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("existing");
        std::fs::create_dir(&parent)?;
        let missing = parent.join("gone").join("nested");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let mut worker = WorkerShell::new(root.path(), "").await?;
            worker.sync_base(&missing, &[], "").await?;
            assert_eq!(worker.base_shell.working_dir(), parent);
            let result = worker
                .exec_command(
                    "true",
                    Some(&missing),
                    &root.path().join("out"),
                    &root.path().join("err"),
                    true,
                    false,
                )
                .await;
            assert!(matches!(result, Err(e) if e.kind() == std::io::ErrorKind::NotFound));
            Ok(())
        })
    }
}
