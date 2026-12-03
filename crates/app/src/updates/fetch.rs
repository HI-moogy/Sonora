//! Downloads with the system's own tools, so Sonora carries no web or TLS
//! library of its own: Windows 10 (since 1803) and 11 come with curl.exe,
//! and Linux desktops with curl or wget.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How often a download's progress and cancellation are looked at.
const POLL: Duration = Duration::from_millis(150);

/// What's fetched, which sets the headers and time limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// GitHub's API, answering in JSON.
    Api,
    /// A file: a package or the changelog.
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Curl,
    #[cfg_attr(windows, allow(dead_code))]
    Wget,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Curl => "curl",
            Tool::Wget => "wget",
        }
    }
}

/// Downloads `url` (https only) to `dest`, telling `progress` the bytes so
/// far while it runs, and stopping once `cancelled` is set. Errors are a
/// short reason, to follow "Couldn't update: ".
pub fn fetch(url: &str, dest: &Path, kind: Kind, cancelled: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
    let (tool, mut command) = tool()?;
    let user_agent = concat!("Sonora/", env!("CARGO_PKG_VERSION"));
    match tool {
        Tool::Curl => {
            command.args(["--fail", "--silent", "--show-error", "--location", "--proto", "=https", "--proto-redir", "=https"]);
            command.args(["--connect-timeout", "30", "--user-agent", user_agent]);
            match kind {
                Kind::Api => command.args([
                    "--header",
                    "Accept: application/vnd.github+json",
                    "--header",
                    "X-GitHub-Api-Version: 2022-11-28",
                    "--max-time",
                    "60",
                ]),
                // Gives up when it stalls, not when it's merely slow.
                Kind::File => command.args(["--speed-limit", "1024", "--speed-time", "60"]),
            };
            command.arg("--output").arg(dest).arg(url);
        }
        Tool::Wget => {
            command.args(["--quiet", "--tries=2", "--timeout=60"]).arg(format!("--user-agent={user_agent}"));
            if kind == Kind::Api {
                command.args(["--header=Accept: application/vnd.github+json", "--header=X-GitHub-Api-Version: 2022-11-28"]);
            }
            command.arg("--output-document").arg(dest).arg(url);
        }
    }
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window flashing up from a windowed app.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command.spawn().map_err(|error| format!("couldn't start {} ({error})", tool.name()))?;
    let status = loop {
        if cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if let Ok(file) = std::fs::metadata(dest) {
                    progress(file.len());
                }
                std::thread::sleep(POLL);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("lost track of the download ({error})"));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    // Only an error line or two: it can't have filled the pipe.
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    Err(failure(tool, status.code(), &stderr))
}

#[cfg(windows)]
fn tool() -> Result<(Tool, Command), String> {
    // By its full path: never a curl.exe from the current folder or PATH.
    let windows = std::env::var_os("SystemRoot").map_or_else(|| "C:\\Windows".into(), std::path::PathBuf::from);
    let curl = windows.join("System32").join("curl.exe");
    if curl.is_file() {
        Ok((Tool::Curl, Command::new(curl)))
    } else {
        Err("Windows' curl.exe is missing (it comes with Windows 10 version 1803 and later)".into())
    }
}

#[cfg(not(windows))]
fn tool() -> Result<(Tool, Command), String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for (tool, name) in [(Tool::Curl, "curl"), (Tool::Wget, "wget")] {
        if let Some(program) = std::env::split_paths(&path).map(|dir| dir.join(name)).find(|program| program.is_file()) {
            return Ok((tool, Command::new(program)));
        }
    }
    Err("updating needs curl or wget: install either with your system's package manager".into())
}

/// Why a download failed, from the tool's exit code (and curl's message).
fn failure(tool: Tool, code: Option<i32>, stderr: &str) -> String {
    let http_status = stderr.rsplit("error: ").next().map(str::trim).filter(|status| status.parse::<u16>().is_ok());
    match (tool, code) {
        (Tool::Curl, Some(6 | 7)) | (Tool::Wget, Some(4)) => "couldn't reach GitHub (are you online?)".into(),
        (Tool::Curl, Some(28)) => "GitHub took too long to answer".into(),
        (Tool::Curl, Some(22)) if matches!(http_status, Some("403" | "429")) => {
            "GitHub is limiting how often it's asked; Sonora tries again later".into()
        }
        (Tool::Curl, Some(22)) => format!("GitHub answered with error {}", http_status.unwrap_or("?")),
        (Tool::Wget, Some(8)) => "GitHub answered with an error".into(),
        _ => match stderr.lines().map(str::trim).rfind(|line| !line.is_empty()) {
            Some(line) => line.trim_start_matches("curl: ").to_string(),
            None => format!("{} stopped with code {}", tool.name(), code.map_or("?".into(), |code| code.to_string())),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_say_what_went_wrong() {
        assert_eq!(failure(Tool::Curl, Some(6), "curl: (6) Could not resolve host: api.github.com"), "couldn't reach GitHub (are you online?)");
        assert_eq!(
            failure(Tool::Curl, Some(22), "curl: (22) The requested URL returned error: 403"),
            "GitHub is limiting how often it's asked; Sonora tries again later"
        );
        assert_eq!(failure(Tool::Curl, Some(22), "curl: (22) The requested URL returned error: 404\n"), "GitHub answered with error 404");
        assert_eq!(failure(Tool::Curl, Some(35), "curl: (35) schannel: failed\n"), "(35) schannel: failed");
        assert_eq!(failure(Tool::Wget, Some(5), ""), "wget stopped with code 5");
    }
}
