use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use crate::diagnostic::{CliError, Result};

#[derive(Default)]
pub(crate) struct Environment(BTreeMap<OsString, OsString>);

impl Environment {
    pub(crate) fn capture() -> Self {
        Self(std::env::vars_os().collect())
    }

    pub(crate) fn get(&self, key: &str) -> Option<&OsStr> {
        self.0.get(OsStr::new(key)).map(OsString::as_os_str)
    }

    pub(crate) fn text(&self, key: &str) -> Result<Option<&str>> {
        self.get(key)
            .map(|v| {
                v.to_str().ok_or_else(|| {
                    CliError::invalid(
                        "invalid_environment",
                        "An environment variable is not valid UTF-8",
                    )
                })
            })
            .transpose()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.0.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }

    #[cfg(test)]
    pub(crate) fn fixture(entries: &[(&str, &OsStr)]) -> Self {
        Self(
            entries
                .iter()
                .map(|(k, v)| (OsString::from(k), v.to_os_string()))
                .collect(),
        )
    }
}

#[derive(Clone)]
pub(crate) struct Paths {
    pub(crate) config: PathBuf,
    pub(crate) state: PathBuf,
    pub(crate) cache: PathBuf,
    pub(crate) claude_root: PathBuf,
    pub(crate) shared_root: PathBuf,
    pub(crate) home: PathBuf,
    pub(crate) cwd: PathBuf,
}

impl Paths {
    pub(crate) fn with_config(&self, env: &Environment, config: &crate::config::Config) -> Self {
        let mut paths = self.clone();
        if env
            .get("CCPORT_CONFIG_DIR")
            .is_none_or(|value| value.is_empty())
            && let Some(root) = &config.claude_root
        {
            paths.claude_root = root.clone();
        }
        paths
    }

    pub(crate) fn resolve(env: &Environment, cwd: PathBuf) -> Result<Self> {
        let home = env
            .get("HOME")
            .map(PathBuf::from)
            .or_else(|| env.get("USERPROFILE").map(PathBuf::from))
            .filter(|p| p.is_absolute())
            .ok_or_else(|| CliError::invalid("missing_home", "HOME must be an absolute path"))?;
        let xdg = |var, fallback| {
            env.get(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(fallback))
        };
        let app = xdg("XDG_CONFIG_HOME", ".config").join("cc-port");
        let override_path = |var, fallback: PathBuf| {
            env.get(var)
                .filter(|v| !v.is_empty())
                .map(|v| cwd.join(v))
                .unwrap_or(fallback)
        };
        Ok(Self {
            config: override_path("CCPORT_CONFIG_FILE", app.join("config.toml")),
            state: xdg("XDG_STATE_HOME", ".local/state").join("cc-port"),
            cache: xdg("XDG_CACHE_HOME", ".cache").join("cc-port"),
            claude_root: override_path("CCPORT_CONFIG_DIR", app.join("claude")),
            shared_root: override_path("CCPORT_SHARE_BASE", home.join(".claude")),
            home,
            cwd,
        })
    }
}

pub(crate) trait Clock {
    fn now(&self) -> SystemTime;
}

pub(crate) struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

pub(crate) trait ChildRunner {
    fn run(
        &self,
        bin: &Path,
        args: &[OsString],
        env: &BTreeMap<OsString, OsString>,
        cwd: &Path,
    ) -> io::Result<u8>;
}

pub(crate) struct SystemChild;
impl ChildRunner for SystemChild {
    fn run(
        &self,
        bin: &Path,
        args: &[OsString],
        env: &BTreeMap<OsString, OsString>,
        cwd: &Path,
    ) -> io::Result<u8> {
        let status = Command::new(bin)
            .args(args)
            .env_clear()
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()?;
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = status.signal() {
                return Ok(u8::try_from(128 + signal).unwrap_or(1));
            }
        }
        Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1))
    }
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.is_file() && meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            meta.is_file()
        }
    })
}

pub(crate) fn find_executable(name: &OsStr, env: &Environment, cwd: &Path) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.components().count() > 1 || path.is_absolute() {
        let candidate = cwd.join(path);
        return executable(&candidate).then_some(candidate);
    }
    std::env::split_paths(env.get("PATH")?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| cwd.join(dir).join(name))
        .find(|p| executable(p))
}

pub(crate) fn claude_bin(env: &Environment, paths: &Paths) -> Option<PathBuf> {
    find_executable(
        env.get("CCPORT_CLAUDE_BIN")
            .unwrap_or_else(|| OsStr::new("claude")),
        env,
        &paths.cwd,
    )
}

pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(a), fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        fs::canonicalize(a)
            .ok()
            .zip(fs::canonicalize(b).ok())
            .is_some_and(|(a, b)| a == b)
    }
}

pub(crate) fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().map_err(|_| {
        CliError::failure(
            "current_directory_unavailable",
            "Could not determine the working directory",
        )
    })
}
