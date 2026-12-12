//! Processor, memory and smoothness of an Android app, from `dumpsys` and `top`.

use super::{AndroidDriver, QUICK};
use crate::device_control::profiler::{AppProfiler, ProfileSample, check_app_id};
use crate::runner::{BoxFuture, PlatformError};

/// The `TOTAL` row of `dumpsys meminfo`: proportional memory in kilobytes.
pub(super) fn parse_meminfo_kb(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next()? == "TOTAL").then(|| words.next()?.parse().ok())?
    })
}

/// The `%CPU` of the app's row in `top -b -n 1 -p PID`.
pub(super) fn parse_top_cpu(text: &str, pid: &str) -> Option<f32> {
    let header = text.lines().find(|l| l.contains("%CPU"))?;
    let words: Vec<&str> = header.split_whitespace().collect();
    let at = words.iter().position(|w| w.contains("%CPU"))?;
    // `S[%CPU]` is the state column with the processor column attached to it.
    let column = if words[at].starts_with("S[") {
        at + 1
    } else {
        at
    };
    let row = text
        .lines()
        .find(|l| l.split_whitespace().next() == Some(pid))?;
    row.split_whitespace().nth(column)?.parse().ok()
}

/// Percent of janky frames in `dumpsys gfxinfo`, turned into percent drawn on time.
pub(super) fn parse_smooth_percent(text: &str) -> Option<f32> {
    let line = text
        .lines()
        .find(|l| l.trim().starts_with("Janky frames:"))?;
    let percent = line
        .split('(')
        .nth(1)?
        .split('%')
        .next()?
        .trim()
        .parse::<f32>()
        .ok()?;
    Some((100. - percent).clamp(0., 100.))
}

impl AppProfiler for AndroidDriver {
    fn sample<'a>(
        &'a self,
        device_id: &'a str,
        app_id: &'a str,
    ) -> BoxFuture<'a, Result<ProfileSample, PlatformError>> {
        Box::pin(async move {
            check_app_id(app_id)?;
            let (serial, _) = self.serial(device_id).await?;
            let pid = self
                .shell(&serial, &format!("pidof {app_id}"), QUICK)
                .await?;
            let pid = pid
                .split_whitespace()
                .next()
                .filter(|p| p.chars().all(|c| c.is_ascii_digit()))
                .map(str::to_string);
            let Some(pid) = pid else {
                return Err(PlatformError::Command(format!(
                    "{app_id} is not running. Open the app on the device first."
                )));
            };
            let memory = self
                .shell(&serial, &format!("dumpsys meminfo {app_id}"), QUICK)
                .await?;
            let top = self
                .shell(&serial, &format!("top -b -n 1 -p {pid}"), QUICK)
                .await?;
            let frames = self
                .shell(&serial, &format!("dumpsys gfxinfo {app_id}"), QUICK)
                .await
                .unwrap_or_default();
            Ok(ProfileSample {
                cpu_percent: parse_top_cpu(&top, &pid).unwrap_or(0.),
                memory_bytes: parse_meminfo_kb(&memory)
                    .ok_or_else(|| PlatformError::Command("Could not read memory use".into()))?
                    * 1024,
                smooth_percent: parse_smooth_percent(&frames),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_comes_from_the_total_row() {
        let text = "        TOTAL    74199    38476     2160    18107   140324    78441\n   TOTAL PSS: 74199\n";
        assert_eq!(parse_meminfo_kb(text), Some(74199));
        assert_eq!(parse_meminfo_kb("no data"), None);
    }

    #[test]
    fn processor_use_comes_from_the_apps_row() {
        let text = "  PID USER         PR  NI VIRT  RES  SHR S[%CPU] %MEM     TIME+ ARGS\n 1113 u0_a191      10 -10  16G 114M  67M S 12.5   5.7   0:07.07 app\n";
        assert_eq!(parse_top_cpu(text, "1113"), Some(12.5));
        assert_eq!(parse_top_cpu(text, "999"), None);
    }

    #[test]
    fn smoothness_is_the_share_of_frames_that_were_not_janky() {
        let text = "Total frames rendered: 519\nJanky frames: 255 (49.13%)\n";
        let smooth = parse_smooth_percent(text).unwrap();
        assert!((smooth - 50.87).abs() < 0.01);
        assert_eq!(parse_smooth_percent("nothing"), None);
    }
}
