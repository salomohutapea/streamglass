//! Binary entrypoint for Streamglass (desktop GPUI or `--headless` daemon).

use std::process::ExitCode;
use std::sync::Arc;

use streamglass_app::{AppRuntime, RealEngineBridge};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_headless = args
        .iter()
        .any(|a| matches!(a.as_str(), "--headless" | "--version" | "-V"));
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Error: {err:?}");
            if !is_headless {
                show_startup_error_dialog(&format!("{err:#}"));
            }
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> anyhow::Result<()> {
    use std::io::Write as _;

    let cli = streamglass_app::parse_cli_args(args)?;
    if cli.version {
        println!("streamglass {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let headless = cli.headless;
    let runtime = AppRuntime::start(cli.into_runtime_options())?;

    if headless {
        println!("{}", runtime.readiness_json());
        let _ = std::io::stdout().flush();
        runtime.wait_for_shutdown_signal();
        runtime.shutdown();
    } else {
        let _signal_guard = runtime.install_desktop_shutdown_signal();
        let bridge = Arc::new(RealEngineBridge::new(runtime.clone()));
        streamglass_ui::launch_desktop(bridge);
        runtime.shutdown();
    }

    Ok(())
}

fn show_startup_error_dialog(message: &str) {
    #[cfg(target_os = "macos")]
    {
        let mut end = message.len().min(1000);
        while end > 0 && !message.is_char_boundary(end) {
            end -= 1;
        }
        let truncated = &message[..end];
        let script = concat!(
            "on run argv\n",
            "display alert \"Streamglass could not start\" message (item 1 of argv) as critical\n",
            "end run",
        );
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", script, "--", truncated])
            .status();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = message;
}
