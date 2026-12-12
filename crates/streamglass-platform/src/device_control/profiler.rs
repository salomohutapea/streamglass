//! How hard an app is working: processor use, memory, and on Android how smoothly it draws.
//! One reading per call; the UI keeps the history. Each platform reads it its own way.

use crate::runner::{BoxFuture, PlatformError};

/// One reading of an app.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProfileSample {
    /// Share of one processor core, so a busy app can pass 100.
    pub cpu_percent: f32,
    pub memory_bytes: u64,
    /// Share of frames drawn on time since the app started; Android only.
    pub smooth_percent: Option<f32>,
}

/// Reads [`ProfileSample`]s for an app on a device.
pub trait AppProfiler: Send + Sync {
    fn sample<'a>(
        &'a self,
        device_id: &'a str,
        app_id: &'a str,
    ) -> BoxFuture<'a, Result<ProfileSample, PlatformError>>;
}

/// An app id goes into commands, so only package and bundle id characters are allowed.
pub fn check_app_id(app_id: &str) -> Result<(), PlatformError> {
    let ok = !app_id.is_empty()
        && app_id.len() <= 200
        && app_id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && app_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(PlatformError::InvalidInput(format!(
            "Invalid bundle id: {app_id}"
        )))
    }
}

/// `12M`, `1.5G`, `800K`, with the trailing `+` or `-` that macOS `top` adds.
#[must_use]
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim().trim_end_matches(['+', '-']);
    let (number, unit) = text.split_at(text.find(|c: char| c.is_ascii_alphabetic())?);
    let value: f64 = number.parse().ok()?;
    let scale = match unit {
        "B" => 1.,
        "K" => 1024.,
        "M" => 1024. * 1024.,
        "G" => 1024. * 1024. * 1024.,
        _ => return None,
    };
    Some((value * scale) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_from_top_are_read_in_bytes() {
        assert_eq!(parse_size("182M+"), Some(182 * 1024 * 1024));
        assert_eq!(parse_size("1.5G"), Some(1_610_612_736));
        assert_eq!(parse_size("800K-"), Some(800 * 1024));
        assert_eq!(parse_size("12"), None);
        assert_eq!(parse_size("12X"), None);
    }

    #[test]
    fn only_plain_app_ids_are_accepted() {
        assert!(check_app_id("com.example.app").is_ok());
        assert!(check_app_id("com.example.app; rm -rf").is_err());
        assert!(check_app_id("").is_err());
        assert!(check_app_id("-n").is_err());
        assert!(check_app_id("--help").is_err());
    }
}
