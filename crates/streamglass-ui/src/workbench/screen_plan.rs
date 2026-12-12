//! Decisions behind the live screen, kept free of drawing so they can be tested on their own:
//! where the picture sits in its box, whether a mouse gesture is a tap or a drag, how fast
//! pictures are fetched, and what to tell a person when something goes wrong.

use std::time::Duration;

use gpui_kit::assets::IconName;
use streamglass_platform::device_control::{DeviceKey, DeviceKind, InputCommand, ScreenPoint};

/// Time between pictures while all is well; about four a second keeps the device calm.
pub const FRAME_EVERY: Duration = Duration::from_millis(250);
/// Longest wait between tries after repeated failures.
pub const RETRY_CAP: Duration = Duration::from_secs(5);
/// Pointer movement, in pixels, still counted as a tap.
pub const TAP_SLOP: f32 = 6.0;

/// A rectangle in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Frame {
    #[must_use]
    pub fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x <= self.x + self.width && y <= self.y + self.height
    }
}

/// Where a picture of `picture` pixels lands when it is scaled to fit `bounds` without
/// stretching and centred.
#[must_use]
pub fn fit_picture(bounds: Frame, picture: (u32, u32)) -> Option<Frame> {
    let (pw, ph) = (picture.0 as f32, picture.1 as f32);
    if pw < 1.0 || ph < 1.0 || bounds.width <= 0.0 || bounds.height <= 0.0 {
        return None;
    }
    let scale = (bounds.width / pw).min(bounds.height / ph);
    let (w, h) = (pw * scale, ph * scale);
    Some(Frame::new(
        bounds.x + (bounds.width - w) / 2.0,
        bounds.y + (bounds.height - h) / 2.0,
        w,
        h,
    ))
}

/// A window position as a fraction of the picture, or `None` when it lies outside it.
#[must_use]
pub fn point_on_picture(picture: Frame, x: f32, y: f32) -> Option<ScreenPoint> {
    picture.contains(x, y).then(|| {
        ScreenPoint::new(
            (x - picture.x) / picture.width,
            (y - picture.y) / picture.height,
        )
    })
}

/// Turns a press and a release into one device command.
#[must_use]
pub fn classify_gesture(
    picture: Frame,
    down: (f32, f32),
    up: (f32, f32),
    held: Duration,
) -> Option<InputCommand> {
    let from = point_on_picture(picture, down.0, down.1)?;
    let moved = ((up.0 - down.0).powi(2) + (up.1 - down.1).powi(2)).sqrt();
    if moved <= TAP_SLOP {
        return Some(InputCommand::Tap { at: from });
    }
    let to = ScreenPoint::new(
        ((up.0 - picture.x) / picture.width).clamp(0.0, 1.0),
        ((up.1 - picture.y) / picture.height).clamp(0.0, 1.0),
    );
    Some(InputCommand::Drag {
        from,
        to,
        millis: u32::try_from(held.as_millis()).unwrap_or(u32::MAX),
    })
}

/// How long to wait before asking for the next picture.
#[must_use]
pub fn next_frame_delay(took: Duration, failures: u32) -> Duration {
    if failures == 0 {
        return FRAME_EVERY.saturating_sub(took);
    }
    let backoff = FRAME_EVERY.saturating_mul(2u32.saturating_pow(failures.min(8)));
    backoff.min(RETRY_CAP)
}

/// Frames a second that the pacing aims for, for the status line.
#[must_use]
pub fn frames_per_second() -> u32 {
    (1000 / FRAME_EVERY.as_millis().max(1)) as u32
}

/// What the live screen is doing, in the words shown to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveStatus {
    Starting,
    Live,
    Struggling { reason: String },
}

impl LiveStatus {
    #[must_use]
    pub fn of(has_picture: bool, failures: u32, last_error: Option<&str>) -> Self {
        match (has_picture, failures, last_error) {
            (_, n, Some(reason)) if n >= 3 => Self::Struggling {
                reason: friendly_error(reason),
            },
            (true, _, _) => Self::Live,
            _ => Self::Starting,
        }
    }

    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Starting => "Connecting".into(),
            Self::Live => format!("Live, {} pictures a second", frames_per_second()),
            Self::Struggling { .. } => "Can't reach the screen".into(),
        }
    }
}

/// A plain explanation with the next step, for whatever the device tools reported.
#[must_use]
pub fn friendly_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("boot") || lower.contains("not running") || lower.contains("offline") {
        "The device is not running. Start it, then come back to this screen.".into()
    } else if lower.contains("adb") && lower.contains("not found") {
        "Android tools are missing. Install them from Settings, then try again.".into()
    } else if lower.contains("unauthorized") {
        "The device is asking to trust this computer. Accept the prompt on the device, then try again."
            .into()
    } else {
        "The screen could not be read. Check that the device is on and unlocked, then try again."
            .into()
    }
}

/// One of the round buttons under the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenKey {
    pub key: DeviceKey,
    pub icon: IconName,
}

#[must_use]
pub fn screen_keys(kind: DeviceKind) -> Vec<ScreenKey> {
    DeviceKey::available_on(kind)
        .into_iter()
        .map(|key| ScreenKey {
            key,
            icon: match key {
                DeviceKey::Home => IconName::House,
                DeviceKey::Back => IconName::ArrowLeft,
                DeviceKey::Recents => IconName::SquareStack,
                DeviceKey::RotateLeft => IconName::RotateCcw,
                DeviceKey::RotateRight => IconName::RotateCw,
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PICTURE: Frame = Frame {
        x: 100.0,
        y: 50.0,
        width: 200.0,
        height: 400.0,
    };

    #[test]
    fn picture_is_scaled_to_fit_and_centred() {
        let tall = fit_picture(Frame::new(0.0, 0.0, 600.0, 400.0), (1000, 2000)).unwrap();
        assert_eq!((tall.width, tall.height), (200.0, 400.0));
        assert_eq!((tall.x, tall.y), (200.0, 0.0));
        let wide = fit_picture(Frame::new(10.0, 10.0, 300.0, 600.0), (2000, 1000)).unwrap();
        assert_eq!((wide.width, wide.height), (300.0, 150.0));
        assert_eq!((wide.x, wide.y), (10.0, 235.0));
        assert!(fit_picture(Frame::new(0.0, 0.0, 0.0, 10.0), (10, 10)).is_none());
        assert!(fit_picture(Frame::new(0.0, 0.0, 10.0, 10.0), (0, 10)).is_none());
    }

    #[test]
    fn positions_outside_the_picture_are_ignored() {
        assert_eq!(
            point_on_picture(PICTURE, 200.0, 250.0),
            Some(ScreenPoint::new(0.5, 0.5))
        );
        assert_eq!(point_on_picture(PICTURE, 99.0, 250.0), None);
        assert_eq!(point_on_picture(PICTURE, 200.0, 451.0), None);
    }

    #[test]
    fn a_small_movement_is_a_tap() {
        let command = classify_gesture(
            PICTURE,
            (150.0, 100.0),
            (152.0, 101.0),
            Duration::from_millis(90),
        );
        assert_eq!(
            command,
            Some(InputCommand::Tap {
                at: ScreenPoint::new(0.25, 0.125)
            })
        );
    }

    #[test]
    fn a_long_movement_is_a_drag_with_its_duration() {
        let command = classify_gesture(
            PICTURE,
            (200.0, 400.0),
            (200.0, 100.0),
            Duration::from_millis(350),
        );
        assert_eq!(
            command,
            Some(InputCommand::Drag {
                from: ScreenPoint::new(0.5, 0.875),
                to: ScreenPoint::new(0.5, 0.125),
                millis: 350
            })
        );
    }

    #[test]
    fn a_drag_that_ends_off_the_picture_stops_at_its_edge() {
        let Some(InputCommand::Drag { to, .. }) = classify_gesture(
            PICTURE,
            (200.0, 400.0),
            (900.0, 900.0),
            Duration::from_millis(200),
        ) else {
            panic!("expected a drag");
        };
        assert_eq!((to.x, to.y), (1.0, 1.0));
    }

    #[test]
    fn a_press_outside_the_picture_does_nothing() {
        assert_eq!(
            classify_gesture(PICTURE, (10.0, 10.0), (12.0, 12.0), Duration::ZERO),
            None
        );
    }

    #[test]
    fn pictures_keep_a_steady_pace_and_back_off_after_failures() {
        assert_eq!(
            next_frame_delay(Duration::from_millis(100), 0),
            Duration::from_millis(150)
        );
        assert_eq!(
            next_frame_delay(Duration::from_millis(900), 0),
            Duration::ZERO
        );
        let first = next_frame_delay(Duration::ZERO, 1);
        let second = next_frame_delay(Duration::ZERO, 2);
        assert!(second > first);
        assert_eq!(next_frame_delay(Duration::ZERO, 30), RETRY_CAP);
    }

    #[test]
    fn status_reads_plainly() {
        assert_eq!(LiveStatus::of(false, 0, None), LiveStatus::Starting);
        assert_eq!(LiveStatus::of(true, 0, None), LiveStatus::Live);
        assert_eq!(LiveStatus::of(true, 1, Some("x")), LiveStatus::Live);
        let LiveStatus::Struggling { reason } = LiveStatus::of(true, 3, Some("Boot Pixel first"))
        else {
            panic!("expected struggling");
        };
        assert!(reason.contains("not running"));
        assert_eq!(LiveStatus::Live.label(), "Live, 4 pictures a second");
        assert!(!LiveStatus::Starting.label().ends_with('…'));
    }

    #[test]
    fn every_error_says_what_to_do_next() {
        for raw in [
            "Boot X first",
            "adb not found",
            "device unauthorized",
            "weird",
        ] {
            let text = friendly_error(raw);
            assert!(text.ends_with('.'));
            assert!(text.contains("try again") || text.contains("Start it"));
        }
    }

    #[test]
    fn keys_match_the_platform_and_each_has_an_icon() {
        let ios = screen_keys(DeviceKind::IosSimulator);
        assert_eq!(ios.len(), 1);
        assert_eq!(ios[0].key, DeviceKey::Home);
        let android = screen_keys(DeviceKind::AndroidEmulator);
        assert_eq!(android.len(), 5);
        assert!(android.iter().all(|k| k.icon != IconName::Smartphone));
    }
}
