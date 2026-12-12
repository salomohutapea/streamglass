//! Android logs through `logcat`.

use super::super::logs::{AppProcesses, LogCommand, LogFormat, LogProvider};
use super::{AndroidDriver, QUICK};
use crate::runner::{BoxFuture, PlatformError, shell_quote};

/// Recent lines logcat replays before following new ones.
const BACKLOG_LINES: &str = "500";

impl LogProvider for AndroidDriver {
    fn log_command<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<LogCommand, PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let tools = self.tools().await?;
            Ok(LogCommand {
                program: tools.adb,
                args: [
                    "-s",
                    serial.as_str(),
                    "logcat",
                    "-v",
                    "threadtime",
                    "-T",
                    BACKLOG_LINES,
                ]
                .iter()
                .map(ToString::to_string)
                .collect(),
                format: LogFormat::Logcat,
            })
        })
    }

    fn app_processes<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<AppProcesses, PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let out = self
                .shell(&serial, &format!("pidof {}", shell_quote(bundle_id)), QUICK)
                .await
                .unwrap_or_default();
            Ok(AppProcesses {
                names: vec![bundle_id.to_string()],
                pids: out
                    .split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect(),
                tag_prefix: None,
            })
        })
    }
}
