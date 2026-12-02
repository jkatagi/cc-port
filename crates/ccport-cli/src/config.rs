use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde::{Deserialize, Serialize};

use crate::{
    diagnostic::{CliError, Result},
    launch::settings::ShareOptions,
    profile::{Credential, Profile, validate_name},
};

const MAX_CONFIG: u64 = 256 * 1024;
const DEFAULTS: &str = include_str!("defaults.toml");

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    schema_version: u32,
    pub(crate) default_profile: String,
    pub(crate) credentials: BTreeMap<String, Credential>,
    pub(crate) profiles: BTreeMap<String, Profile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claude_root: Option<PathBuf>,
    #[serde(default)]
    pub(crate) sharing: Sharing,
}

#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Sharing {
    settings: bool,
    skills: bool,
    agents: bool,
    hooks: bool,
    memory: bool,
    sessions: bool,
    agent_delegation_policy: bool,
}

impl Default for Sharing {
    fn default() -> Self {
        Self {
            settings: true,
            skills: true,
            agents: true,
            hooks: false,
            memory: false,
            sessions: false,
            agent_delegation_policy: false,
        }
    }
}

impl Sharing {
    pub(crate) fn delegation_enabled(&self) -> bool {
        self.agent_delegation_policy
    }

    pub(crate) fn options(&self, sessions: Option<bool>) -> ShareOptions {
        ShareOptions {
            settings: self.settings,
            skills: self.skills,
            agents: self.agents,
            hooks: self.hooks,
            memory: self.memory,
            sessions: sessions.unwrap_or(self.sessions),
        }
    }
}

impl Config {
    fn parse(input: &str) -> Result<Self> {
        // TOML parser errors may include input values, so do not display them directly.
        let config: Self = toml::from_str(input).map_err(|_| {
            CliError::invalid(
                "invalid_toml",
                "Invalid TOML configuration. Check for unknown or duplicate fields",
            )
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != 2 {
            return Err(migration_required());
        }
        if self
            .claude_root
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(CliError::invalid(
                "invalid_config_dir",
                "claude_root must be an absolute path",
            ));
        }
        for (id, item) in &self.credentials {
            validate_name(id)?;
            item.validate()?;
        }
        for (name, profile) in &self.profiles {
            validate_name(name)?;
            profile.validate(&self.credentials)?;
            profile.policy(name)?.validate()?;
        }
        self.get(&self.default_profile).map(|_| ())
    }

    pub(crate) fn get(&self, name: &str) -> Result<&Profile> {
        validate_name(name)?;
        self.profiles
            .get(name)
            .ok_or_else(|| CliError::invalid("unknown_profile", "Unknown profile"))
    }
}

pub(crate) struct Loaded {
    pub(crate) config: Config,
    pub(crate) from_file: bool,
}

fn migration_required() -> CliError {
    CliError::invalid(
        "config_migration_required",
        "This configuration uses the legacy schema. Back up the file, reinitialize with `ccport profiles init`, then sign in again; legacy credentials were not accessed or migrated",
    )
}

fn preflight_schema(input: &str) -> Result<()> {
    // Inspect only migration markers before deserializing typed credentials/profiles.
    // This prevents legacy Codex auth paths from reaching any credential resolution.
    let value: toml::Value = toml::from_str(input).map_err(|_| {
        CliError::invalid(
            "invalid_toml",
            "Invalid TOML configuration. Check for unknown or duplicate fields",
        )
    })?;
    let schema = value
        .get("schema_version")
        .and_then(toml::Value::as_integer);
    let legacy = value
        .get("credentials")
        .and_then(toml::Value::as_table)
        .is_some_and(|credentials| {
            credentials.values().any(|credential| {
                credential.get("provider").and_then(toml::Value::as_str) == Some("codex")
                    || credential.get("source").and_then(toml::Value::as_str) == Some("codex-cli")
            })
        })
        || value
            .get("profiles")
            .and_then(toml::Value::as_table)
            .is_some_and(|profiles| {
                profiles.contains_key("codex")
                    || profiles.values().any(|profile| {
                        profile
                            .get("providers")
                            .and_then(toml::Value::as_array)
                            .is_some_and(|providers| {
                                providers
                                    .iter()
                                    .any(|provider| provider.as_str() == Some("codex"))
                            })
                            || profile
                                .get("credentials")
                                .and_then(toml::Value::as_table)
                                .is_some_and(|bindings| bindings.contains_key("codex"))
                    })
            });
    if legacy || schema == Some(1) {
        return Err(migration_required());
    }
    Ok(())
}

pub(crate) fn load(path: &Path) -> Result<Loaded> {
    match read(path)? {
        Some(text) => {
            preflight_schema(&text)?;
            Ok(Loaded {
                config: Config::parse(&text)?,
                from_file: true,
            })
        }
        None => Ok(Loaded {
            config: Config::parse(DEFAULTS)?,
            from_file: false,
        }),
    }
}

pub(crate) fn initialize(path: &Path) -> Result<()> {
    let _lock = lock(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(CliError::invalid(
                "config_exists",
                "The configuration file already exists and was not changed",
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(_) => return Err(storage_failure()),
    }
    write_atomic(path, DEFAULTS.as_bytes(), true)
}

pub(crate) fn set_default(path: &Path, name: &str) -> Result<()> {
    let _lock = lock(path)?;
    let mut config = load(path)?.config;
    config.get(name)?;
    if config.default_profile == name && fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    config.default_profile = name.to_owned();
    let updated = toml::to_string_pretty(&config).map_err(|_| storage_failure())?;
    write_atomic(path, updated.as_bytes(), false)
}

fn read(path: &Path) -> Result<Option<String>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(storage_failure()),
    };
    let metadata = file.metadata().map_err(|_| storage_failure())?;
    if !metadata.is_file() || !trusted(&metadata, 0o022) {
        return Err(CliError::failure(
            "unsafe_config_permissions",
            "Check the configuration file’s ownership and write permissions",
        ));
    }
    let mut text = String::new();
    file.take(MAX_CONFIG + 1)
        .read_to_string(&mut text)
        .map_err(|err| {
            if err.kind() == io::ErrorKind::InvalidData {
                CliError::invalid("invalid_toml", "Save the TOML configuration as UTF-8")
            } else {
                storage_failure()
            }
        })?;
    if text.len() as u64 > MAX_CONFIG {
        return Err(CliError::invalid(
            "config_too_large",
            "The TOML configuration exceeds the size limit",
        ));
    }
    Ok(Some(text))
}

fn trusted(metadata: &fs::Metadata, disallowed: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no input and does not change shared state.
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & disallowed == 0
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, disallowed);
        false
    }
}

fn lock(path: &Path) -> Result<File> {
    let parent = path.parent().ok_or_else(storage_failure)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent).map_err(|_| storage_failure())?;
    let metadata = fs::symlink_metadata(parent).map_err(|_| storage_failure())?;
    if !metadata.is_dir() || !trusted(&metadata, 0o022) {
        return Err(CliError::failure(
            "unsafe_config_directory",
            "Check the configuration directory’s ownership and write permissions",
        ));
    }
    let lock_path = path.with_extension("toml.lock");
    let mut options = OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(lock_path).map_err(|_| storage_failure())?;
        let metadata = file.metadata().map_err(|_| storage_failure())?;
        if !metadata.is_file() || !trusted(&metadata, 0o077) {
            return Err(storage_failure());
        }
        // SAFETY: The file owns the descriptor for the call and releases the lock on drop.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(CliError::failure(
                "config_locked",
                "Another process is updating the configuration",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let _ = (lock_path, options);
        Err(storage_failure())
    }
}

fn write_atomic(path: &Path, bytes: &[u8], no_replace: bool) -> Result<()> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = path.parent().ok_or_else(storage_failure)?;
    let temp = parent.join(format!(
        ".ccport-config-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(|_| storage_failure())?;
    let result = (|| {
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| storage_failure())?;
        if no_replace {
            fs::hard_link(&temp, path).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    CliError::invalid(
                        "config_exists",
                        "The configuration file already exists and was not changed",
                    )
                } else {
                    storage_failure()
                }
            })
        } else {
            fs::rename(&temp, path).map_err(|_| storage_failure())
        }
    })();
    drop(file);
    let _ = fs::remove_file(temp);
    result
}

fn storage_failure() -> CliError {
    CliError::failure(
        "config_io",
        "Could not read or write the configuration file",
    )
}

pub(crate) fn file_path(path: &Path, home: &Path, cwd: &Path) -> PathBuf {
    path.strip_prefix("~")
        .map_or_else(|_| cwd.join(path), |rest| home.join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_config_requires_migration_without_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for legacy in [
            DEFAULTS.replace("schema_version = 2", "schema_version = 1"),
            DEFAULTS.replace("source = 'siwc'", "source = 'codex-cli'"),
            DEFAULTS.replace("profiles.openai", "profiles.codex"),
        ] {
            fs::write(&path, &legacy).unwrap();
            let error = load(&path)
                .err()
                .expect("legacy configuration must be rejected");
            assert_eq!(
                error.document()["error"]["code"],
                "config_migration_required"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        }
    }

    #[test]
    fn schema_rejects_unknown_duplicates_reserved_mixed_and_mismatch() {
        for text in [
            DEFAULTS.replace("schema_version = 2", "schema_version = 1"),
            format!("unknown = 1\n{DEFAULTS}"),
            format!("{DEFAULTS}\n[profiles.openai]\n"),
            DEFAULTS.replace("profiles.mixed", "profiles.bad.Name"),
            DEFAULTS.replace("profiles.openai", "profiles.doctor"),
            DEFAULTS.replace(
                "allow_cross_provider = true",
                "allow_cross_provider = false",
            ),
            DEFAULTS.replace("default_profile = 'openai'", "default_profile = 'missing'"),
            DEFAULTS.replace("source = 'siwc'", "source = 'claude-cli'"),
            DEFAULTS.replace("openai = 'openai'", "openai = 'missing'"),
            DEFAULTS.replace("config_mode = 'isolated'", "config_mode = 'ephemeral'"),
        ] {
            assert!(Config::parse(&text).is_err());
        }
    }

    #[test]
    fn init_and_set_default_are_atomic_and_do_not_modify_failed_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let built_in = load(&path).unwrap();
        assert!(!built_in.from_file);
        assert_eq!(built_in.config.default_profile, "openai");
        initialize(&path).unwrap();
        let start = fs::read(&path).unwrap();
        assert_eq!(initialize(&path).unwrap_err().exit, 2);
        assert_eq!(set_default(&path, "missing").unwrap_err().exit, 2);
        assert_eq!(fs::read(&path).unwrap(), start);
        set_default(&path, "glm").unwrap();
        assert_eq!(load(&path).unwrap().config.default_profile, "glm");
        #[cfg(unix)]
        assert!(trusted(&fs::metadata(path).unwrap(), 0o077));
    }
}
