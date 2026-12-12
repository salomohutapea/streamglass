//! Touch, drag, typing and keys on Android through `adb shell input`.

use super::{AndroidDriver, QUICK, SIZE_CACHE};
use crate::device_control::input::{
    DeviceInput, DeviceKey, InputSupport, ScreenPoint, check_typed_text, clamp_drag_millis,
};
use crate::runner::{BoxFuture, PlatformError, shell_quote};

const KEY_HOME: u8 = 3;
const KEY_BACK: u8 = 4;
const KEY_APP_SWITCH: u8 = 187;

/// `wm size` reports the physical size and, when changed, an override that wins.
pub(super) fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    let find = |label: &str| {
        text.lines().find_map(|line| {
            let size = line.trim().strip_prefix(label)?.trim();
            let (w, h) = size.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
    };
    find("Override size:").or_else(|| find("Physical size:"))
}

/// `adb shell input text` splits on spaces, so only spaces change; the whole text is quoted
/// once for the device shell by the caller.
pub(super) fn encode_input_text(text: &str) -> Result<String, PlatformError> {
    check_typed_text(text)?;
    if !text.is_ascii() {
        return Err(PlatformError::InvalidInput(
            "Android can only be typed to with plain English letters, numbers and symbols".into(),
        ));
    }
    Ok(text.replace(' ', "%s"))
}

/// Next `user_rotation` value (0 to 3, quarter turns clockwise) after turning left or right.
pub(super) fn next_rotation(current: u8, key: DeviceKey) -> u8 {
    match key {
        DeviceKey::RotateRight => (current + 1) % 4,
        _ => (current + 3) % 4,
    }
}

fn keycode(key: DeviceKey) -> Option<u8> {
    match key {
        DeviceKey::Home => Some(KEY_HOME),
        DeviceKey::Back => Some(KEY_BACK),
        DeviceKey::Recents => Some(KEY_APP_SWITCH),
        DeviceKey::RotateLeft | DeviceKey::RotateRight => None,
    }
}

impl AndroidDriver {
    async fn screen_size(&self, serial: &str) -> Result<(u32, u32), PlatformError> {
        if let Some((at, size)) = self.sizes.lock().get(serial)
            && at.elapsed() < SIZE_CACHE
        {
            return Ok(*size);
        }
        let size = self.read_screen_size(serial).await?;
        self.sizes
            .lock()
            .insert(serial.to_string(), (std::time::Instant::now(), size));
        Ok(size)
    }

    async fn read_screen_size(&self, serial: &str) -> Result<(u32, u32), PlatformError> {
        let out = self.shell(serial, "wm size", QUICK).await?;
        parse_wm_size(&out)
            .filter(|(w, h)| *w > 0 && *h > 0)
            .ok_or_else(|| PlatformError::Command("Could not read the screen size".into()))
    }

    async fn rotate(&self, serial: &str, key: DeviceKey) -> Result<(), PlatformError> {
        let current = self
            .shell(serial, "settings get system user_rotation", QUICK)
            .await
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0)
            % 4;
        self.sizes.lock().remove(serial);
        let next = next_rotation(current, key);
        self.shell(
            serial,
            "settings put system accelerometer_rotation 0",
            QUICK,
        )
        .await?;
        self.shell(
            serial,
            &format!("settings put system user_rotation {next}"),
            QUICK,
        )
        .await?;
        Ok(())
    }
}

impl DeviceInput for AndroidDriver {
    fn support<'a>(&'a self, _device_id: &'a str) -> BoxFuture<'a, InputSupport> {
        Box::pin(async { InputSupport::Ready })
    }

    fn tap<'a>(
        &'a self,
        device_id: &'a str,
        at: ScreenPoint,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let serial = self.cached_serial(device_id).await?;
            let (w, h) = self.screen_size(&serial).await?;
            let (x, y) = at.in_pixels(w, h);
            self.shell(&serial, &format!("input tap {x} {y}"), QUICK)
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
            let serial = self.cached_serial(device_id).await?;
            let (w, h) = self.screen_size(&serial).await?;
            let (x1, y1) = from.in_pixels(w, h);
            let (x2, y2) = to.in_pixels(w, h);
            let ms = clamp_drag_millis(millis);
            self.shell(
                &serial,
                &format!("input swipe {x1} {y1} {x2} {y2} {ms}"),
                QUICK,
            )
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
            let encoded = encode_input_text(text)?;
            let serial = self.cached_serial(device_id).await?;
            self.shell(
                &serial,
                &format!("input text {}", shell_quote(&encoded)),
                QUICK,
            )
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
            let serial = self.cached_serial(device_id).await?;
            match keycode(key) {
                Some(code) => {
                    self.shell(&serial, &format!("input keyevent {code}"), QUICK)
                        .await?;
                    Ok(())
                }
                None => self.rotate(&serial, key).await,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_prefers_the_override() {
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\n"),
            Some((1080, 2400))
        );
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"),
            Some((720, 1600))
        );
        assert_eq!(parse_wm_size("error"), None);
    }

    #[test]
    fn typed_text_is_made_safe_for_the_device_shell() {
        assert_eq!(encode_input_text("hello world").unwrap(), "hello%sworld");
        assert_eq!(encode_input_text("a&b").unwrap(), "a&b");
        assert_eq!(encode_input_text("it's $HOME").unwrap(), "it's%s$HOME");
        assert!(encode_input_text("héllo").is_err());
        assert!(encode_input_text("").is_err());
    }

    #[test]
    fn rotation_steps_wrap_in_both_directions() {
        assert_eq!(next_rotation(0, DeviceKey::RotateRight), 1);
        assert_eq!(next_rotation(3, DeviceKey::RotateRight), 0);
        assert_eq!(next_rotation(0, DeviceKey::RotateLeft), 3);
        assert_eq!(next_rotation(1, DeviceKey::RotateLeft), 0);
    }

    #[test]
    fn only_hardware_keys_have_keycodes() {
        assert_eq!(keycode(DeviceKey::Home), Some(3));
        assert_eq!(keycode(DeviceKey::Back), Some(4));
        assert_eq!(keycode(DeviceKey::Recents), Some(187));
        assert_eq!(keycode(DeviceKey::RotateLeft), None);
    }
}
