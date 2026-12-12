//! Child processes that outlive one command call (recordings, log streams, emulators) and
//! commands whose output is binary.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::runner::{BoxFuture, PlatformError};

const STDERR_LIMIT: u64 = 64 * 1024;

/// Receives each stdout line of a streaming process.
pub type LineSink = Arc<dyn Fn(&str) + Send + Sync>;

/// A spawned process the caller stops later.
pub trait RunningProcess: Send {
    fn pid(&self) -> Option<u32>;

    /// True once the process has exited on its own.
    fn has_exited(&mut self) -> bool;

    fn wait(&mut self) -> BoxFuture<'_, Result<Option<i32>, PlatformError>>;

    fn kill(&mut self) -> BoxFuture<'_, ()>;
}

/// Starts processes the command runner cannot express; injectable so drivers stay testable.
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, program: &str, args: &[&str])
    -> Result<Box<dyn RunningProcess>, PlatformError>;

    /// Start a process whose stdout lines go to `sink` until it exits or is stopped.
    fn spawn_lines(
        &self,
        program: &str,
        args: &[&str],
        sink: LineSink,
    ) -> Result<Box<dyn RunningProcess>, PlatformError>;

    /// Start a process that keeps running after Streamglass quits.
    fn launch_detached(&self, program: &str, args: &[&str]) -> Result<(), PlatformError>;

    /// Run to completion and return stdout bytes, failing past `max_bytes` or `timeout`.
    fn output<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        max_bytes: usize,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, PlatformError>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TokioProcessSpawner;

impl ProcessSpawner for TokioProcessSpawner {
    fn spawn(
        &self,
        program: &str,
        args: &[&str],
    ) -> Result<Box<dyn RunningProcess>, PlatformError> {
        let child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        Ok(Box::new(TokioProcess(child)))
    }

    fn spawn_lines(
        &self,
        program: &str,
        args: &[&str],
        sink: LineSink,
    ) -> Result<Box<dyn RunningProcess>, PlatformError> {
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    sink(&line);
                }
            });
        }
        Ok(Box::new(TokioProcess(child)))
    }

    fn launch_detached(&self, program: &str, args: &[&str]) -> Result<(), PlatformError> {
        tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(false)
            .spawn()?;
        Ok(())
    }

    fn output<'a>(
        &'a self,
        program: &'a str,
        args: &'a [&'a str],
        max_bytes: usize,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, PlatformError>> {
        Box::pin(async move {
            let mut child = tokio::process::Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()?;
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| PlatformError::Command(format!("{program} has no output")))?;
            let mut stderr_pipe = child.stderr.take();
            let read = async {
                let drain_stderr = async {
                    let mut text = String::new();
                    if let Some(err) = stderr_pipe.as_mut() {
                        let _ = err.take(STDERR_LIMIT).read_to_string(&mut text).await;
                        let mut sink = [0_u8; 8192];
                        while matches!(err.read(&mut sink).await, Ok(n) if n > 0) {}
                    }
                    text
                };
                let read_stdout = async {
                    let mut out = Vec::new();
                    let mut chunk = [0_u8; 64 * 1024];
                    loop {
                        let n = stdout.read(&mut chunk).await?;
                        if n == 0 {
                            return Ok(out);
                        }
                        if out.len() + n > max_bytes {
                            return Err(PlatformError::StorageLimit(format!(
                                "The output of {program} is larger than {} MB",
                                max_bytes / (1024 * 1024)
                            )));
                        }
                        out.extend_from_slice(&chunk[..n]);
                    }
                };
                let (out, stderr) = tokio::join!(read_stdout, drain_stderr);
                let out = out?;
                let status = child.wait().await?;
                if status.success() {
                    Ok(out)
                } else {
                    Err(PlatformError::CommandFailed {
                        program: program.to_string(),
                        status_code: status.code(),
                        stdout: String::new(),
                        stderr,
                    })
                }
            };
            tokio::time::timeout(timeout, read).await.map_err(|_| {
                PlatformError::Timeout(format!("{program} timed out after {timeout:?}"))
            })?
        })
    }
}

struct TokioProcess(tokio::process::Child);

impl RunningProcess for TokioProcess {
    fn pid(&self) -> Option<u32> {
        self.0.id()
    }

    fn has_exited(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }

    fn wait(&mut self) -> BoxFuture<'_, Result<Option<i32>, PlatformError>> {
        Box::pin(async move { Ok(self.0.wait().await?.code()) })
    }

    fn kill(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.0.kill().await;
        })
    }
}

#[cfg(test)]
pub mod testing {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use parking_lot::Mutex;

    use super::*;

    /// Records spawned commands; processes stay "running" until killed or waited on.
    #[derive(Default)]
    pub struct MockSpawner {
        pub spawned: Mutex<Vec<Vec<String>>>,
        pub killed: Arc<AtomicBool>,
        pub sinks: Mutex<Vec<LineSink>>,
        pub launched: Mutex<Vec<Vec<String>>>,
        pub outputs: Mutex<Vec<Vec<String>>>,
        pub output_bytes: Mutex<Vec<u8>>,
    }

    impl std::fmt::Debug for MockSpawner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MockSpawner")
                .field("spawned", &self.spawned.lock().len())
                .finish_non_exhaustive()
        }
    }

    impl MockSpawner {
        /// Feed a line to every streaming process started so far.
        pub fn emit(&self, line: &str) {
            for sink in self.sinks.lock().iter() {
                sink(line);
            }
        }
    }

    fn argv(program: &str, args: &[&str]) -> Vec<String> {
        let mut argv = vec![program.to_string()];
        argv.extend(args.iter().map(ToString::to_string));
        argv
    }

    impl ProcessSpawner for MockSpawner {
        fn spawn(
            &self,
            program: &str,
            args: &[&str],
        ) -> Result<Box<dyn RunningProcess>, PlatformError> {
            self.spawned.lock().push(argv(program, args));
            Ok(Box::new(MockProcess {
                killed: self.killed.clone(),
            }))
        }

        fn spawn_lines(
            &self,
            program: &str,
            args: &[&str],
            sink: LineSink,
        ) -> Result<Box<dyn RunningProcess>, PlatformError> {
            self.sinks.lock().push(sink);
            self.spawn(program, args)
        }

        fn launch_detached(&self, program: &str, args: &[&str]) -> Result<(), PlatformError> {
            self.launched.lock().push(argv(program, args));
            Ok(())
        }

        fn output<'a>(
            &'a self,
            program: &'a str,
            args: &'a [&'a str],
            _max_bytes: usize,
            _timeout: Duration,
        ) -> BoxFuture<'a, Result<Vec<u8>, PlatformError>> {
            self.outputs.lock().push(argv(program, args));
            let bytes = self.output_bytes.lock().clone();
            Box::pin(async move { Ok(bytes) })
        }
    }

    struct MockProcess {
        killed: Arc<AtomicBool>,
    }

    impl RunningProcess for MockProcess {
        fn pid(&self) -> Option<u32> {
            Some(4242)
        }

        fn has_exited(&mut self) -> bool {
            self.killed.load(Ordering::SeqCst)
        }

        fn wait(&mut self) -> BoxFuture<'_, Result<Option<i32>, PlatformError>> {
            Box::pin(async { Ok(Some(0)) })
        }

        fn kill(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async move { self.killed.store(true, Ordering::SeqCst) })
        }
    }
}

#[cfg(all(test, unix))]
mod real_tests {
    use super::*;

    #[tokio::test]
    async fn noisy_stderr_does_not_block_output() {
        let script = "head -c 300000 /dev/zero >&2; printf done";
        let out = TokioProcessSpawner
            .output("/bin/sh", &["-c", script], 1024, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(out, b"done");
    }

    #[tokio::test]
    async fn failed_command_reports_bounded_stderr() {
        let script = "head -c 300000 /dev/zero | tr '\\0' 'x' >&2; exit 3";
        let err = TokioProcessSpawner
            .output("/bin/sh", &["-c", script], 1024, Duration::from_secs(10))
            .await
            .unwrap_err();
        assert_eq!(err.stderr_text().len(), STDERR_LIMIT as usize);
    }
}
