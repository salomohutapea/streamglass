//! Command-line argument parsing for the `streamglass` binary.

use std::path::PathBuf;

use crate::runtime::AppRuntimeOptions;

/// Parsed CLI options for the `streamglass` binary.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CliOptions {
    /// Run without a desktop window, printing a readiness JSON line to stdout.
    pub headless: bool,
    /// Override the application data directory.
    pub data_dir: Option<PathBuf>,
    /// Override the HTTP/HTTPS proxy listen port (`0` for ephemeral).
    pub proxy_port: Option<u16>,
    /// Override the loopback management API listen port (`0` for ephemeral).
    pub api_port: Option<u16>,
    /// Override the MCP server listen port (`0` for ephemeral).
    pub mcp_port: Option<u16>,
    /// Enable the MCP server on startup and persist the setting to `mcp.json`.
    pub enable_mcp: bool,
    /// Skip acquiring the single-instance file lock.
    pub no_instance_lock: bool,
    /// Print the binary version and exit immediately.
    pub version: bool,
}

impl CliOptions {
    /// Convert parsed CLI flags into [`AppRuntimeOptions`].
    #[must_use]
    pub fn into_runtime_options(self) -> AppRuntimeOptions {
        AppRuntimeOptions {
            headless: self.headless,
            data_dir: self.data_dir,
            proxy_port: self.proxy_port,
            api_port: self.api_port,
            mcp_port: self.mcp_port,
            enable_mcp: self.enable_mcp,
            acquire_instance_lock: !self.no_instance_lock,
            disable_update_check: self.headless,
            disable_power_monitor: self.headless,
            command_runner: None,
        }
    }
}

/// Parse CLI arguments (`--headless`, `--data-dir`, `--proxy-port`, `--api-port`,
/// `--mcp-port`, `--enable-mcp`, `--no-instance-lock`, `--version`).
pub fn parse_cli_args<I, S>(args: I) -> anyhow::Result<CliOptions>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = CliOptions::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let raw = arg.as_ref();
        match raw {
            "--headless" => opts.headless = true,
            "--enable-mcp" => opts.enable_mcp = true,
            "--no-instance-lock" => opts.no_instance_lock = true,
            "--version" | "-V" => opts.version = true,
            "--data-dir" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--data-dir requires a path value"))?;
                opts.data_dir = Some(PathBuf::from(val.as_ref()));
            }
            "--proxy-port" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--proxy-port requires a port number"))?;
                opts.proxy_port = Some(parse_port(val.as_ref(), "--proxy-port")?);
            }
            "--api-port" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--api-port requires a port number"))?;
                opts.api_port = Some(parse_port(val.as_ref(), "--api-port")?);
            }
            "--mcp-port" => {
                let val = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--mcp-port requires a port number"))?;
                opts.mcp_port = Some(parse_port(val.as_ref(), "--mcp-port")?);
            }
            _ if raw.starts_with("--data-dir=") => {
                opts.data_dir = Some(PathBuf::from(&raw["--data-dir=".len()..]));
            }
            _ if raw.starts_with("--proxy-port=") => {
                opts.proxy_port = Some(parse_port(&raw["--proxy-port=".len()..], "--proxy-port")?);
            }
            _ if raw.starts_with("--api-port=") => {
                opts.api_port = Some(parse_port(&raw["--api-port=".len()..], "--api-port")?);
            }
            _ if raw.starts_with("--mcp-port=") => {
                opts.mcp_port = Some(parse_port(&raw["--mcp-port=".len()..], "--mcp-port")?);
            }
            _ if raw.starts_with("-psn_") => {}
            other => {
                anyhow::bail!("unknown argument: {other}");
            }
        }
    }
    Ok(opts)
}

fn parse_port(raw: &str, flag: &str) -> anyhow::Result<u16> {
    raw.parse::<u16>()
        .map_err(|e| anyhow::anyhow!("invalid {flag} value '{raw}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_args_ignores_macos_psn_flag() {
        let parsed = parse_cli_args(["-psn_0_12345"]).expect("parse -psn_ flag");
        assert_eq!(parsed, CliOptions::default());
    }
}
