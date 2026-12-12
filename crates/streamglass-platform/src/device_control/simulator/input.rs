//! Touch, drag, typing and the Home button on iPhone simulators. Simulators have no built-in
//! command line for touches, so this uses Facebook's `idb` when it is installed and otherwise
//! reports that the screen can only be watched.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use super::{SimulatorDriver, udid_of};
use crate::device_control::input::{
    DeviceInput, DeviceKey, InputSupport, ScreenPoint, check_typed_text, clamp_drag_millis,
};
use crate::runner::{self, BoxFuture, PlatformError};

const QUICK: Duration = Duration::from_secs(20);
const IDB_PATHS: [&str; 3] = [
    "/opt/homebrew/bin/idb",
    "/usr/local/bin/idb",
    ".local/bin/idb",
];

pub const IDB_MISSING: &str = "Touching the iPhone screen needs a free helper tool that is not installed yet. Press Install in the box above. You can still watch the screen.";

/// Where `idb` comes from: searched for, or fixed by a caller such as a test.
#[derive(Debug, Clone, Default)]
pub enum IdbSource {
    #[default]
    Search,
    Fixed(Option<String>),
}

impl IdbSource {
    pub(super) fn find(
        &self,
        exists: impl Fn(&Path) -> bool,
        home: Option<&Path>,
    ) -> Option<String> {
        match self {
            Self::Fixed(path) => path.clone(),
            Self::Search => IDB_PATHS
                .iter()
                .map(|p| {
                    if p.starts_with('/') {
                        PathBuf::from(p)
                    } else {
                        home.map_or_else(|| PathBuf::from(p), |h| h.join(p))
                    }
                })
                .find(|p| exists(p))
                .and_then(|p| p.to_str().map(str::to_string)),
        }
    }
}

#[derive(Deserialize)]
struct Described {
    screen_dimensions: Dimensions,
}

#[derive(Deserialize)]
struct Dimensions {
    width_points: Option<f64>,
    height_points: Option<f64>,
    width: f64,
    height: f64,
    density: Option<f64>,
}

/// Screen size in points, which is what `idb` taps use.
pub(super) fn parse_points(json: &str) -> Option<(u32, u32)> {
    let d = serde_json::from_str::<Described>(json)
        .ok()?
        .screen_dimensions;
    let scale = d.density.filter(|s| *s > 0.0).unwrap_or(1.0);
    let w = d.width_points.unwrap_or(d.width / scale);
    let h = d.height_points.unwrap_or(d.height / scale);
    (w >= 1.0 && h >= 1.0).then(|| (w.round() as u32, h.round() as u32))
}

fn button_name(key: DeviceKey) -> Result<&'static str, PlatformError> {
    match key {
        DeviceKey::Home => Ok("HOME"),
        other => Err(PlatformError::InvalidInput(format!(
            "{} is not available on an iPhone simulator",
            other.label()
        ))),
    }
}

impl SimulatorDriver {
    fn idb(&self) -> Result<String, PlatformError> {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        self.idb
            .find(|p| p.is_file(), home.as_deref())
            .ok_or_else(|| PlatformError::Command(IDB_MISSING.into()))
    }

    async fn run_idb(&self, args: &[&str]) -> Result<String, PlatformError> {
        let idb = self.idb()?;
        runner::run_trimmed(self.runner.as_ref(), &idb, args, QUICK).await
    }

    /// The screen size never changes on a simulator, so it is read once per device.
    async fn point_size(&self, udid: &str) -> Result<(u32, u32), PlatformError> {
        if let Some(size) = self.sizes.lock().get(udid) {
            return Ok(*size);
        }
        let size = self.read_point_size(udid).await?;
        self.sizes.lock().insert(udid.to_string(), size);
        Ok(size)
    }

    async fn read_point_size(&self, udid: &str) -> Result<(u32, u32), PlatformError> {
        let json = self
            .run_idb(&["describe", "--udid", udid, "--json"])
            .await?;
        parse_points(&json)
            .ok_or_else(|| PlatformError::Command("Could not read the screen size".into()))
    }
}

impl DeviceInput for SimulatorDriver {
    fn support<'a>(&'a self, _device_id: &'a str) -> BoxFuture<'a, InputSupport> {
        Box::pin(async move {
            match self.idb() {
                Ok(_) => InputSupport::Ready,
                Err(_) => InputSupport::ViewOnly {
                    reason: IDB_MISSING.into(),
                },
            }
        })
    }

    fn tap<'a>(
        &'a self,
        device_id: &'a str,
        at: ScreenPoint,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let udid = udid_of(device_id)?;
            self.known_booted(device_id).await?;
            let (w, h) = self.point_size(udid).await?;
            let (x, y) = at.in_pixels(w, h);
            self.run_idb(&["ui", "tap", "--udid", udid, &x.to_string(), &y.to_string()])
                .await?;
            Ok(())
        })
    }

    fn drag<'a>(
        &'a self,
        device_id: &'a str,
        from: ScreenPoint,
        to: ScreenPoint,
        millis: u32,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let udid = udid_of(device_id)?;
            self.known_booted(device_id).await?;
            let (w, h) = self.point_size(udid).await?;
            let (x1, y1) = from.in_pixels(w, h);
            let (x2, y2) = to.in_pixels(w, h);
            let seconds = format!("{:.2}", f64::from(clamp_drag_millis(millis)) / 1000.0);
            self.run_idb(&[
                "ui",
                "swipe",
                "--udid",
                udid,
                "--duration",
                &seconds,
                &x1.to_string(),
                &y1.to_string(),
                &x2.to_string(),
                &y2.to_string(),
            ])
            .await?;
            Ok(())
        })
    }

    fn type_text<'a>(
        &'a self,
        device_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            check_typed_text(text)?;
            let udid = udid_of(device_id)?;
            self.known_booted(device_id).await?;
            self.run_idb(&["ui", "text", "--udid", udid, "--", text])
                .await?;
            Ok(())
        })
    }

    fn press<'a>(
        &'a self,
        device_id: &'a str,
        key: DeviceKey,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let button = button_name(key)?;
            let udid = udid_of(device_id)?;
            self.known_booted(device_id).await?;
            self.run_idb(&["ui", "button", "--udid", udid, button])
                .await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_size_uses_points() {
        let json = r#"{"screen_dimensions":{"width":1206,"height":2622,"density":3.0,"width_points":402,"height_points":874}}"#;
        assert_eq!(parse_points(json), Some((402, 874)));
        let no_points = r#"{"screen_dimensions":{"width":1206,"height":2622,"density":3.0}}"#;
        assert_eq!(parse_points(no_points), Some((402, 874)));
        assert_eq!(parse_points("not json"), None);
    }

    #[test]
    fn idb_is_found_in_known_places_only() {
        let in_homebrew = |p: &Path| p == Path::new("/opt/homebrew/bin/idb");
        assert_eq!(
            IdbSource::Search.find(in_homebrew, None).as_deref(),
            Some("/opt/homebrew/bin/idb")
        );
        let in_home = |p: &Path| p == Path::new("/Users/qa/.local/bin/idb");
        assert_eq!(
            IdbSource::Search
                .find(in_home, Some(Path::new("/Users/qa")))
                .as_deref(),
            Some("/Users/qa/.local/bin/idb")
        );
        assert_eq!(IdbSource::Search.find(|_| false, None), None);
        assert_eq!(
            IdbSource::Fixed(Some("/x/idb".into()))
                .find(|_| false, None)
                .as_deref(),
            Some("/x/idb")
        );
    }

    #[test]
    fn only_home_has_an_iphone_button() {
        assert_eq!(button_name(DeviceKey::Home).unwrap(), "HOME");
        assert!(button_name(DeviceKey::Back).is_err());
        assert!(button_name(DeviceKey::RotateLeft).is_err());
    }

    #[test]
    fn the_missing_tool_message_is_plain() {
        assert!(IDB_MISSING.contains("watch"));
        assert!(!IDB_MISSING.ends_with('…'));
    }
}
