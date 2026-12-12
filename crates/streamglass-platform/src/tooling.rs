//! The helper programs the device sections rely on: whether each one is installed, what to
//! press to get it, and the install itself. Nothing is installed unless the person asks, and
//! every step is a plain command or a download page, so the choice is always visible first.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::devices;
use crate::runner::{self, CommandRunner};

const QUICK: Duration = Duration::from_secs(20);
const INSTALL_STEP: Duration = Duration::from_secs(15 * 60);
const BREW_PATHS: [&str; 2] = ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"];
const IDB_PATHS: [&str; 3] = [
    "/opt/homebrew/bin/idb",
    "/usr/local/bin/idb",
    ".local/bin/idb",
];
const ANDROID_PAGE: &str = "https://developer.android.com/tools/releases/platform-tools";
const XCODE_PAGE: &str = "https://developer.apple.com/xcode/";
const IDB_PAGE: &str = "https://fbidb.io/docs/installation/";
/// The `facebook/homebrew-fb` revision and PyPI release the touch tool is installed from, so
/// what runs is what was reviewed and not whatever is newest today.
pub const IDB_TAP_COMMIT: &str = "ab35cebf62ec5983606c674bf2bc7158e9aea7d9";
pub const IDB_PYPI_PACKAGE: &str = "fb-idb==1.7.7";
const NO_AUTO_UPDATE: &str = "HOMEBREW_NO_AUTO_UPDATE=1";

/// Which phone family a tool belongs to, so the screen can tint it blue or green.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolFamily {
    Android,
    Apple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    AndroidTools,
    AppleTools,
    Idb,
}

impl Tool {
    pub const ALL: [Self; 3] = [Self::AndroidTools, Self::AppleTools, Self::Idb];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::AndroidTools => "Android tools",
            Self::AppleTools => "Apple developer tools",
            Self::Idb => "iPhone touch tool",
        }
    }

    /// What the tool is for, in everyday words.
    #[must_use]
    pub fn purpose(self) -> &'static str {
        match self {
            Self::AndroidTools => "Lets this app find and control Android phones and emulators.",
            Self::AppleTools => "Lets this app find and control iPhone simulators.",
            Self::Idb => "Lets you tap, swipe and type on the iPhone simulator from here.",
        }
    }

    #[must_use]
    pub fn family(self) -> ToolFamily {
        match self {
            Self::AndroidTools => ToolFamily::Android,
            Self::AppleTools | Self::Idb => ToolFamily::Apple,
        }
    }

    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::AndroidTools => "android-tools",
            Self::AppleTools => "apple-tools",
            Self::Idb => "idb",
        }
    }

    /// Without it the family's basic features do not work, as opposed to a nice extra.
    #[must_use]
    pub fn is_required(self) -> bool {
        !matches!(self, Self::Idb)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolState {
    Ready,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolReport {
    pub tool: Tool,
    pub state: ToolState,
    /// What the install button would do; only for a missing tool.
    pub plan: Option<InstallPlan>,
}

/// What the machine already has, which decides how a tool can be installed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallFacts {
    pub brew: Option<String>,
    pub command_line_tools: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub program: String,
    pub args: Vec<String>,
}

impl Step {
    fn new(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(ToString::to_string).collect(),
        }
    }

    /// The step as a person would type it.
    #[must_use]
    pub fn command_line(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// How a tool gets installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPlan {
    /// Commands run one after another in the background.
    Run(Vec<Step>),
    /// macOS opens its own window; the person finishes there.
    SystemDialog(Step),
    /// Only a download page can help.
    Page(&'static str),
}

impl InstallPlan {
    /// The button text.
    #[must_use]
    pub fn button(&self, tool: Tool) -> &'static str {
        match (self, tool) {
            (Self::Page(_), Tool::AppleTools) => "Get Xcode",
            (Self::Page(_), _) => "Open download page",
            (Self::SystemDialog(_), _) => "Install Apple tools",
            (Self::Run(_), Tool::AndroidTools) => "Install Android tools",
            (Self::Run(_), _) => "Install",
        }
    }

    /// The exact commands pressing the button runs, for showing before anything runs.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        match self {
            Self::Run(steps) => steps.iter().map(Step::command_line).collect(),
            Self::SystemDialog(step) => vec![step.command_line()],
            Self::Page(_) => Vec::new(),
        }
    }

    /// One sentence saying what pressing the button does.
    #[must_use]
    pub fn promise(&self) -> &'static str {
        match self {
            Self::Run(_) => "Installs it for you. This can take a few minutes.",
            Self::SystemDialog(_) => "Opens a macOS window that installs it. Follow its steps.",
            Self::Page(_) => "Opens the download page in your browser.",
        }
    }
}

#[must_use]
pub fn install_plan(tool: Tool, facts: &InstallFacts) -> InstallPlan {
    match tool {
        Tool::AndroidTools => match &facts.brew {
            Some(brew) => InstallPlan::Run(vec![Step::new(
                brew,
                &["install", "--cask", "android-platform-tools"],
            )]),
            None => InstallPlan::Page(ANDROID_PAGE),
        },
        Tool::AppleTools if !facts.command_line_tools => {
            InstallPlan::SystemDialog(Step::new("/usr/bin/xcode-select", &["--install"]))
        }
        Tool::AppleTools => InstallPlan::Page(XCODE_PAGE),
        Tool::Idb => match &facts.brew {
            Some(brew) => {
                let pipx = Path::new(brew)
                    .with_file_name("pipx")
                    .to_string_lossy()
                    .into_owned();
                let tap_dir = tap_checkout(brew);
                InstallPlan::Run(vec![
                    Step::new(brew, &["tap", "facebook/fb"]),
                    Step::new(
                        "/usr/bin/git",
                        &["-C", &tap_dir, "checkout", "--quiet", IDB_TAP_COMMIT],
                    ),
                    Step::new(
                        "/usr/bin/env",
                        &[NO_AUTO_UPDATE, brew, "install", "idb-companion"],
                    ),
                    Step::new("/usr/bin/env", &[NO_AUTO_UPDATE, brew, "install", "pipx"]),
                    Step::new(&pipx, &["install", IDB_PYPI_PACKAGE]),
                ])
            }
            None => InstallPlan::Page(IDB_PAGE),
        },
    }
}

/// Where Homebrew keeps its copy of the `facebook/fb` tap.
fn tap_checkout(brew: &str) -> String {
    let home = if brew.starts_with("/opt/homebrew") {
        "/opt/homebrew"
    } else {
        "/usr/local/Homebrew"
    };
    format!("{home}/Library/Taps/facebook/homebrew-fb")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    /// The install continues in a window macOS opened.
    FollowTheWindow,
    OpenPage(&'static str),
}

/// Looks tools up and installs them through a command runner, so tests use a fake.
#[derive(Clone)]
pub struct ToolKit {
    runner: Arc<dyn CommandRunner>,
    exists: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    home: Option<PathBuf>,
}

impl ToolKit {
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            exists: Arc::new(|p| p.exists()),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    #[must_use]
    pub fn with_files(
        mut self,
        exists: impl Fn(&Path) -> bool + Send + Sync + 'static,
        home: Option<PathBuf>,
    ) -> Self {
        self.exists = Arc::new(exists);
        self.home = home;
        self
    }

    async fn has_command_line_tools(&self) -> bool {
        runner::run_optional(
            self.runner.as_ref(),
            "/usr/bin/xcode-select",
            &["-p"],
            QUICK,
        )
        .await
        .is_some()
    }

    async fn has(&self, tool: Tool) -> bool {
        match tool {
            Tool::AndroidTools => devices::find_adb(self.runner.as_ref()).await.is_some(),
            Tool::AppleTools => {
                self.has_command_line_tools().await
                    && runner::run_optional(
                        self.runner.as_ref(),
                        "/usr/bin/xcrun",
                        &["--find", "simctl"],
                        QUICK,
                    )
                    .await
                    .is_some()
            }
            Tool::Idb => IDB_PATHS.iter().any(|p| {
                let path = if p.starts_with('/') {
                    Some(PathBuf::from(p))
                } else {
                    self.home.as_ref().map(|h| h.join(p))
                };
                path.is_some_and(|p| (self.exists)(&p))
            }),
        }
    }

    pub async fn reports(&self) -> Vec<ToolReport> {
        let facts = self.facts().await;
        let mut reports = Vec::with_capacity(Tool::ALL.len());
        for tool in Tool::ALL {
            let ready = self.has(tool).await;
            reports.push(ToolReport {
                tool,
                state: if ready {
                    ToolState::Ready
                } else {
                    ToolState::Missing
                },
                plan: (!ready).then(|| install_plan(tool, &facts)),
            });
        }
        reports
    }

    pub async fn facts(&self) -> InstallFacts {
        InstallFacts {
            brew: BREW_PATHS
                .iter()
                .find(|p| (self.exists)(Path::new(p)))
                .map(ToString::to_string),
            command_line_tools: self.has_command_line_tools().await,
        }
    }

    pub async fn plan(&self, tool: Tool) -> InstallPlan {
        install_plan(tool, &self.facts().await)
    }

    /// Run the install the person asked for. The error text is meant to be shown as is.
    pub async fn install(&self, tool: Tool) -> Result<InstallOutcome, String> {
        match self.plan(tool).await {
            InstallPlan::Page(url) => Ok(InstallOutcome::OpenPage(url)),
            InstallPlan::SystemDialog(step) => {
                self.run_step(tool, &step, QUICK).await?;
                Ok(InstallOutcome::FollowTheWindow)
            }
            InstallPlan::Run(steps) => {
                for step in &steps {
                    self.run_step(tool, step, INSTALL_STEP).await?;
                }
                if self.has(tool).await {
                    Ok(InstallOutcome::Installed)
                } else {
                    Err(format!(
                        "The install finished, but {} still can't be found. Try again, or install it yourself from the download page.",
                        tool.label()
                    ))
                }
            }
        }
    }

    async fn run_step(&self, tool: Tool, step: &Step, timeout: Duration) -> Result<(), String> {
        let args: Vec<&str> = step.args.iter().map(String::as_str).collect();
        runner::run_trimmed(self.runner.as_ref(), &step.program, &args, timeout)
            .await
            .map(|_| ())
            .map_err(|e| failure_message(tool, &e.to_string()))
    }
}

/// A short, plain reason with a way forward; the raw error's last line is kept for support.
fn failure_message(tool: Tool, raw: &str) -> String {
    let detail = raw
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("no details");
    format!(
        "Installing {} did not work. You can press the button to try again, or install it yourself from the download page. Details: {detail}",
        tool.label()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CommandOutput;
    use crate::runner::testing::MockCommandRunner;

    fn facts(brew: bool, clt: bool) -> InstallFacts {
        InstallFacts {
            brew: brew.then(|| "/opt/homebrew/bin/brew".to_string()),
            command_line_tools: clt,
        }
    }

    #[test]
    fn android_tools_install_with_homebrew_or_open_the_download_page() {
        match install_plan(Tool::AndroidTools, &facts(true, true)) {
            InstallPlan::Run(steps) => {
                assert_eq!(steps.len(), 1);
                assert_eq!(
                    steps[0].args,
                    ["install", "--cask", "android-platform-tools"]
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            install_plan(Tool::AndroidTools, &facts(false, true)),
            InstallPlan::Page(ANDROID_PAGE)
        );
    }

    #[test]
    fn apple_tools_ask_macos_first_and_point_to_xcode_after() {
        assert!(matches!(
            install_plan(Tool::AppleTools, &facts(true, false)),
            InstallPlan::SystemDialog(_)
        ));
        assert_eq!(
            install_plan(Tool::AppleTools, &facts(true, true)),
            InstallPlan::Page(XCODE_PAGE)
        );
    }

    #[test]
    fn the_iphone_touch_tool_needs_homebrew_or_its_page() {
        let InstallPlan::Run(steps) = install_plan(Tool::Idb, &facts(true, true)) else {
            panic!("expected steps");
        };
        assert_eq!(steps.last().unwrap().program, "/opt/homebrew/bin/pipx");
        assert_eq!(steps.last().unwrap().args, ["install", "fb-idb==1.7.7"]);
        let plan = InstallPlan::Run(steps);
        let commands = plan.commands();
        assert_eq!(commands[0], "/opt/homebrew/bin/brew tap facebook/fb");
        assert!(commands[1].ends_with(&format!("checkout --quiet {IDB_TAP_COMMIT}")));
        assert!(commands[2].contains("HOMEBREW_NO_AUTO_UPDATE=1"));
        assert!(
            commands
                .iter()
                .all(|c| !c.contains("fb-idb ") && !c.ends_with("fb-idb"))
        );
        assert_eq!(IDB_TAP_COMMIT.len(), 40);
        assert_eq!(
            install_plan(Tool::Idb, &facts(false, true)),
            InstallPlan::Page(IDB_PAGE)
        );
    }

    #[test]
    fn buttons_and_promises_are_plain_words() {
        for tool in Tool::ALL {
            for f in [facts(true, true), facts(false, false), facts(true, false)] {
                let plan = install_plan(tool, &f);
                for text in [
                    plan.button(tool),
                    plan.promise(),
                    tool.label(),
                    tool.purpose(),
                ] {
                    assert!(!text.ends_with("...") && !text.ends_with('…'), "{text}");
                    assert!(!text.contains("adb") && !text.contains("simctl"), "{text}");
                }
            }
        }
    }

    fn kit(runner: MockCommandRunner, files: &'static [&'static str]) -> ToolKit {
        ToolKit::new(Arc::new(runner)).with_files(
            move |p| files.iter().any(|f| Path::new(f) == p),
            Some(PathBuf::from("/Users/q")),
        )
    }

    #[tokio::test]
    async fn reports_say_which_tools_are_missing() {
        let runner = MockCommandRunner::from_sync(|program, args, _| {
            match (program, args.first().map(String::as_str)) {
                ("/usr/bin/xcode-select", Some("-p")) => {
                    Ok(CommandOutput::ok("/Applications/Xcode.app"))
                }
                ("/usr/bin/xcrun", _) => Ok(CommandOutput::ok("/x/simctl")),
                _ => Ok(CommandOutput::err("not found")),
            }
        });
        let reports = kit(runner, &[]).reports().await;
        let state = |t| reports.iter().find(|r| r.tool == t).unwrap().state.clone();
        assert_eq!(state(Tool::AppleTools), ToolState::Ready);
        assert_eq!(state(Tool::Idb), ToolState::Missing);
        let idb = reports.iter().find(|r| r.tool == Tool::Idb).unwrap();
        assert!(idb.plan.is_some());
        assert!(
            reports
                .iter()
                .find(|r| r.tool == Tool::AppleTools)
                .unwrap()
                .plan
                .is_none()
        );
    }

    #[tokio::test]
    async fn idb_in_the_home_folder_counts_as_installed() {
        let runner = MockCommandRunner::from_sync(|_, _, _| Ok(CommandOutput::err("no")));
        let reports = kit(runner, &["/Users/q/.local/bin/idb"]).reports().await;
        let idb = reports.iter().find(|r| r.tool == Tool::Idb).unwrap();
        assert_eq!(idb.state, ToolState::Ready);
    }

    #[tokio::test]
    async fn a_page_install_runs_nothing() {
        let runner = MockCommandRunner::from_sync(|_, _, _| Ok(CommandOutput::err("no")));
        let kit = kit(runner, &[]);
        assert_eq!(
            kit.install(Tool::AndroidTools).await,
            Ok(InstallOutcome::OpenPage(ANDROID_PAGE))
        );
    }

    #[tokio::test]
    async fn a_failed_install_explains_what_to_do_next() {
        let runner = MockCommandRunner::from_sync(|program, _, _| {
            if program.ends_with("brew") {
                Ok(CommandOutput::err("Error: no network\n"))
            } else {
                Ok(CommandOutput::err("no"))
            }
        });
        let kit = kit(runner, &["/opt/homebrew/bin/brew"]);
        let err = kit.install(Tool::AndroidTools).await.unwrap_err();
        assert!(err.contains("try again"), "{err}");
        assert!(err.contains("no network"), "{err}");
    }
}
