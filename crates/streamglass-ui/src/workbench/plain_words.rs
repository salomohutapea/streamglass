//! Turns what the device tools report into a sentence a non-engineer can act on. Every
//! message says what happened in everyday words and what to do next.

const FALLBACK: &str =
    "Something went wrong. Check that the device is on and unlocked, then try again.";

/// A plain explanation with the next step for `raw`, whatever the tools said.
#[must_use]
pub fn plain_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| lower.contains(w));
    if has(&["adb"]) && has(&["not found", "platform-tools", "install android"]) {
        "Android tools are missing. Open Overview and press Install Android tools, then try again."
            .into()
    } else if has(&["simctl", "xcrun", "xcode-select", "developer tools"])
        && has(&["not found", "unable", "no developer", "missing", "install"])
    {
        "Apple developer tools are missing. Open Overview and press Install Apple tools, then try again."
            .into()
    } else if has(&["unauthorized"]) {
        "The device is asking to trust this computer. Accept the prompt on the device, then try again.".into()
    } else if has(&["open the app"]) {
        raw.to_string()
    } else if has(&["boot", "not running", "offline", "no devices", "shutdown"]) {
        "The device is not running. Start it, then try again.".into()
    } else if has(&["timed out", "timeout"]) {
        "The device took too long to answer. Make sure it is on and unlocked, then try again."
            .into()
    } else if has(&[
        "invalid bundle id",
        "no simulator with id",
        "invalid simulator id",
    ]) {
        "That app or device could not be found. Pick it again at the top left, then try again."
            .into()
    } else if has(&["invalid push payload"]) {
        "The notification text is not valid. Check the title and message, then try again.".into()
    } else if has(&["doesn't support", "does not support", "unsupported"]) {
        "This device can't do that. Pick another device, or another feature.".into()
    } else if has(&["free helper tool"]) {
        raw.to_string()
    } else {
        FALLBACK.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_failures_get_their_own_plain_sentence() {
        let cases = [
            (
                "Install Android SDK Platform-Tools (adb) to use Android devices",
                "Android tools are missing",
            ),
            (
                "xcrun: error: unable to find utility \"simctl\"",
                "Apple developer tools are missing",
            ),
            ("device unauthorized", "trust this computer"),
            (
                "Unable to boot device in current state: Shutdown",
                "not running",
            ),
            ("adb timed out after 20s", "too long"),
            ("Invalid bundle id: x y", "could not be found"),
            ("Invalid push payload: bad json", "notification text"),
            (
                "This device doesn't support screen mirroring",
                "can't do that",
            ),
        ];
        for (raw, expect) in cases {
            let text = plain_error(raw);
            assert!(text.contains(expect), "{raw} -> {text}");
        }
    }

    #[test]
    fn every_message_ends_with_a_next_step_and_hides_jargon() {
        for raw in [
            "",
            "weird",
            "adb not found",
            "boot",
            "timeout",
            "unauthorized",
        ] {
            let text = plain_error(raw);
            assert!(text.ends_with('.'), "{text}");
            for jargon in ["adb", "simctl", "xcrun", "udid", "bundle id", "payload"] {
                assert!(!text.to_lowercase().contains(jargon), "{text}");
            }
        }
    }

    #[test]
    fn an_app_that_is_not_open_keeps_its_own_message() {
        let raw = "com.example.app is not running. Open the app on the device first.";
        assert_eq!(plain_error(raw), raw);
    }

    #[test]
    fn the_touch_tool_message_is_passed_through_because_it_is_already_plain() {
        let raw = streamglass_platform::device_control::IDB_MISSING_MESSAGE;
        assert_eq!(plain_error(raw), raw);
    }
}
