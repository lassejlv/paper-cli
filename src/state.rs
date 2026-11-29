use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileSource {
    Flag,
    Env,
    State,
    None,
}

impl FileSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Env => "env",
            Self::State => "state",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFile {
    pub id: Option<String>,
    pub source: FileSource,
}

pub fn resolve_file_id(flag: Option<&str>) -> ResolvedFile {
    if let Some(id) = flag.map(str::trim).filter(|id| !id.is_empty()) {
        return ResolvedFile {
            id: Some(id.to_owned()),
            source: FileSource::Flag,
        };
    }
    if let Ok(id) = env::var("PAPER_FILE_ID") {
        let id = id.trim();
        if !id.is_empty() {
            return ResolvedFile {
                id: Some(id.to_owned()),
                source: FileSource::Env,
            };
        }
    }
    match read_active_file() {
        Ok(Some(id)) => ResolvedFile {
            id: Some(id),
            source: FileSource::State,
        },
        _ => ResolvedFile {
            id: None,
            source: FileSource::None,
        },
    }
}

pub fn read_active_file() -> Result<Option<String>> {
    let path = active_file_path();
    if !path.is_file() {
        return Ok(None);
    }
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let id = contents.trim();
    if id.is_empty() {
        Ok(None)
    } else {
        Ok(Some(id.to_owned()))
    }
}

pub fn write_active_file(id: &str) -> Result<()> {
    let path = active_file_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state directory {}", parent.display()))?;
    }
    fs::write(&path, format!("{}\n", id.trim()))
        .with_context(|| format!("failed to write {}", path.display()))
}

pub fn clear_active_file() -> Result<()> {
    let path = active_file_path();
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to clear {}", path.display())),
    }
}

pub fn active_file_path() -> PathBuf {
    state_dir().join("active-file")
}

pub fn active_endpoint_path() -> PathBuf {
    state_dir().join("active-endpoint")
}

pub fn read_active_endpoint() -> Result<Option<String>> {
    let path = active_endpoint_path();
    if !path.is_file() {
        return Ok(None);
    }
    let contents =
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let endpoint = contents.trim();
    if endpoint.is_empty() {
        Ok(None)
    } else {
        Ok(Some(endpoint.to_owned()))
    }
}

pub fn write_active_endpoint(endpoint: &str) -> Result<()> {
    let path = active_endpoint_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create state directory {}", parent.display()))?;
    }
    fs::write(&path, format!("{}\n", endpoint.trim()))
        .with_context(|| format!("failed to write {}", path.display()))
}

pub fn clear_active_endpoint() -> Result<()> {
    let path = active_endpoint_path();
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to clear {}", path.display())),
    }
}

pub(crate) fn state_dir() -> PathBuf {
    if let Ok(dir) = env::var("PAPER_STATE_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(dir) = env::var("XDG_STATE_HOME") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return Path::new(dir).join("paper-cli");
        }
    }
    #[cfg(windows)]
    {
        if let Ok(dir) = env::var("LOCALAPPDATA") {
            let dir = dir.trim();
            if !dir.is_empty() {
                return Path::new(dir).join("paper-cli");
            }
        }
    }
    env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .map(|home| Path::new(&home).join(".local/state/paper-cli"))
        .unwrap_or_else(|_| PathBuf::from(".paper-cli-state"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::tempdir;

    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvGuard {
        key: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = env::var(key).ok();
            unsafe { env::set_var(key, value) };
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = env::var(key).ok();
            unsafe { env::remove_var(key) };
            Self { key, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            if let Some(previous) = &self.previous {
                unsafe { env::set_var(self.key, previous) };
            } else {
                unsafe { env::remove_var(self.key) };
            }
        }
    }

    #[test]
    fn resolve_prefers_flag_then_env_then_state() {
        let _lock = ENV_LOCK.lock().unwrap();
        let directory = tempdir().unwrap();
        let _state = EnvGuard::set("PAPER_STATE_DIR", directory.path().to_str().unwrap());
        let _file = EnvGuard::unset("PAPER_FILE_ID");

        write_active_file("from-state").unwrap();
        assert_eq!(
            resolve_file_id(None),
            ResolvedFile {
                id: Some("from-state".into()),
                source: FileSource::State
            }
        );

        let _env = EnvGuard::set("PAPER_FILE_ID", "from-env");
        assert_eq!(
            resolve_file_id(None),
            ResolvedFile {
                id: Some("from-env".into()),
                source: FileSource::Env
            }
        );
        assert_eq!(
            resolve_file_id(Some("from-flag")),
            ResolvedFile {
                id: Some("from-flag".into()),
                source: FileSource::Flag
            }
        );
    }

    #[test]
    fn write_read_and_clear_active_file() {
        let _lock = ENV_LOCK.lock().unwrap();
        let directory = tempdir().unwrap();
        let _state = EnvGuard::set("PAPER_STATE_DIR", directory.path().to_str().unwrap());
        let _file = EnvGuard::unset("PAPER_FILE_ID");

        assert_eq!(read_active_file().unwrap(), None);
        write_active_file(" file-1 ").unwrap();
        assert_eq!(read_active_file().unwrap().as_deref(), Some("file-1"));
        clear_active_file().unwrap();
        assert_eq!(read_active_file().unwrap(), None);
        clear_active_file().unwrap();
    }

    #[test]
    fn write_read_and_clear_active_endpoint() {
        let _lock = ENV_LOCK.lock().unwrap();
        let directory = tempdir().unwrap();
        let _state = EnvGuard::set("PAPER_STATE_DIR", directory.path().to_str().unwrap());

        assert_eq!(read_active_endpoint().unwrap(), None);
        write_active_endpoint(" https://mcp.paper.design ").unwrap();
        assert_eq!(
            read_active_endpoint().unwrap().as_deref(),
            Some("https://mcp.paper.design")
        );
        clear_active_endpoint().unwrap();
        assert_eq!(read_active_endpoint().unwrap(), None);
        clear_active_endpoint().unwrap();
    }
}
