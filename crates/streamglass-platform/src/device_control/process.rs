//! Long-running child processes (screen recordings) that outlive a single command call.

use std::process::Stdio;

use crate::runner::{BoxFuture, PlatformError};

/// A spawned process the caller stops later.
pub trait RunningProcess: Send {
    fn pid(&self) -> Option<u32>;

    /// True once the process has exited on its own.
    fn has_exited(&mut self) -> bool;

    fn wait(&mut self) -> BoxFuture<'_, Result<Option<i32>, PlatformError>>;

    fn kill(&mut self) -> BoxFuture<'_, ()>;
}

/// Starts long-running processes; injectable so drivers stay testable.
pub trait ProcessSpawner: Send + Sync {
    fn spawn(&self, program: &str, args: &[&str])
    -> Result<Box<dyn RunningProcess>, PlatformError>;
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
    #[derive(Debug, Default)]
    pub struct MockSpawner {
        pub spawned: Mutex<Vec<Vec<String>>>,
        pub killed: Arc<AtomicBool>,
    }

    impl ProcessSpawner for MockSpawner {
        fn spawn(
            &self,
            program: &str,
            args: &[&str],
        ) -> Result<Box<dyn RunningProcess>, PlatformError> {
            let mut argv = vec![program.to_string()];
            argv.extend(args.iter().map(ToString::to_string));
            self.spawned.lock().push(argv);
            Ok(Box::new(MockProcess {
                killed: self.killed.clone(),
            }))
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
