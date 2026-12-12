//! What the tools card says and which buttons it offers. Pure data, so every state (missing,
//! installing, installed, failed) is tested without a window.

use std::collections::HashMap;

use streamglass_platform::tooling::{InstallOutcome, Tool, ToolReport, ToolState};

/// Where an install button press has got to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Progress {
    #[default]
    Idle,
    Installing,
    Finished(String),
    Failed(String),
}

/// How a row looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowTone {
    Missing,
    Busy,
    Good,
    Bad,
}

/// What pressing a row's button does; the card acts on this, never on the button's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonAction {
    Install,
    CheckAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowButton {
    pub label: &'static str,
    pub action: ButtonAction,
}

impl RowButton {
    fn install(label: &'static str) -> Self {
        Self {
            label,
            action: ButtonAction::Install,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRow {
    pub tool: Tool,
    pub tone: RowTone,
    pub status: &'static str,
    /// Button text; `None` while installing or once there is nothing left to press.
    pub button: Option<RowButton>,
    pub detail: String,
    /// The exact commands the button runs, shown before anything runs.
    pub commands: Vec<String>,
}

/// Rows for the `wanted` tools that are missing or have something to say. A tool that is
/// installed and untouched shows nothing, so a healthy setup shows no card at all.
#[must_use]
pub fn rows(
    reports: &[ToolReport],
    wanted: &[Tool],
    progress: &HashMap<Tool, Progress>,
) -> Vec<ToolRow> {
    wanted
        .iter()
        .filter_map(|&tool| {
            let report = reports.iter().find(|r| r.tool == tool)?;
            let progress = progress.get(&tool).cloned().unwrap_or_default();
            let promise = report.plan.as_ref().map_or("", |p| p.promise());
            let button = report.plan.as_ref().map(|p| RowButton::install(p.button(tool)));
            let commands = report.plan.as_ref().map(|p| p.commands()).unwrap_or_default();
            match (&report.state, progress) {
                (_, Progress::Installing) => Some(ToolRow {
                    tool,
                    tone: RowTone::Busy,
                    status: "Installing",
                    button: None,
                    detail: "Please wait. This can take a few minutes, and you can keep using other sections.".into(),
                    commands: Vec::new(),
                }),
                (_, Progress::Failed(reason)) => Some(ToolRow {
                    tool,
                    tone: RowTone::Bad,
                    status: "Did not work",
                    button: Some(RowButton::install("Try again")),
                    detail: reason,
                    commands,
                }),
                (ToolState::Ready, Progress::Finished(message)) => Some(ToolRow {
                    tool,
                    tone: RowTone::Good,
                    status: "Ready",
                    button: None,
                    detail: message,
                    commands: Vec::new(),
                }),
                (ToolState::Missing, Progress::Finished(message)) => Some(ToolRow {
                    tool,
                    tone: RowTone::Missing,
                    status: "Not installed yet",
                    button: Some(RowButton {
                        label: "Check again",
                        action: ButtonAction::CheckAgain,
                    }),
                    detail: message,
                    commands: Vec::new(),
                }),
                (ToolState::Missing, Progress::Idle) => Some(ToolRow {
                    tool,
                    tone: RowTone::Missing,
                    status: "Not installed",
                    button,
                    detail: format!("{} {promise}", tool.purpose()),
                    commands,
                }),
                (ToolState::Ready, Progress::Idle) => None,
            }
        })
        .collect()
}

/// The sentence shown once an install press ends.
#[must_use]
pub fn finished_message(outcome: &InstallOutcome) -> String {
    match outcome {
        InstallOutcome::Installed => "Installed. You are ready to go.".into(),
        InstallOutcome::FollowTheWindow => {
            "Follow the window macOS just opened. When it says it is done, press Check again."
                .into()
        }
        InstallOutcome::OpenPage(_) => {
            "The download page is open in your browser. Install it, then press Check again.".into()
        }
    }
}

/// The tool family that goes with a platform accent; the neutral view cares about both.
#[must_use]
pub fn family_of(
    platform: crate::theme::Platform,
) -> Option<streamglass_platform::tooling::ToolFamily> {
    use crate::theme::Platform;
    use streamglass_platform::tooling::ToolFamily;
    match platform {
        Platform::Apple => Some(ToolFamily::Apple),
        Platform::Android => Some(ToolFamily::Android),
        Platform::Neutral => None,
    }
}

/// Which tools a section cares about for the device in view.
#[must_use]
pub fn basics_for(family: Option<streamglass_platform::tooling::ToolFamily>) -> Vec<Tool> {
    Tool::ALL
        .into_iter()
        .filter(|t| t.is_required() && family.is_none_or(|f| t.family() == f))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamglass_platform::tooling::{InstallFacts, ToolFamily, install_plan};

    fn report(tool: Tool, ready: bool) -> ToolReport {
        let facts = InstallFacts {
            brew: Some("/opt/homebrew/bin/brew".into()),
            command_line_tools: true,
        };
        ToolReport {
            tool,
            state: if ready {
                ToolState::Ready
            } else {
                ToolState::Missing
            },
            plan: (!ready).then(|| install_plan(tool, &facts)),
        }
    }

    #[test]
    fn a_healthy_setup_shows_no_rows() {
        let reports = [report(Tool::AndroidTools, true)];
        assert!(rows(&reports, &[Tool::AndroidTools], &HashMap::new()).is_empty());
    }

    #[test]
    fn a_missing_tool_offers_its_button_and_says_what_it_does() {
        let reports = [report(Tool::AndroidTools, false)];
        let r = rows(&reports, &[Tool::AndroidTools], &HashMap::new());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].tone, RowTone::Missing);
        assert_eq!(r[0].button.map(|b| b.label), Some("Install Android tools"));
        assert_eq!(r[0].button.map(|b| b.action), Some(ButtonAction::Install));
        assert_eq!(
            r[0].commands,
            ["/opt/homebrew/bin/brew install --cask android-platform-tools"]
        );
        assert!(r[0].detail.contains("Android"));
    }

    #[test]
    fn while_installing_there_is_no_button_to_press_twice() {
        let reports = [report(Tool::AndroidTools, false)];
        let progress = HashMap::from([(Tool::AndroidTools, Progress::Installing)]);
        let r = rows(&reports, &[Tool::AndroidTools], &progress);
        assert_eq!(r[0].tone, RowTone::Busy);
        assert_eq!(r[0].button, None);
    }

    #[test]
    fn success_stays_visible_until_the_next_check() {
        let reports = [report(Tool::AndroidTools, true)];
        let progress = HashMap::from([(
            Tool::AndroidTools,
            Progress::Finished(finished_message(&InstallOutcome::Installed)),
        )]);
        let r = rows(&reports, &[Tool::AndroidTools], &progress);
        assert_eq!(r[0].tone, RowTone::Good);
        assert!(r[0].detail.contains("ready"));
    }

    #[test]
    fn a_failure_keeps_the_reason_and_offers_another_try() {
        let reports = [report(Tool::Idb, false)];
        let progress = HashMap::from([(Tool::Idb, Progress::Failed("No network.".into()))]);
        let r = rows(&reports, &[Tool::Idb], &progress);
        assert_eq!(r[0].tone, RowTone::Bad);
        assert_eq!(r[0].button.map(|b| b.label), Some("Try again"));
        assert_eq!(r[0].button.map(|b| b.action), Some(ButtonAction::Install));
        assert!(!r[0].commands.is_empty());
        assert_eq!(r[0].detail, "No network.");
    }

    #[test]
    fn after_opening_a_page_the_button_becomes_check_again() {
        let reports = [report(Tool::AppleTools, false)];
        let progress = HashMap::from([(
            Tool::AppleTools,
            Progress::Finished(finished_message(&InstallOutcome::OpenPage("https://x"))),
        )]);
        let r = rows(&reports, &[Tool::AppleTools], &progress);
        assert_eq!(
            r[0].button.map(|b| b.action),
            Some(ButtonAction::CheckAgain)
        );
        assert!(r[0].commands.is_empty());
    }

    #[test]
    fn only_the_wanted_tools_show() {
        let reports = [report(Tool::AndroidTools, false), report(Tool::Idb, false)];
        let r = rows(&reports, &[Tool::Idb], &HashMap::new());
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].tool, Tool::Idb);
    }

    #[test]
    fn basics_follow_the_device_family_and_skip_extras() {
        assert_eq!(basics_for(Some(ToolFamily::Android)), [Tool::AndroidTools]);
        assert_eq!(basics_for(Some(ToolFamily::Apple)), [Tool::AppleTools]);
        assert_eq!(basics_for(None), [Tool::AndroidTools, Tool::AppleTools]);
    }

    #[test]
    fn platforms_map_to_tool_families() {
        use crate::theme::Platform;
        assert_eq!(family_of(Platform::Apple), Some(ToolFamily::Apple));
        assert_eq!(family_of(Platform::Android), Some(ToolFamily::Android));
        assert_eq!(family_of(Platform::Neutral), None);
    }

    #[test]
    fn nothing_says_adb_or_ends_with_dots() {
        for outcome in [
            InstallOutcome::Installed,
            InstallOutcome::FollowTheWindow,
            InstallOutcome::OpenPage("https://x"),
        ] {
            let m = finished_message(&outcome);
            assert!(!m.contains("adb") && !m.ends_with("..."));
        }
    }
}
