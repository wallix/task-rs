//! Compilation of the variable set visible to a task.
//!
//! [`Compiler`] resolves the layered variables that a task sees, in Go's order:
//! process environment, special vars (`TASK`, `ROOT_DIR`, …), taskfile env,
//! taskfile vars, include vars, and finally the task's own vars and the call
//! vars. Each layer is templated against the accumulated result so later layers
//! can reference earlier ones. Dynamic (`sh:`) variables are evaluated by
//! running the shell and caching the output, keyed by the command string.
//!
//! Ports Go `compiler.go`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::ast::{Task, Var, Vars};
use crate::call::Call;
use crate::env;
use crate::execext::{self, RunCommandOptions};
use crate::filepathext;
use crate::logger::{Color, Logger};
use crate::templater::Cache;
use crate::version;
use crate::yaml::Value;

/// An error raised while compiling a task's variables.
#[derive(Debug)]
pub enum CompilerError {
    /// Templating a variable value failed.
    Template(crate::templater::TemplaterError),
    /// A dynamic (`sh:`) variable's command failed.
    DynamicVar {
        /// The failing command.
        command: String,
        /// The underlying execution error. Boxed to keep `CompilerError`
        /// under clippy's 128-byte `result_large_err` threshold: the shell
        /// error inside it is 120 bytes on its own.
        source: Box<execext::Error>,
    },
}

impl CompilerError {
    /// Names `task` in a refused `CHECKSUM` read (see
    /// [`TemplaterError::in_task`](crate::templater::TemplaterError::in_task)).
    #[must_use]
    pub fn in_task(self, task: &str) -> Self {
        match self {
            Self::Template(err) => Self::Template(err.in_task(task)),
            other => other,
        }
    }
}

impl std::fmt::Display for CompilerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Template(err) => write!(f, "{err}"),
            Self::DynamicVar { command, source } => {
                write!(f, "task: Command \"{command}\" failed: {source}")
            }
        }
    }
}

impl std::error::Error for CompilerError {}

/// Resolves the variables a task sees, evaluating and caching dynamic vars.
///
/// The dynamic-variable cache is shared (behind a mutex) so repeated
/// compilations reuse shell results, matching the Go `Compiler`.
#[derive(Clone)]
pub struct Compiler {
    /// The root working directory of the executor.
    pub dir: String,
    /// The path of the entrypoint Taskfile relative to `dir`.
    pub entrypoint: String,
    /// The directory the user invoked `task` from.
    pub user_working_dir: String,
    /// The taskfile-level environment variables.
    pub taskfile_env: Vars,
    /// The taskfile-level variables.
    pub taskfile_vars: Vars,
    /// Whether task env/vars override the inherited process environment.
    pub env_precedence: bool,
    /// Cache of dynamic-variable command output, keyed by the command string.
    dynamic_cache: Arc<Mutex<HashMap<String, String>>>,
    /// The patterns each `sh:` entry command printed ([`Self::glob_command`]).
    glob_cache: Arc<Mutex<HashMap<GlobCommand, GlobCell>>>,
    /// Patterns from [`GLOB_HANDOFF_ENV`] survive [`Self::reset_cache`] because
    /// rerunning their commands here would subject them to the caller's sandbox.
    inherited_globs: Arc<HashMap<GlobCommand, Vec<String>>>,
    /// Parse error from [`GLOB_HANDOFF_ENV`], reported if a command fails.
    inherited_error: Option<String>,
    /// Suppresses repeat warnings about omitted entries.
    handoff_overflowed: Arc<AtomicBool>,
}

/// Carries resolved `sh:` patterns for `sources` and `sandbox.reads` to nested
/// `task` processes so they can reuse them under the caller's sandbox rules.
pub const GLOB_HANDOFF_ENV: &str = "TASK_SH_PATTERNS";

/// Byte budget for the environment variable. A child resolves omitted entries
/// on demand.
const GLOB_HANDOFF_MAX: usize = 64 * 1024;

/// Cache key for a `sh:` pattern command. The key uses declared `env` and
/// `dotenv` values because the ambient environment can differ in a child.
#[derive(Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
struct GlobCommand {
    command: String,
    dir: std::path::PathBuf,
    env: Vec<String>,
}

/// One entry of [`GLOB_HANDOFF_ENV`].
#[derive(serde::Serialize, serde::Deserialize)]
struct GlobHandoff {
    #[serde(flatten)]
    key: GlobCommand,
    patterns: Vec<String>,
}

/// Concurrent compilations share the first successful result.
type GlobCell = Arc<tokio::sync::OnceCell<Vec<String>>>;

/// Errors expanding a `sh:` entry in `sources` or `sandbox.reads`.
#[derive(Debug)]
pub enum GlobCommandError {
    /// The command rendered empty.
    NoCommand,
    /// Command failure after a cache miss. `sandboxed` records the presence
    /// of the caller's handoff and `handoff_error` records any parse error.
    Failed {
        source: Box<execext::Error>,
        sandboxed: bool,
        handoff_error: Option<String>,
    },
    /// Its output is not UTF-8.
    NotUtf8,
    /// It printed no pattern.
    Empty,
    /// It printed a `value:` line, which `sources` reads as a checksum value
    /// rather than a pattern.
    ValueLine(String),
    /// It printed an `exclude:` line without a pattern.
    EmptyExclude,
}

impl std::fmt::Display for GlobCommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCommand => write!(f, "the command rendered empty"),
            Self::Failed {
                source,
                sandboxed,
                handoff_error,
            } => {
                write!(f, "command failed: {source}")?;
                match handoff_error {
                    Some(e) => write!(
                        f,
                        " (ran in the caller's sandbox. Invalid {GLOB_HANDOFF_ENV}: {e})"
                    ),
                    None if *sandboxed => write!(
                        f,
                        " (ran in the caller's sandbox because the caller did not pass its \
                         patterns. Check whether the patterns fit in {GLOB_HANDOFF_ENV} and \
                         list this task with `task:` in the caller's sources)"
                    ),
                    None => Ok(()),
                }
            }
            Self::NotUtf8 => write!(f, "the command's output is not UTF-8"),
            Self::Empty => write!(f, "the command printed no pattern"),
            Self::ValueLine(line) => write!(f, "the command printed {line:?}, not a pattern"),
            Self::EmptyExclude => write!(f, "the command printed `exclude:` without a pattern"),
        }
    }
}

impl Compiler {
    /// Creates a compiler for the given taskfile layers.
    pub fn new(
        dir: String,
        entrypoint: String,
        user_working_dir: String,
        taskfile_env: Vars,
        taskfile_vars: Vars,
        env_precedence: bool,
    ) -> Self {
        Self {
            dir,
            entrypoint,
            user_working_dir,
            taskfile_env,
            taskfile_vars,
            env_precedence,
            dynamic_cache: Arc::new(Mutex::new(HashMap::new())),
            glob_cache: Arc::new(Mutex::new(HashMap::new())),
            inherited_globs: Arc::default(),
            inherited_error: None,
            handoff_overflowed: Arc::default(),
        }
        .inheriting(std::env::var(GLOB_HANDOFF_ENV).ok().as_deref())
    }

    /// Loads the caller's [`GLOB_HANDOFF_ENV`] entries, if present.
    fn inheriting(mut self, json: Option<&str>) -> Self {
        if let Some(json) = json {
            match serde_json::from_str::<Vec<GlobHandoff>>(json) {
                Ok(entries) => {
                    self.inherited_globs =
                        Arc::new(entries.into_iter().map(|e| (e.key, e.patterns)).collect());
                }
                Err(e) => self.inherited_error = Some(e.to_string()),
            }
        }
        self
    }

    /// Encodes inherited and locally resolved entries as a JSON list for
    /// [`GLOB_HANDOFF_ENV`], up to [`GLOB_HANDOFF_MAX`] bytes. Returns a
    /// warning the first time it skips an entry.
    pub fn glob_handoff(&self) -> (String, Option<String>) {
        let mut entries: Vec<GlobHandoff> = self
            .inherited_globs
            .iter()
            .map(|(key, patterns)| GlobHandoff {
                key: key.clone(),
                patterns: patterns.clone(),
            })
            .collect();
        if let Ok(cache) = self.glob_cache.lock() {
            // Failed commands leave no value. Inherited keys bypass this cache.
            entries.extend(cache.iter().filter_map(|(key, cell)| {
                Some(GlobHandoff {
                    key: key.clone(),
                    patterns: cell.get()?.clone(),
                })
            }));
        }
        entries.sort_by(|a, b| {
            (&a.key.command, &a.key.dir, &a.key.env).cmp(&(&b.key.command, &b.key.dir, &b.key.env))
        });
        let mut json = String::from("[");
        let mut passed = 0_usize;
        for entry in &entries {
            let Ok(item) = serde_json::to_string(entry) else {
                continue;
            };
            // Reserve room for a comma and the closing bracket.
            if json.len().saturating_add(item.len()).saturating_add(2) > GLOB_HANDOFF_MAX {
                continue;
            }
            passed = passed.saturating_add(1);
            if json.len() > 1 {
                json.push(',');
            }
            json.push_str(&item);
        }
        json.push(']');
        let left_out = entries.len().saturating_sub(passed);
        let warning = (left_out > 0 && !self.handoff_overflowed.swap(true, Ordering::Relaxed))
            .then(|| {
                format!(
                    "{GLOB_HANDOFF_ENV} leaves out {left_out} of {} sh: entries (limit \
                     {GLOB_HANDOFF_MAX} bytes). A nested task runs a missing entry's command \
                     in its sandbox",
                    entries.len()
                )
            });
        (json, warning)
    }

    /// Clears dynamic variables and locally cached `sh:` patterns. Inherited
    /// patterns survive the reset. Ports Go `ResetCache`.
    pub fn reset_cache(&self) {
        if let Ok(mut cache) = self.dynamic_cache.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.glob_cache.lock() {
            cache.clear();
        }
    }

    /// Resolves the taskfile-level variables (no task or call context), with
    /// dynamic vars evaluated. Ports Go `GetTaskfileVariables`.
    pub async fn get_taskfile_variables(&self, logger: &mut Logger) -> Result<Vars, CompilerError> {
        self.get_variables(None, None, true, logger).await
    }

    /// Resolves the variables visible to `task` when invoked via `call`, with
    /// dynamic vars evaluated. Ports Go `GetVariables`.
    pub async fn get_variables(
        &self,
        task: Option<&Task>,
        call: Option<&Call>,
        evaluate_sh_vars: bool,
        logger: &mut Logger,
    ) -> Result<Vars, CompilerError> {
        self.compile(task, call, evaluate_sh_vars, logger).await
    }

    /// Resolves the variables without evaluating dynamic vars, so it never runs
    /// a shell. Ports Go `FastGetVariables`.
    pub async fn fast_get_variables(
        &self,
        task: Option<&Task>,
        call: Option<&Call>,
        logger: &mut Logger,
    ) -> Result<Vars, CompilerError> {
        self.compile(task, call, false, logger).await
    }

    /// The shared implementation behind the public `*get_variables` methods.
    async fn compile(
        &self,
        task: Option<&Task>,
        call: Option<&Call>,
        evaluate_sh_vars: bool,
        logger: &mut Logger,
    ) -> Result<Vars, CompilerError> {
        let mut result = env::get_environ();
        for (k, v) in self.special_vars(task, call) {
            result.set(
                k,
                Var {
                    value: Some(Value::String(v)),
                    ..Default::default()
                },
            );
        }
        // A run's compile refuses CHECKSUM where it cannot have a value; a fast
        // one (`--summary`, prompts) renders it unset there, whatever the
        // environment holds.
        if task.is_some() {
            set_pending_checksum(&mut result);
        }

        // The task's directory, used when resolving that task's own vars so
        // dynamic vars run in the right place. Only needed with a task.
        let task_dir = match task {
            Some(t) => {
                let mut cache = Cache::new(result.clone());
                cache.set_dialect(t.dialect);
                cache.set_lenient(!evaluate_sh_vars);
                let dirs = cache.field("dir").replace_vec(&t.dirs);
                if let Some(err) = cache.err() {
                    return Err(CompilerError::Template(err.clone()));
                }
                let mut stack = Vec::with_capacity(dirs.len().saturating_add(1));
                stack.push(self.dir.clone());
                stack.extend(dirs);
                Some(
                    filepathext::join_dirs(&stack)
                        .to_string_lossy()
                        .into_owned(),
                )
            }
            None => None,
        };

        // Apply the taskfile env then vars, resolved against the root dir.
        // A task's CHECKSUM stays pending, whatever var of that name a layer
        // sets.
        let reserved = |k: &str| task.is_some() && k == "CHECKSUM";
        let taskfile_env = self.taskfile_env.clone();
        for (k, v) in taskfile_env.all().filter(|(k, _)| !reserved(k)) {
            self.range_var(
                &mut result,
                "env",
                k,
                v,
                &self.dir,
                evaluate_sh_vars,
                logger,
            )
            .await?;
        }
        let taskfile_vars = self.taskfile_vars.clone();
        for (k, v) in taskfile_vars.all().filter(|(k, _)| !reserved(k)) {
            self.range_var(
                &mut result,
                "vars",
                k,
                v,
                &self.dir,
                evaluate_sh_vars,
                logger,
            )
            .await?;
        }

        if let Some(t) = task {
            if let Some(include_vars) = &t.include_vars {
                for (k, v) in include_vars.all().filter(|(k, _)| !reserved(k)) {
                    self.range_var(
                        &mut result,
                        "vars",
                        k,
                        v,
                        &self.dir,
                        evaluate_sh_vars,
                        logger,
                    )
                    .await?;
                }
            }
            if let Some(included_vars) = &t.included_taskfile_vars {
                let dir = task_dir.as_deref().unwrap_or(&self.dir);
                for (k, v) in included_vars.all().filter(|(k, _)| !reserved(k)) {
                    self.range_var(&mut result, "vars", k, v, dir, evaluate_sh_vars, logger)
                        .await?;
                }
            }
        }

        let (Some(t), Some(call)) = (task, call) else {
            return Ok(result);
        };

        for (k, v) in call.vars.all().filter(|(k, _)| !reserved(k)) {
            self.range_var(
                &mut result,
                "vars",
                k,
                v,
                &self.dir,
                evaluate_sh_vars,
                logger,
            )
            .await?;
        }
        if let Some(task_vars) = &t.vars {
            let dir = task_dir.as_deref().unwrap_or(&self.dir);
            for (k, v) in task_vars.all().filter(|(k, _)| !reserved(k)) {
                self.range_var(&mut result, "vars", k, v, dir, evaluate_sh_vars, logger)
                    .await?;
            }
        }
        Ok(result)
    }

    /// Resolves a single variable and stores it in `result`. Templating happens
    /// against the current `result`, so a var may reference earlier layers.
    /// `layer` (`vars` or `env`) names where it is declared in errors.
    /// Ports the closure returned by Go `getRangeFunc`.
    #[allow(clippy::too_many_arguments)]
    async fn range_var(
        &self,
        result: &mut Vars,
        layer: &str,
        key: &str,
        var: &Var,
        dir: &str,
        evaluate_sh_vars: bool,
        logger: &mut Logger,
    ) -> Result<(), CompilerError> {
        // The variable renders in its own file's dialect, stamped at read time.
        let mut cache = Cache::new(result.clone());
        cache.set_dialect(var.dialect);
        cache.set_lenient(!evaluate_sh_vars);
        cache.field(format!("{layer}: {key}"));
        let new_var = cache.replace_var(var);

        // When not evaluating dynamic vars, store the static value (or an empty
        // string when nil) while preserving `sh` so summaries can show it.
        if !evaluate_sh_vars {
            let value = new_var.value.clone().or(Some(Value::String(String::new())));
            result.set(
                key.to_string(),
                Var {
                    value,
                    sh: new_var.sh.clone(),
                    ..Default::default()
                },
            );
            return Ok(());
        }

        if let Some(err) = cache.err() {
            return Err(CompilerError::Template(err.clone()));
        }

        // A static value (or a non-dynamic var) is stored directly.
        if new_var.value.is_some() || new_var.sh.is_none() {
            result.set(
                key.to_string(),
                Var {
                    value: new_var.value.clone(),
                    ..Default::default()
                },
            );
            return Ok(());
        }

        // The var is dynamic: run the shell (or reuse the cached output).
        let env_list = env::get_from_vars(result, self.env_precedence);
        let static_value = self
            .handle_dynamic_var(&new_var, dir, env_list, logger)
            .await?;
        result.set(
            key.to_string(),
            Var {
                value: Some(Value::String(static_value)),
                ..Default::default()
            },
        );
        Ok(())
    }

    /// Resolves a dynamic (`sh:`) variable to its command output, caching by the
    /// command string. A per-var `dir` overrides the supplied `dir`. A single
    /// trailing newline is trimmed. Ports Go `HandleDynamicVar`.
    pub async fn handle_dynamic_var(
        &self,
        var: &Var,
        dir: &str,
        env_list: Vec<String>,
        logger: &mut Logger,
    ) -> Result<String, CompilerError> {
        let Some(command) = var.sh.as_ref().filter(|s| !s.is_empty()) else {
            return Ok(String::new());
        };

        if let Ok(cache) = self.dynamic_cache.lock()
            && let Some(result) = cache.get(command)
        {
            return Ok(result.clone());
        }

        let run_dir = if var.dir.is_empty() {
            dir.to_string()
        } else {
            var.dir.clone()
        };

        let stdout = SharedBuf::default();
        let opts = RunCommandOptions {
            command: command.clone(),
            dir: Some(std::path::PathBuf::from(run_dir)),
            env: split_env(env_list),
            posix_opts: Vec::new(),
            bash_opts: Vec::new(),
            stdout: execext::Stdio::Capture(Box::new(stdout.clone())),
            stderr: execext::Stdio::Inherit,
            sandbox: None,
        };
        execext::run_command(opts)
            .await
            .map_err(|source| CompilerError::DynamicVar {
                command: command.clone(),
                source: Box::new(source),
            })?;

        // Trim a single trailing newline (CRLF or LF) so command output is
        // easy to embed in later shell commands.
        let raw = stdout.into_string();
        let trimmed = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(&raw)
            .to_string();

        if let Ok(mut cache) = self.dynamic_cache.lock() {
            cache.insert(command.clone(), trimmed.clone());
        }
        logger.verbose_errf(
            Color::Magenta,
            &format!("task: dynamic variable: {command:?} result: {trimmed:?}\n"),
        );

        Ok(trimmed)
    }

    /// Runs a `sources` or `sandbox.reads` command outside the sandbox in
    /// `dir` with `env_list`. Each trimmed, nonblank stdout line is a pattern.
    /// Sorting and deduplicating keeps the fingerprint independent of output order.
    /// Compilations and task references reuse successful results for the same
    /// command, directory and task environment (`task_env`) until
    /// [`Self::reset_cache`]. Callers retry failures. A nested `task` checks
    /// [`GLOB_HANDOFF_ENV`] first. On a miss, the caller's sandbox still
    /// applies when the command runs.
    pub async fn glob_command(
        &self,
        field: &str,
        command: &str,
        dir: &std::path::Path,
        task_env: Vec<String>,
        env_list: Vec<String>,
        logger: &mut Logger,
    ) -> Result<Vec<String>, GlobCommandError> {
        if command.trim().is_empty() {
            return Err(GlobCommandError::NoCommand);
        }
        // A child may reach the same directory through a symlink.
        let key = GlobCommand {
            command: command.to_string(),
            dir: std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()),
            env: task_env,
        };
        if let Some(patterns) = self.inherited_globs.get(&key) {
            return Ok(patterns.clone());
        }
        // A poisoned cache still lets the caller run the command.
        let cell = match self.glob_cache.lock() {
            Ok(mut cache) => Arc::clone(cache.entry(key.clone()).or_default()),
            Err(_) => GlobCell::default(),
        };
        let result = cell
            .get_or_try_init(|| async {
                let stdout = SharedBuf::default();
                let opts = RunCommandOptions {
                    command: key.command.clone(),
                    dir: Some(dir.to_path_buf()),
                    env: split_env(env_list),
                    posix_opts: Vec::new(),
                    bash_opts: Vec::new(),
                    stdout: execext::Stdio::Capture(Box::new(stdout.clone())),
                    stderr: execext::Stdio::Inherit,
                    sandbox: None,
                };
                execext::run_command(opts)
                    .await
                    .map_err(|e| GlobCommandError::Failed {
                        source: Box::new(e),
                        sandboxed: std::env::var_os(GLOB_HANDOFF_ENV).is_some(),
                        handoff_error: self.inherited_error.clone(),
                    })?;
                let output = String::from_utf8(stdout.into_bytes())
                    .map_err(|_| GlobCommandError::NotUtf8)?;
                let mut globs = Vec::new();
                for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if line.starts_with("value:") {
                        return Err(GlobCommandError::ValueLine(line.to_string()));
                    }
                    // Keep the prefix so nested tasks can recognize inherited exclusions.
                    globs.push(match line.strip_prefix(EXCLUDE_PREFIX) {
                        Some(pattern) => match pattern.trim_start() {
                            "" => return Err(GlobCommandError::EmptyExclude),
                            pattern => format!("{EXCLUDE_PREFIX}{pattern}"),
                        },
                        None => line.to_string(),
                    });
                }
                globs.sort_unstable();
                globs.dedup();
                if globs.is_empty() {
                    return Err(GlobCommandError::Empty);
                }
                logger.verbose_errf(
                    Color::Magenta,
                    &format!("task: {field} command: {command:?} result: {globs:?}\n"),
                );
                Ok(globs)
            })
            .await;
        match result {
            Ok(globs) => Ok(globs.clone()),
            Err(e) => {
                // Drop the empty cell so the cache holds successes only, unless
                // a reset or a concurrent caller has replaced it already.
                if let Ok(mut cache) = self.glob_cache.lock()
                    && cache.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell))
                {
                    cache.remove(&key);
                }
                Err(e)
            }
        }
    }

    /// Builds the special variables injected into every compilation
    /// (`TASK_EXE`, `ROOT_DIR`, `TASK`, …). Ports Go `getSpecialVars`.
    fn special_vars(&self, task: Option<&Task>, call: Option<&Call>) -> Vec<(String, String)> {
        let root_taskfile = filepathext::smart_join(&self.dir, &self.entrypoint)
            .to_string_lossy()
            .into_owned();
        let task_exe = std::env::args()
            .next()
            .unwrap_or_default()
            .replace('\\', "/");

        let mut vars = vec![
            ("TASK_EXE".to_string(), task_exe),
            ("ROOT_TASKFILE".to_string(), root_taskfile),
            ("ROOT_DIR".to_string(), self.dir.clone()),
            (
                "USER_WORKING_DIR".to_string(),
                self.user_working_dir.clone(),
            ),
            (
                "TASK_VERSION".to_string(),
                version::get_version().to_string(),
            ),
        ];

        match task {
            Some(t) => {
                let mut stack = Vec::with_capacity(t.dirs.len().saturating_add(1));
                stack.push(self.dir.clone());
                stack.extend(t.dirs.iter().cloned());
                let task_dir = filepathext::join_dirs(&stack)
                    .to_string_lossy()
                    .into_owned();
                let taskfile = t
                    .location
                    .as_ref()
                    .map(|l| l.taskfile.clone())
                    .unwrap_or_default();
                let taskfile_dir = parent_dir(&taskfile);
                vars.push(("TASK".to_string(), t.task.clone()));
                vars.push(("TASK_DIR".to_string(), task_dir));
                vars.push(("TASKFILE".to_string(), taskfile));
                vars.push(("TASKFILE_DIR".to_string(), taskfile_dir));
            }
            None => {
                vars.push(("TASK".to_string(), String::new()));
                vars.push(("TASK_DIR".to_string(), String::new()));
                vars.push(("TASKFILE".to_string(), String::new()));
                vars.push(("TASKFILE_DIR".to_string(), String::new()));
            }
        }

        let alias = call.map(|c| c.task.clone()).unwrap_or_default();
        vars.push(("ALIAS".to_string(), alias));
        vars
    }
}

/// Sets a task's `CHECKSUM` to [`PENDING_CHECKSUM`](crate::templater::PENDING_CHECKSUM),
/// which only its late fields may read until the run computes the value.
pub(crate) fn set_pending_checksum(vars: &mut Vars) {
    vars.set(
        "CHECKSUM".to_string(),
        Var {
            value: Some(Value::String(
                crate::templater::PENDING_CHECKSUM.to_string(),
            )),
            ..Default::default()
        },
    );
}

const EXCLUDE_PREFIX: &str = "exclude:";

/// Strips the exclusion prefix from a [`Compiler::glob_command`] result.
/// Returns `None` for an include.
pub fn exclude_pattern(printed: &str) -> Option<&str> {
    printed.strip_prefix(EXCLUDE_PREFIX)
}

/// Splits a `KEY=VALUE` list into `(name, value)` pairs for the shell.
fn split_env(list: Vec<String>) -> Vec<(String, String)> {
    list.into_iter()
        .map(|entry| match entry.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (entry, String::new()),
        })
        .collect()
}

/// Returns the parent directory of `path` as a string, mirroring Go's
/// `filepath.Dir`. An empty path yields `.`.
fn parent_dir(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    std::path::Path::new(path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string())
}

/// A thread-safe byte sink used to capture dynamic-variable command output.
#[derive(Clone, Default)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    /// Consumes the buffer and returns its contents as a lossy UTF-8 string.
    fn into_string(self) -> String {
        String::from_utf8_lossy(&self.into_bytes()).into_owned()
    }

    /// Consumes the buffer and returns its contents.
    fn into_bytes(self) -> Vec<u8> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    }
}

impl std::io::Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut guard) = self.0.lock() {
            guard.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Location, Var, VarElement, Vars};

    fn silent_logger() -> Logger {
        Logger {
            stdout: Box::new(Vec::new()),
            stderr: Box::new(Vec::new()),
            ..Default::default()
        }
    }

    fn static_var(v: &str) -> Var {
        Var {
            value: Some(Value::String(v.to_string())),
            ..Default::default()
        }
    }

    fn sh_var(cmd: &str) -> Var {
        Var {
            sh: Some(cmd.to_string()),
            ..Default::default()
        }
    }

    fn compiler(env: Vars, vars: Vars) -> Compiler {
        Compiler::new(
            "/tmp".to_string(),
            "Taskfile.yml".to_string(),
            "/tmp".to_string(),
            env,
            vars,
            false,
        )
    }

    #[tokio::test]
    async fn special_vars_are_present() {
        let c = compiler(Vars::new(), Vars::new());
        let mut logger = silent_logger();
        let result = c.get_taskfile_variables(&mut logger).await.unwrap();
        assert_eq!(
            result.get("ROOT_DIR").and_then(|v| v.value.clone()),
            Some(Value::String("/tmp".to_string()))
        );
        assert_eq!(
            result.get("TASK").and_then(|v| v.value.clone()),
            Some(Value::String(String::new()))
        );
    }

    #[tokio::test]
    async fn later_layers_reference_earlier() {
        let vars = Vars::from_elements([
            VarElement {
                key: "A".to_string(),
                value: static_var("hello"),
            },
            VarElement {
                key: "B".to_string(),
                value: static_var("{{.A}} world"),
            },
        ]);
        let c = compiler(Vars::new(), vars);
        let mut logger = silent_logger();
        let result = c.get_taskfile_variables(&mut logger).await.unwrap();
        assert_eq!(
            result.get("B").and_then(|v| v.value.clone()),
            Some(Value::String("hello world".to_string()))
        );
    }

    #[tokio::test]
    async fn call_vars_and_task_vars_merge() {
        let taskfile_vars = Vars::from_elements([VarElement {
            key: "BASE".to_string(),
            value: static_var("base"),
        }]);
        let c = compiler(Vars::new(), taskfile_vars);
        let task = Task {
            task: "build".to_string(),
            vars: Some(Vars::from_elements([VarElement {
                key: "FROM_TASK".to_string(),
                value: static_var("{{.BASE}}-task"),
            }])),
            location: Some(Location {
                taskfile: "/tmp/Taskfile.yml".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut call = Call::new("build");
        call.vars = Vars::from_elements([VarElement {
            key: "FROM_CALL".to_string(),
            value: static_var("called"),
        }]);
        let mut logger = silent_logger();
        let result = c
            .get_variables(Some(&task), Some(&call), true, &mut logger)
            .await
            .unwrap();
        assert_eq!(
            result.get("FROM_CALL").and_then(|v| v.value.clone()),
            Some(Value::String("called".to_string()))
        );
        assert_eq!(
            result.get("FROM_TASK").and_then(|v| v.value.clone()),
            Some(Value::String("base-task".to_string()))
        );
    }

    #[tokio::test]
    async fn dynamic_var_runs_and_caches() {
        let vars = Vars::from_elements([VarElement {
            key: "DYN".to_string(),
            value: sh_var("echo dynamic-result"),
        }]);
        let c = compiler(Vars::new(), vars);
        let mut logger = silent_logger();
        let result = c.get_taskfile_variables(&mut logger).await.unwrap();
        assert_eq!(
            result.get("DYN").and_then(|v| v.value.clone()),
            Some(Value::String("dynamic-result".to_string()))
        );
        // The command output is cached by command string.
        assert_eq!(
            c.dynamic_cache.lock().unwrap().get("echo dynamic-result"),
            Some(&"dynamic-result".to_string())
        );
    }

    #[tokio::test]
    async fn fast_variables_skip_dynamic() {
        let vars = Vars::from_elements([VarElement {
            key: "DYN".to_string(),
            value: sh_var("echo should-not-run"),
        }]);
        let c = compiler(Vars::new(), vars);
        let mut logger = silent_logger();
        let result = c.fast_get_variables(None, None, &mut logger).await.unwrap();
        // Fast mode leaves the value empty and preserves `sh` for display.
        let dyn_var = result.get("DYN").unwrap();
        assert_eq!(dyn_var.value, Some(Value::String(String::new())));
        assert_eq!(dyn_var.sh.as_deref(), Some("echo should-not-run"));
        // Nothing was executed, so the cache stays empty.
        assert!(c.dynamic_cache.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dynamic_var_failure_is_reported() {
        let vars = Vars::from_elements([VarElement {
            key: "DYN".to_string(),
            value: sh_var("exit 3"),
        }]);
        let c = compiler(Vars::new(), vars);
        let mut logger = silent_logger();
        let err = c.get_taskfile_variables(&mut logger).await.unwrap_err();
        assert!(matches!(err, CompilerError::DynamicVar { .. }));
        assert!(err.to_string().contains("failed"));
    }

    /// A failed `sh:` entry command leaves no cell behind; a success stays.
    #[tokio::test]
    async fn glob_command_caches_successes_only() {
        let c = compiler(Vars::new(), Vars::new());
        let mut logger = silent_logger();
        let dir = std::env::temp_dir();
        let cached = |c: &Compiler| c.glob_cache.lock().unwrap().len();
        let err = c
            .glob_command(
                "sources",
                "exit 3",
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, GlobCommandError::Failed { .. }), "{err}");
        assert_eq!(cached(&c), 0);
        let globs = c
            .glob_command(
                "sources",
                "echo a",
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap();
        assert_eq!(globs, ["a"]);
        assert_eq!(cached(&c), 1);
    }

    /// Printed exclusions retain their prefix and require a nonblank pattern.
    #[tokio::test]
    async fn glob_command_reads_exclude_lines() {
        let c = compiler(Vars::new(), Vars::new());
        let mut logger = silent_logger();
        let dir = std::env::temp_dir();
        let globs = c
            .glob_command(
                "sources",
                "printf 'b/**\\nexclude:  b/x \\n'",
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap();
        assert_eq!(globs, ["b/**", "exclude:b/x"]);
        assert_eq!(exclude_pattern(&globs[1]), Some("b/x"));
        assert_eq!(exclude_pattern(&globs[0]), None);
        let err = c
            .glob_command(
                "sources",
                "echo 'exclude: '",
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, GlobCommandError::EmptyExclude), "{err}");
    }

    fn handoff_json(command: &str, dir: &std::path::Path, patterns: &[&str]) -> String {
        serde_json::to_string(&[GlobHandoff {
            key: GlobCommand {
                command: command.to_string(),
                dir: dir.to_path_buf(),
                env: Vec::new(),
            },
            patterns: patterns.iter().map(|p| p.to_string()).collect(),
        }])
        .unwrap()
    }

    fn handoff_commands(json: &str) -> Vec<String> {
        serde_json::from_str::<Vec<GlobHandoff>>(json)
            .unwrap()
            .into_iter()
            .map(|e| e.key.command)
            .collect()
    }

    /// Inherited patterns survive a reset without rerunning the command.
    #[tokio::test]
    async fn glob_command_takes_inherited_patterns() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let c = compiler(Vars::new(), Vars::new()).inheriting(Some(&handoff_json(
            "exit 3",
            &dir,
            &["x/**"],
        )));
        let mut logger = silent_logger();
        let globs = c
            .glob_command(
                "sources",
                "exit 3",
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap();
        assert_eq!(globs, ["x/**"]);
        c.reset_cache();
        assert_eq!(c.inherited_globs.len(), 1);
    }

    /// Successful local and inherited entries share one sorted list.
    #[tokio::test]
    async fn glob_handoff_lists_resolved_entries() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let c = compiler(Vars::new(), Vars::new()).inheriting(Some(&handoff_json(
            "echo c",
            &dir,
            &["c"],
        )));
        let mut logger = silent_logger();
        for command in ["echo b", "echo a"] {
            c.glob_command(
                "sources",
                command,
                &dir,
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap();
        }
        c.glob_command(
            "sources",
            "exit 3",
            &dir,
            Vec::new(),
            Vec::new(),
            &mut logger,
        )
        .await
        .unwrap_err();
        let (json, warning) = c.glob_handoff();
        assert_eq!(handoff_commands(&json), ["echo a", "echo b", "echo c"]);
        assert!(warning.is_none());
    }

    /// An oversized entry leaves room for later entries and warns only once.
    #[test]
    fn glob_handoff_leaves_out_what_does_not_fit() {
        let dir = std::path::Path::new("/");
        let big = "x".repeat(GLOB_HANDOFF_MAX);
        let mut entries: Vec<serde_json::Value> =
            serde_json::from_str(&handoff_json("a", dir, &[&big])).unwrap();
        entries.extend(
            serde_json::from_str::<Vec<serde_json::Value>>(&handoff_json("b", dir, &["b"]))
                .unwrap(),
        );
        let c = compiler(Vars::new(), Vars::new())
            .inheriting(Some(&serde_json::to_string(&entries).unwrap()));
        let (json, warning) = c.glob_handoff();
        assert_eq!(handoff_commands(&json), ["b"]);
        assert!(warning.unwrap().contains("leaves out 1 of 2"));
        assert!(c.glob_handoff().1.is_none());
    }

    /// A command failure reports the earlier handoff parse error.
    #[tokio::test]
    async fn glob_command_reports_an_unparsable_handoff() {
        let c = compiler(Vars::new(), Vars::new()).inheriting(Some("{"));
        assert!(c.inherited_globs.is_empty());
        let mut logger = silent_logger();
        let err = c
            .glob_command(
                "sources",
                "exit 3",
                &std::env::temp_dir(),
                Vec::new(),
                Vec::new(),
                &mut logger,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Invalid TASK_SH_PATTERNS"),
            "{err}"
        );
    }

    #[test]
    fn glob_command_failure_hints_at_the_caller() {
        let err = GlobCommandError::Failed {
            source: Box::new(execext::Error::NonZeroExit(1)),
            sandboxed: true,
            handoff_error: None,
        };
        assert!(
            err.to_string()
                .contains("list this task with `task:` in the caller's sources")
        );
        let err = GlobCommandError::Failed {
            source: Box::new(execext::Error::NonZeroExit(1)),
            sandboxed: false,
            handoff_error: None,
        };
        assert!(!err.to_string().contains('('), "{err}");
    }
}
