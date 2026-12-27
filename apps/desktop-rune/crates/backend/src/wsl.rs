//! Lists WSL distributions for compatibility with saved-environment UI. HelmR does not spawn a
//! T3 Node server inside WSL.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::message::Message;
use crate::paths::clean_env;

const LIST_LIMIT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq)]
pub struct WslDistro {
    pub name: String,
    pub is_default: bool,
    /// 1 or 2.
    pub version: u8,
}

/// Blocks for up to eight seconds.
pub fn distros() -> Result<Vec<WslDistro>, Message> {
    if !cfg!(windows) {
        return Err("WSL is not available on this system".into());
    }
    let output = run(None, &["--list", "--verbose"], "", LIST_LIMIT)
        .map_err(|error| Message::plain(format!("Unable to list WSL distributions: {error}")))?;
    Ok(parse_distros(&output))
}

fn wsl(distro: Option<&str>) -> Command {
    let mut command = Command::new("wsl.exe");
    clean_env(&mut command);
    if let Some(name) = distro {
        command.args(["-d", name]);
    }
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command
}

fn run(
    distro: Option<&str>,
    args: &[&str],
    stdin: &str,
    limit: Duration,
) -> Result<Vec<u8>, String> {
    let mut command = wsl(distro);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    if let Some(mut input) = child.stdin.take() {
        let _ = input.write_all(stdin.as_bytes());
    }
    let mut stdout = child.stdout.take();
    let output = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(stdout) = &mut stdout {
            let _ = std::io::Read::read_to_end(stdout, &mut bytes);
        }
        bytes
    });
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) if status.success() => return Ok(output.join().unwrap_or_default()),
            Some(status) => {
                return Err(format!("wsl.exe {} failed ({status})", args.join(" ")));
            }
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "wsl.exe {} timed out waiting for WSL to respond.",
                    args.join(" ")
                ));
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

/// `wsl --list --verbose` prints UTF-16 on most versions of Windows.
fn parse_distros(output: &[u8]) -> Vec<WslDistro> {
    let zeros = output.iter().take(80).skip(1).step_by(2).filter(|byte| **byte == 0).count();
    let text = if output.starts_with(&[0xff, 0xfe]) || zeros > 10 {
        let units: Vec<u16> =
            output.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(output).into_owned()
    };
    let lines = text.trim_start_matches('\u{feff}').lines().filter(|line| !line.trim().is_empty());
    lines
        .skip(1)
        .filter_map(|line| {
            let is_default = line.starts_with('*');
            let mut fields = line
                .trim_start_matches('*')
                .split("  ")
                .map(str::trim)
                .filter(|field| !field.is_empty());
            let name = fields.next()?.to_owned();
            let version = fields.nth(1)?.parse().ok().filter(|version| matches!(version, 1 | 2))?;
            Some(WslDistro { name, is_default, version })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_distro_list() {
        let text = "  NAME            STATE           VERSION\r\n* Ubuntu 24.04    Running         2\r\n  old             Stopped         1\r\n  broken          Installing\r\n";
        let expected =
            [("Ubuntu 24.04", true, 2), ("old", false, 1)].map(|(name, is_default, version)| {
                WslDistro { name: name.into(), is_default, version }
            });
        assert_eq!(parse_distros(text.as_bytes()), expected);
        let wide: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(parse_distros(&wide), expected);
    }
}
