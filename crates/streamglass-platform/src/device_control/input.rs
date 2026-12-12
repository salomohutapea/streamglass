//! Touch, drag, typing and hardware keys for a live device screen. Positions are fractions of
//! the picture (0 to 1) so callers never need to know the device's pixel size.

use serde::{Deserialize, Serialize};

use super::DeviceKind;
use crate::runner::{BoxFuture, PlatformError};

/// Longest text sent to a device in one go.
pub const MAX_TYPED_CHARS: usize = 500;
/// Drags shorter than this many milliseconds feel like flicks; longer ones like slow scrolls.
pub const MIN_DRAG_MILLIS: u32 = 80;
pub const MAX_DRAG_MILLIS: u32 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceKey {
    Home,
    Back,
    Recents,
    RotateLeft,
    RotateRight,
}

impl DeviceKey {
    pub const ALL: [Self; 5] = [
        Self::Home,
        Self::Back,
        Self::Recents,
        Self::RotateLeft,
        Self::RotateRight,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Back => "Back",
            Self::Recents => "Recent apps",
            Self::RotateLeft => "Rotate left",
            Self::RotateRight => "Rotate right",
        }
    }

    /// The keys a kind of device has. iPhone simulators only expose Home through their tools.
    #[must_use]
    pub fn available_on(kind: DeviceKind) -> Vec<Self> {
        match kind {
            DeviceKind::IosSimulator => vec![Self::Home],
            DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice => Self::ALL.to_vec(),
        }
    }
}

/// A position on the picture as fractions of its width and height.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenPoint {
    pub x: f32,
    pub y: f32,
}

impl ScreenPoint {
    #[must_use]
    pub fn new(x: f32, y: f32) -> Self {
        Self {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        }
    }

    /// Pixel position on a screen of the given size.
    #[must_use]
    pub fn in_pixels(self, width: u32, height: u32) -> (u32, u32) {
        let at = |fraction: f32, size: u32| {
            ((fraction * size as f32).round() as u32).min(size.saturating_sub(1))
        };
        (at(self.x, width), at(self.y, height))
    }
}

/// Whether the screen can be touched or only watched, with the reason in plain words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum InputSupport {
    Ready,
    ViewOnly { reason: String },
}

impl InputSupport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// One thing a person does to the screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InputCommand {
    Tap {
        at: ScreenPoint,
    },
    Drag {
        from: ScreenPoint,
        to: ScreenPoint,
        millis: u32,
    },
    Type {
        text: String,
    },
    Press {
        key: DeviceKey,
    },
}

pub trait DeviceInput: Send + Sync {
    fn support<'a>(&'a self, device_id: &'a str) -> BoxFuture<'a, InputSupport>;

    fn tap<'a>(
        &'a self,
        device_id: &'a str,
        at: ScreenPoint,
    ) -> BoxFuture<'a, Result<(), PlatformError>>;

    fn drag<'a>(
        &'a self,
        device_id: &'a str,
        from: ScreenPoint,
        to: ScreenPoint,
        millis: u32,
    ) -> BoxFuture<'a, Result<(), PlatformError>>;

    fn type_text<'a>(
        &'a self,
        device_id: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>>;

    fn press<'a>(
        &'a self,
        device_id: &'a str,
        key: DeviceKey,
    ) -> BoxFuture<'a, Result<(), PlatformError>>;
}

#[must_use]
pub fn clamp_drag_millis(millis: u32) -> u32 {
    millis.clamp(MIN_DRAG_MILLIS, MAX_DRAG_MILLIS)
}

pub fn check_typed_text(text: &str) -> Result<(), PlatformError> {
    if text.is_empty() {
        return Err(PlatformError::InvalidInput("Type something first".into()));
    }
    if text.chars().count() > MAX_TYPED_CHARS {
        return Err(PlatformError::InvalidInput(format!(
            "Type at most {MAX_TYPED_CHARS} characters at a time"
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(PlatformError::InvalidInput(
            "Line breaks and special keys can't be typed here".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn points_stay_on_the_picture() {
        let p = ScreenPoint::new(-0.5, 1.7);
        assert_eq!((p.x, p.y), (0.0, 1.0));
        assert_eq!(
            ScreenPoint::new(0.5, 0.5).in_pixels(1080, 2400),
            (540, 1200)
        );
        assert_eq!(
            ScreenPoint::new(1.0, 1.0).in_pixels(1080, 2400),
            (1079, 2399)
        );
    }

    #[test]
    fn each_platform_lists_only_the_keys_it_has() {
        assert_eq!(
            DeviceKey::available_on(DeviceKind::IosSimulator),
            vec![DeviceKey::Home]
        );
        let android = DeviceKey::available_on(DeviceKind::AndroidEmulator);
        assert_eq!(android.len(), 5);
        assert!(android.contains(&DeviceKey::Back));
        assert_eq!(android, DeviceKey::available_on(DeviceKind::AndroidDevice));
    }

    #[test]
    fn typed_text_is_checked_before_it_reaches_a_device() {
        assert!(check_typed_text("hello world").is_ok());
        assert!(check_typed_text("").is_err());
        assert!(check_typed_text("line\nbreak").is_err());
        assert!(check_typed_text(&"x".repeat(MAX_TYPED_CHARS + 1)).is_err());
    }

    #[test]
    fn drag_time_is_kept_in_a_sensible_range() {
        assert_eq!(clamp_drag_millis(0), MIN_DRAG_MILLIS);
        assert_eq!(clamp_drag_millis(300), 300);
        assert_eq!(clamp_drag_millis(60_000), MAX_DRAG_MILLIS);
    }

    #[test]
    fn labels_are_plain_words() {
        for key in DeviceKey::ALL {
            assert!(!key.label().is_empty());
            assert!(!key.label().ends_with('…'));
        }
    }
}
