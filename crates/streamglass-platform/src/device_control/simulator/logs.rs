//! Simulator logs through `log stream` inside the simulator.

use super::super::logs::{AppProcesses, LogCommand, LogFormat, LogProvider};
use super::{QUICK, SimulatorDriver, XCRUN, native, parse_apps};
use crate::runner::{BoxFuture, PlatformError};

impl LogProvider for SimulatorDriver {
    fn log_command<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<LogCommand, PlatformError>> {
        Box::pin(async move {
            let device = self.booted(device_id).await?;
            let args = [
                "simctl",
                "spawn",
                native(&device),
                "log",
                "stream",
                "--style",
                "ndjson",
                "--level",
                "info",
            ];
            Ok(LogCommand {
                program: XCRUN.to_string(),
                args: args.iter().map(ToString::to_string).collect(),
                format: LogFormat::AppleNdjson,
            })
        })
    }

    fn app_processes<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
    ) -> BoxFuture<'a, Result<AppProcesses, PlatformError>> {
        Box::pin(async move {
            let device = self.booted(device_id).await?;
            let text = self.simctl(&["listapps", native(&device)], QUICK).await?;
            let names = parse_apps(&text)?
                .into_iter()
                .find(|app| app.bundle_id == bundle_id)
                .and_then(|app| app.process_name)
                .into_iter()
                .collect();
            Ok(AppProcesses {
                names,
                pids: Vec::new(),
                tag_prefix: Some(bundle_id.to_string()),
            })
        })
    }
}
