//! Where the server lives on disk, and which folder it may use.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A T3 home: `state` is the `userdata` folder the server and the Electron app share.
#[derive(Clone, Debug, PartialEq)]
pub struct Home {
    pub base: PathBuf,
    pub state: PathBuf,
}

impl Home {
    pub fn at(base: impl Into<PathBuf>) -> Self {
        let base = base.into();
        Self { state: base.join("userdata"), base }
    }

    /// Release builds use `$T3CODE_HOME` or `~/.t3-code-rune`. A debug build uses `$T3CODE_RUNE_HOME` or a
    /// temp folder per program, and refuses the developer's real home.
    pub fn find() -> Result<Self, String> {
        if !cfg!(debug_assertions) {
            return Ok(Self::at(from_env("T3CODE_HOME").map_or_else(real_home, absolute)));
        }
        let base = from_env("T3CODE_RUNE_HOME").map(absolute).unwrap_or_else(|| {
            let program = std::env::current_exe().ok();
            let program = program.as_deref().and_then(Path::file_stem).unwrap_or("app".as_ref());
            std::env::temp_dir().join("t3code-rune-dev").join(program).join("home")
        });
        Self::at(base).guarded()
    }

    /// A debug build that inherits the live server's shell must not end up in its data.
    pub fn guarded(self) -> Result<Self, String> {
        if !cfg!(debug_assertions) {
            return Ok(self);
        }
        let live = [Some(real_home()), from_env("T3CODE_HOME").map(absolute)];
        for live in live.into_iter().flatten().map(Self::at) {
            let same = resolve(&self.base) == resolve(&live.base);
            if same || resolve(&self.state).starts_with(resolve(&live.state)) {
                return Err(format!(
                    "a debug build may not use the T3 home at {}",
                    self.base.display()
                ));
            }
        }
        Ok(self)
    }

    pub fn logs(&self) -> PathBuf {
        self.state.join("logs")
    }

    pub fn create(&self) -> std::io::Result<()> {
        create_private_dir(&self.state)
    }
}

/// Creates missing folders readable by this user only. An existing folder keeps its mode.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Replaces a file in one step, readable by this user only.
pub fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}.tmp", crate::random::hex::<8>()));
    let temp = path.with_file_name(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temp)
        .and_then(|mut file| file.write_all(contents).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

fn real_home() -> PathBuf {
    std::env::home_dir().unwrap_or_default().join(".t3-code-rune")
}

fn from_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

fn absolute(path: impl Into<PathBuf>) -> PathBuf {
    let path = path.into();
    if let Ok(rest) = path.strip_prefix("~") {
        return std::env::home_dir().unwrap_or_default().join(rest);
    }
    std::path::absolute(&path).unwrap_or(path)
}

/// The real path of the longest part that exists, so a link into the live home is seen through.
fn resolve(path: &Path) -> PathBuf {
    let resolved = match (path.canonicalize(), path.parent(), path.file_name()) {
        (Ok(real), ..) => real,
        (Err(_), Some(parent), Some(name)) => resolve(parent).join(name),
        _ => path.to_owned(),
    };
    let mut normalized = PathBuf::new();
    for component in resolved.components() {
        if component == std::path::Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component.as_os_str());
        }
    }
    #[cfg(windows)]
    if let Some(plain) = normalized.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
        return PathBuf::from(plain);
    }
    normalized
}

/// Drops what belongs to a T3 server this app may have been started from. The HelmR launcher sets
/// `T3_URL`/`T3_TOKEN` and connects the client directly; child helpers should not inherit them.
pub fn clean_env(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if ["T3CODE_", "T3_", "OTEL_", "HELMR_"].iter().any(|prefix| text.starts_with(prefix)) {
            command.env_remove(&name);
        }
    }
}

/// 32 hex characters that stay the same from their first use on.
pub fn persistent_id(path: &Path) -> Option<String> {
    let is_id = |text: &str| text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit());
    if let Ok(text) = std::fs::read_to_string(path)
        && is_id(text.trim())
    {
        return Some(text.trim().to_owned());
    }
    let id = crate::random::hex::<16>();
    write_private(path, id.as_bytes()).ok()?;
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_builds_refuse_the_live_home() {
        assert!(Home::at(real_home()).guarded().is_err());
        assert!(Home::at(real_home().join("userdata/logs/..")).guarded().is_err());
        assert!(Home::at(std::env::temp_dir().join("t3-any")).guarded().is_ok());
    }

    #[test]
    fn clean_env_removes_helmr_and_t3_variables() {
        unsafe {
            std::env::set_var("HELMR_HOST_BOT_TOKENS", "bot-secret");
            std::env::set_var("HELMR_HOST_TOKEN", "host-secret");
            std::env::set_var("T3_TOKEN", "t3-secret");
        }
        let mut command = Command::new("unused");
        clean_env(&mut command);
        let removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in ["HELMR_HOST_BOT_TOKENS", "HELMR_HOST_TOKEN", "T3_TOKEN"] {
            assert!(removed.iter().any(|entry| entry == name), "{name} not removed: {removed:?}");
        }
        unsafe {
            std::env::remove_var("HELMR_HOST_BOT_TOKENS");
            std::env::remove_var("HELMR_HOST_TOKEN");
            std::env::remove_var("T3_TOKEN");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_live_home_is_seen_through() {
        let dir = std::env::temp_dir().join(format!("t3-link-{}", crate::random::hex::<8>()));
        std::fs::create_dir(&dir).unwrap();
        let link = dir.join("home");
        std::os::unix::fs::symlink(real_home(), &link).unwrap();
        let refused = Home::at(&link).guarded().is_err();
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert!(refused);
    }
}
