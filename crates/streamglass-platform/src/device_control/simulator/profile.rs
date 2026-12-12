//! Processor and memory of an app on an iPhone simulator. Simulator apps are ordinary
//! processes on this Mac, so the Mac's own `top` reads them once the process is found.

use std::time::Duration;

use super::{SimulatorDriver, udid_of};
use crate::device_control::profiler::{AppProfiler, ProfileSample, check_app_id, parse_size};
use crate::runner::{self, BoxFuture, PlatformError};

const TOP: &str = "/usr/bin/top";
const READ: Duration = Duration::from_secs(10);

/// The process id of `bundle` in `launchctl list` output, whose labels look like
/// `UIKitApplication:com.example.app[0af4][rb-legacy]`.
pub(super) fn find_pid(list: &str, bundle: &str) -> Option<String> {
    let label = format!("UIKitApplication:{bundle}[");
    list.lines().find_map(|line| {
        let mut columns = line.split_whitespace();
        let pid = columns.next()?;
        let name = columns.nth(1)?;
        (name.starts_with(&label) && pid.chars().all(|c| c.is_ascii_digit()))
            .then(|| pid.to_string())
    })
}

/// The last row of `top -l 2 -stats cpu,mem`, which is the reading over the last second.
pub(super) fn parse_top(text: &str) -> Option<(f32, u64)> {
    let row = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut columns = row.split_whitespace();
    let cpu = columns.next()?.parse().ok()?;
    let memory = parse_size(columns.next()?)?;
    Some((cpu, memory))
}

impl AppProfiler for SimulatorDriver {
    fn sample<'a>(
        &'a self,
        device_id: &'a str,
        app_id: &'a str,
    ) -> BoxFuture<'a, Result<ProfileSample, PlatformError>> {
        Box::pin(async move {
            check_app_id(app_id)?;
            let udid = udid_of(device_id)?;
            self.booted(device_id).await?;
            let list = self
                .simctl(&["spawn", udid, "launchctl", "list"], READ)
                .await?;
            let Some(pid) = find_pid(&list, app_id) else {
                return Err(PlatformError::Command(format!(
                    "{app_id} is not running. Open the app on the simulator first."
                )));
            };
            let top = runner::run_trimmed(
                self.runner.as_ref(),
                TOP,
                &["-l", "2", "-s", "1", "-pid", &pid, "-stats", "cpu,mem"],
                READ,
            )
            .await?;
            let (cpu_percent, memory_bytes) = parse_top(&top)
                .ok_or_else(|| PlatformError::Command("Could not read this app's use".into()))?;
            Ok(ProfileSample {
                cpu_percent,
                memory_bytes,
                smooth_percent: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_apps_process_is_found_by_its_bundle_id() {
        let list = "97939\t0\tUIKitApplication:com.apple.Spotlight[ce7a][rb-legacy]\n29955\t0\tUIKitApplication:com.example.travel[0af4][rb-legacy]\n-\t0\tUIKitApplication:com.example.travel2[1111][rb-legacy]\n";
        assert_eq!(find_pid(list, "com.example.travel"), Some("29955".into()));
        assert_eq!(find_pid(list, "com.example.other"), None);
        assert_eq!(find_pid(list, "com.example.travel2"), None);
    }

    #[test]
    fn the_second_top_reading_is_used() {
        let text = "2026/12/12 13:39:17\n\n%CPU MEM\n9.9  100M\nProcesses: 787 total\n2026/12/12 13:39:18\n\n%CPU MEM\n3.5  182M+\n";
        assert_eq!(parse_top(text), Some((3.5, 182 * 1024 * 1024)));
    }
}
