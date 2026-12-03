//! Injectable command execution abstraction, error types, and test mock runner.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use thiserror::Error;

/// Unified error type for `streamglass-platform`.
#[must_use]
#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("command execution failed: {0}")]
    Command(String),
    #[error("Command failed: {program} (exit {status_code:?}): {stderr}")]
    CommandFailed {
        program: String,
        status_code: Option<i32>,
        stdout: String,
        stderr: String,
    },
    #[error("{0}")]
    ProxyPermission(String),
    #[error("command timed out: {0}")]
    Timeout(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    StorageLimit(String),
    #[error("unsupported on this platform: {0}")]
    Unsupported(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl PlatformError {
    /// Return true if this error represents a macOS proxy permission error (`PROXY_PERMISSION`).
    #[must_use]
    pub fn is_proxy_permission(&self) -> bool {
        matches!(self, Self::ProxyPermission(_))
    }

    /// Return associated stderr text if this error came from a failed command.
    #[must_use]
    pub fn stderr_text(&self) -> &str {
        match self {
            Self::CommandFailed { stderr, .. } => stderr,
            _ => "",
        }
    }

    /// Return combined message and stderr text, matching Node's `execFile` error text matching.
    #[must_use]
    pub fn combined_text(&self) -> String {
        match self {
            Self::CommandFailed {
                program,
                stdout,
                stderr,
                ..
            } => format!("Command failed: {program} {stderr} {stdout}"),
            other => other.to_string(),
        }
    }
}

/// Captured output from executing a subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub status_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    /// Construct a successful output with exit code 0.
    #[must_use]
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status_code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    /// Construct a failed output with exit code 1.
    #[must_use]
    pub fn err(stderr: impl Into<String>) -> Self {
        Self {
            status_code: Some(1),
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }

    /// Return true if the process exited with code 0.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.status_code == Some(0)
    }
}

/// Pinned, `Send`-bound boxed future with an explicit lifetime.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Pinned boxed future returned by [`CommandRunner`] invocations.
pub type CommandFuture<'a> = BoxFuture<'a, Result<CommandOutput, PlatformError>>;

/// Abstraction for executing platform CLI tools (e.g. `networksetup`, `security`, `xcrun`, `adb`,
/// `lsof`, `ps`).
pub trait CommandRunner: Send + Sync {
    /// Execute `program` with `args` in the default environment.
    fn run<'a>(&'a self, program: &'a str, args: &'a [&'a str]) -> CommandFuture<'a>;

    /// Execute `program` with `args` and additional environment overrides `env`.
    fn run_with_env<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        _env: &'a [(&'a str, &'a str)],
    ) -> CommandFuture<'a> {
        self.run(program, args)
    }
}

/// Default Tokio process runner.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioCommandRunner;

impl CommandRunner for TokioCommandRunner {
    fn run<'a>(&'a self, program: &'a str, args: &'a [&'a str]) -> CommandFuture<'a> {
        self.run_with_env(program, args, &[])
    }

    fn run_with_env<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        env: &'a [(&'a str, &'a str)],
    ) -> CommandFuture<'a> {
        Box::pin(async move {
            let mut cmd = tokio::process::Command::new(program);
            cmd.kill_on_drop(true);
            cmd.args(args);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let output = cmd.output().await?;
            Ok(CommandOutput {
                status_code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }
}

/// Run a command with a timeout and fail if exit status is non-zero, returning trimmed stdout.
pub async fn run_trimmed(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String, PlatformError> {
    let fut = runner.run(program, args);
    let output = tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| PlatformError::Timeout(format!("{program} timed out after {timeout:?}")))??;
    if !output.is_success() {
        return Err(PlatformError::CommandFailed {
            program: program.to_string(),
            status_code: output.status_code,
            stdout: output.stdout,
            stderr: output.stderr,
        });
    }
    Ok(output.stdout.trim().to_string())
}

/// Run a command optionally, returning `None` on any execution, timeout, or non-zero exit error.
pub async fn run_optional(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    run_trimmed(runner, program, args, timeout).await.ok()
}

/// Shell single-quote escaping matching `devices.mjs` / `device-setup.mjs`.
#[must_use]
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Testing utilities including [`MockCommandRunner`] for mocking all OS CLI calls.
pub mod testing {
    use parking_lot::Mutex;
    use std::fmt;
    use std::future::Future;
    use std::sync::Arc;

    use super::{CommandFuture, CommandOutput, CommandRunner, PlatformError};

    /// Recorded invocation captured by [`MockCommandRunner`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RecordedCommand {
        pub program: String,
        pub args: Vec<String>,
        pub env: Vec<(String, String)>,
    }

    impl RecordedCommand {
        /// Return `[program, arg1, arg2, ...]` as a single argv vector.
        #[must_use]
        pub fn argv(&self) -> Vec<String> {
            let mut out = Vec::with_capacity(1 + self.args.len());
            out.push(self.program.clone());
            out.extend(self.args.iter().cloned());
            out
        }
    }

    /// Async callback signature used by [`MockCommandRunner`].
    pub type MockHandler =
        Arc<dyn Fn(&str, &[String], &[(String, String)]) -> CommandFuture<'static> + Send + Sync>;

    /// Injectable mock [`CommandRunner`] recording every invocation without touching the host OS.
    #[derive(Clone)]
    pub struct MockCommandRunner {
        recorded: Arc<Mutex<Vec<RecordedCommand>>>,
        handler: MockHandler,
    }

    impl fmt::Debug for MockCommandRunner {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("MockCommandRunner")
                .field("recorded_count", &self.recorded.lock().len())
                .finish()
        }
    }

    impl MockCommandRunner {
        /// Create a mock runner backed by an async handler closure.
        pub fn new<F, Fut>(handler: F) -> Self
        where
            F: Fn(&str, &[String], &[(String, String)]) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = Result<CommandOutput, PlatformError>> + Send + 'static,
        {
            Self {
                recorded: Arc::new(Mutex::new(Vec::new())),
                handler: Arc::new(move |prog, args, env| Box::pin(handler(prog, args, env))),
            }
        }

        /// Create a mock runner backed by a synchronous handler closure.
        pub fn from_sync<F>(handler: F) -> Self
        where
            F: Fn(&str, &[String], &[(String, String)]) -> Result<CommandOutput, PlatformError>
                + Send
                + Sync
                + 'static,
        {
            let handler = Arc::new(handler);
            Self::new(move |prog, args, env| {
                let h = Arc::clone(&handler);
                let p = prog.to_string();
                let a = args.to_vec();
                let e = env.to_vec();
                async move { h(&p, &a, &e) }
            })
        }

        /// Return all recorded invocations so far.
        #[must_use]
        pub fn commands(&self) -> Vec<RecordedCommand> {
            self.recorded.lock().clone()
        }

        /// Return recorded invocations as `[program, arg1, arg2, ...]` vectors.
        #[must_use]
        pub fn argvs(&self) -> Vec<Vec<String>> {
            self.recorded
                .lock()
                .iter()
                .map(RecordedCommand::argv)
                .collect()
        }

        /// Clear recorded invocations.
        pub fn clear(&self) {
            self.recorded.lock().clear();
        }
    }

    impl CommandRunner for MockCommandRunner {
        fn run<'a>(&'a self, program: &'a str, args: &'a [&'a str]) -> CommandFuture<'a> {
            self.run_with_env(program, args, &[])
        }

        fn run_with_env<'a>(
            &'a self,
            program: &'a str,
            args: &'a [&'a str],
            env: &'a [(&'a str, &'a str)],
        ) -> CommandFuture<'a> {
            let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let owned_env: Vec<(String, String)> = env
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            self.recorded.lock().push(RecordedCommand {
                program: program.to_string(),
                args: owned_args.clone(),
                env: owned_env.clone(),
            });
            let handler = Arc::clone(&self.handler);
            let prog = program.to_string();
            Box::pin(async move { handler(&prog, &owned_args, &owned_env).await })
        }
    }
}
