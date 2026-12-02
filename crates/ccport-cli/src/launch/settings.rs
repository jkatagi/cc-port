use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

const MANIFEST: &str = ".ccport-managed.json";
const LOCK: &str = ".ccport-settings.lock";
const SHARED_KEYS: &[&str] = &[
    "attribution",
    "cleanupPeriodDays",
    "enabledPlugins",
    "env",
    "extraKnownMarketplaces",
    "fileSuggestion",
    "language",
    "mcpServers",
    "outputStyle",
    "permissions",
    "plansDirectory",
    "statusLine",
    "alwaysThinkingEnabled",
];
const RESERVED_ENV: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "CLAUDE_CODE_DISABLE_1M_CONTEXT",
    "ZAI_API_KEY",
    "CCP_ALIAS_PROVIDER",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
];

#[derive(Clone, Debug)]
pub(crate) struct ShareOptions {
    pub(crate) settings: bool,
    pub(crate) skills: bool,
    pub(crate) agents: bool,
    pub(crate) hooks: bool,
    pub(crate) memory: bool,
    pub(crate) sessions: bool,
}

impl Default for ShareOptions {
    fn default() -> Self {
        Self {
            settings: true,
            skills: true,
            agents: true,
            hooks: false,
            memory: false,
            sessions: false,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SettingsPreparation {
    pub(crate) overlay: Value,
    pub(crate) warnings: Vec<ShareWarning>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) struct ShareWarning {
    item: &'static str,
    reason: &'static str,
}

impl std::fmt::Display for ShareWarning {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "{}: {}", self.item, self.reason)
    }
}

fn warn_once(warnings: &mut Vec<ShareWarning>, item: &'static str, reason: &'static str) {
    let warning = ShareWarning { item, reason };
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

#[derive(Debug, Error)]
pub(crate) enum SettingsError {
    #[error("Invalid JSON object format or size")]
    InvalidSettings,
    #[error("Reserved setting keys are not allowed")]
    ReservedKey,
    #[error("Conflicting path or unexpected file type")]
    UnsafePath,
    #[error("Unsafe owner or write permissions")]
    UnsafePermissions,
    #[error("The shared source overlaps the isolated profile")]
    ProfileOverlap,
    #[error("Symbolic link loop")]
    LinkLoop,
    #[error("Symbolic link target not found")]
    LinkMissing,
    #[error("Symbolic links are not allowed at this path")]
    LinkNotAllowed,
    #[error("Sharing requires a real directory you own. Check existing links or saved sessions")]
    InvalidSessions,
    #[error("Could not read or write settings ({})", .0.kind())]
    Io(#[source] io::Error),
    #[error("{item}: {cause}")]
    Context {
        item: &'static str,
        #[source]
        cause: Box<SettingsError>,
    },
}

impl SettingsError {
    fn at(self, item: &'static str) -> Self {
        Self::Context {
            item,
            cause: Box::new(self),
        }
    }

    pub(crate) fn kind(&self) -> &Self {
        match self {
            Self::Context { cause, .. } => cause.kind(),
            other => other,
        }
    }
}

impl From<io::Error> for SettingsError {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::PermissionDenied {
            return Self::UnsafePermissions;
        }
        Self::Io(error)
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Managed {
    links: BTreeMap<String, String>,
    #[serde(default)]
    settings_keys: Vec<String>,
}

struct LockGuard {
    _file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // flock is released when the descriptor closes.
    }
}

pub(crate) fn reserved_env(key: &str) -> bool {
    key.starts_with("ANTHROPIC_")
        || key.starts_with("OPENAI_")
        || key.starts_with("SIWC_")
        || key.starts_with("CHATGPT_")
        || key.starts_with("CLAUDE_CODE_USE_")
        || key.starts_with("_CLAUDE_CODE_")
        || key.starts_with("CCPORT_")
        || key.starts_with("CCP_")
        || (key.starts_with("CLAUDE_CODE_") && key.contains("MODEL"))
        || RESERVED_ENV.contains(&key)
}

pub(crate) fn validate_overlay(value: &Value) -> Result<(), SettingsError> {
    let object = value.as_object().ok_or(SettingsError::InvalidSettings)?;
    for key in object.keys() {
        if is_reserved_setting(key) {
            return Err(SettingsError::ReservedKey);
        }
    }
    if let Some(env) = object.get("env") {
        let env = env.as_object().ok_or(SettingsError::InvalidSettings)?;
        for key in env.keys() {
            if reserved_env(key) {
                return Err(SettingsError::ReservedKey);
            }
        }
    }
    Ok(())
}

fn is_reserved_setting(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase();
    key.starts_with("ANTHROPIC_")
        || RESERVED_ENV.contains(&key)
        || [
            "account",
            "auth",
            "endpoint",
            "model",
            "firstparty",
            "apikeyhelper",
        ]
        .iter()
        .any(|fragment| normalized.contains(fragment))
        || matches!(normalized.as_str(), "provider" | "baseurl" | "oauth")
}

pub(crate) fn prepare(
    profile_dir: &Path,
    shared_root: &Path,
    project_dir: &Path,
    options: &ShareOptions,
) -> Result<SettingsPreparation, SettingsError> {
    let shared = match fs::symlink_metadata(shared_root) {
        Ok(_) => {
            Some(canonical_root(shared_root).map_err(|error| error.at("shared source directory"))?)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(SettingsError::from(err).at("shared source directory")),
    };
    if let Some(shared) = &shared {
        // Do not create directories or locks inside a misconfigured shared source.
        let existing = profile_dir
            .ancestors()
            .find(|path| path.exists())
            .ok_or_else(|| SettingsError::UnsafePath.at("profile_dir"))?;
        let suffix = profile_dir
            .strip_prefix(existing)
            .map_err(|_| SettingsError::UnsafePath.at("profile_dir"))?;
        let prospective = resolve_link(existing)
            .map_err(|error| error.at("profile_dir"))?
            .join(suffix);
        if prospective.starts_with(shared) || shared.starts_with(&prospective) {
            return Err(SettingsError::ProfileOverlap.at("profile_dir"));
        }
    }
    ensure_profile_dir(profile_dir).map_err(|error| error.at("profile_dir"))?;
    let _lock = lock(profile_dir).map_err(|error| error.at("profile directory lock"))?;
    if let Some(shared) = shared {
        prepare_locked(profile_dir, &shared, project_dir, options)
    } else {
        let isolated = ShareOptions {
            settings: false,
            skills: false,
            agents: false,
            memory: false,
            hooks: false,
            sessions: options.sessions,
        };
        prepare_locked(profile_dir, shared_root, project_dir, &isolated)
    }
}

fn prepare_locked(
    profile_dir: &Path,
    shared: &Path,
    project_dir: &Path,
    options: &ShareOptions,
) -> Result<SettingsPreparation, SettingsError> {
    let profile_target = resolve_link(profile_dir).map_err(|error| error.at("profile_dir"))?;
    let private_sources = protected_shared_paths(shared);
    let mut managed =
        read_manifest(profile_dir).map_err(|error| error.at("managed links manifest"))?;
    if !options.sessions {
        reject_local_session_links(profile_dir).map_err(|error| error.at("sessions"))?;
    }
    let mut warnings = Vec::new();

    let dedicated_path = profile_dir.join("settings.json");
    let mut dedicated =
        read_settings(&dedicated_path).map_err(|error| error.at("isolated settings.json"))?;
    dedicated.retain(|key, _| key == "model" || !is_reserved_setting(key));
    if let Some(env) = dedicated.get_mut("env") {
        *env = Value::Object(
            filtered_env(env).map_err(|error| error.at("env in the isolated settings.json"))?,
        );
    }
    let mut shared_settings = Map::new();
    if options.settings {
        let path = shared.join("settings.json");
        let item = "shared settings.json";
        if entry_present(&path).map_err(|error| error.at(item))? {
            let canonical = resolve_link(&path).map_err(|error| error.at(item))?;
            verify_profile_boundary(&canonical, &profile_target).map_err(|error| error.at(item))?;
            verify_shared_asset_boundary(&canonical, shared, &private_sources)
                .map_err(|error| error.at(item))?;
            let source = read_shared_settings(&canonical).map_err(|error| error.at(item))?;
            for key in SHARED_KEYS {
                if let Some(value) = source.get(*key) {
                    if *key == "env" {
                        let filtered = filtered_env(value)
                            .map_err(|error| error.at("env in the shared settings.json"))?;
                        if !filtered.is_empty() {
                            shared_settings.insert((*key).to_owned(), Value::Object(filtered));
                        }
                    } else {
                        shared_settings.insert((*key).to_owned(), value.clone());
                    }
                }
            }
            if options.hooks
                && let Some(value) = source.get("hooks")
            {
                shared_settings.insert("hooks".into(), value.clone());
            }
        }
    }
    // Keep the isolated settings intact and overlay them on the selected shared settings.
    managed.settings_keys = shared_settings.keys().cloned().collect();
    let mut overlay = Value::Object(shared_settings);
    merge_values(&mut overlay, Value::Object(dedicated));

    for (name, enabled) in [("skills", options.skills), ("agents", options.agents)] {
        let result = if enabled {
            link_items(
                shared,
                profile_dir,
                &profile_target,
                &private_sources,
                name,
                &mut managed,
                &mut warnings,
            )
        } else {
            remove_managed_group(profile_dir, &format!("{name}/"), &mut managed)
        };
        result.map_err(|error| error.at(name))?;
    }
    let memory = if options.memory {
        link_project_memory(
            shared,
            profile_dir,
            project_dir,
            &mut managed,
            &mut warnings,
        )
    } else {
        remove_managed_group(profile_dir, "projects/", &mut managed)
    };
    memory.map_err(|error| error.at("project memory"))?;
    if options.sessions {
        link_sessions(shared, profile_dir, &mut managed).map_err(|error| error.at("sessions"))?;
    }
    write_manifest(profile_dir, &managed).map_err(|error| error.at("managed links manifest"))?;
    Ok(SettingsPreparation { overlay, warnings })
}

fn filtered_env(value: &Value) -> Result<Map<String, Value>, SettingsError> {
    let env = value.as_object().ok_or(SettingsError::InvalidSettings)?;
    Ok(env
        .iter()
        .filter(|(key, _)| !reserved_env(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect())
}

pub(crate) fn merge_values(target: &mut Value, overlay: Value) {
    match (target, overlay) {
        (Value::Object(target), Value::Object(source)) => {
            for (key, value) in source {
                if let Some(existing) = target.get_mut(&key) {
                    merge_values(existing, value);
                } else {
                    target.insert(key, value);
                }
            }
        }
        (target, overlay) => *target = overlay,
    }
}

pub(crate) fn ephemeral_overlay(config_dir: &Path) -> Result<Value, SettingsError> {
    // Pass only unmanaged settings without creating or modifying auth, history, or hook files.
    reject_local_session_links(config_dir).map_err(|error| error.at("sessions"))?;
    let item = "existing settings.json";
    let source = config_dir.join("settings.json");
    let mut overlay = if entry_present(&source).map_err(|error| error.at(item))? {
        let canonical = resolve_link(&source).map_err(|error| error.at(item))?;
        read_shared_settings(&canonical).map_err(|error| error.at(item))?
    } else {
        Map::new()
    };
    overlay.retain(|key, _| !is_reserved_setting(key));
    if let Some(env) = overlay.get_mut("env") {
        *env = Value::Object(
            filtered_env(env).map_err(|error| error.at("env in the existing settings.json"))?,
        );
    }
    Ok(Value::Object(overlay))
}

fn reject_local_session_links(path: &Path) -> Result<(), SettingsError> {
    match fs::symlink_metadata(path.join("sessions")) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SettingsError::InvalidSessions),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_settings(path: &Path) -> Result<Map<String, Value>, SettingsError> {
    let Some(bytes) = read_regular(path, 1024 * 1024, 0o022)? else {
        return Ok(Map::new());
    };
    serde_json::from_slice(&bytes).map_err(|_| SettingsError::InvalidSettings)
}

fn read_shared_settings(canonical: &Path) -> Result<Map<String, Value>, SettingsError> {
    verify_ancestors(canonical)?;
    // Open the verified canonical path with O_NOFOLLOW and check the resulting descriptor.
    read_settings(canonical)
}

fn resolve_link(path: &Path) -> Result<PathBuf, SettingsError> {
    fs::canonicalize(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            SettingsError::LinkMissing
        } else if error.raw_os_error() == Some(libc::ELOOP) {
            SettingsError::LinkLoop
        } else {
            error.into()
        }
    })
}

fn non_symlink_open_error(error: io::Error) -> SettingsError {
    if error.raw_os_error() == Some(libc::ELOOP) {
        SettingsError::LinkNotAllowed
    } else {
        error.into()
    }
}

fn canonical_root(path: &Path) -> Result<PathBuf, SettingsError> {
    let resolved = resolve_link(path)?;
    let metadata = checked_source(&resolved)?;
    if !metadata.is_dir() {
        return Err(SettingsError::UnsafePath);
    }
    Ok(resolved)
}

fn verify_profile_boundary(source: &Path, profile: &Path) -> Result<(), SettingsError> {
    if source.starts_with(profile) || profile.starts_with(source) {
        return Err(SettingsError::ProfileOverlap);
    }
    Ok(())
}

fn protected_shared_paths(shared: &Path) -> Vec<PathBuf> {
    ["projects", "sessions"]
        .into_iter()
        .flat_map(|name| {
            let path = shared.join(name);
            let resolved = fs::canonicalize(&path)
                .ok()
                .filter(|resolved| resolved != &path);
            std::iter::once(path).chain(resolved)
        })
        .collect()
}

fn verify_shared_asset_boundary(
    source: &Path,
    shared: &Path,
    private_sources: &[PathBuf],
) -> Result<(), SettingsError> {
    // Never link the entire shared source or its session and history directories, even through aliases.
    if shared.starts_with(source)
        || private_sources
            .iter()
            .any(|private| source.starts_with(private) || private.starts_with(source))
    {
        return Err(SettingsError::UnsafePath);
    }
    Ok(())
}

pub(crate) fn checked_source(canonical: &Path) -> Result<fs::Metadata, SettingsError> {
    verify_ancestors(canonical)?;
    let metadata = fs::symlink_metadata(canonical)?;
    if metadata.file_type().is_symlink() {
        return Err(SettingsError::UnsafePath);
    }
    if !safe_mode(&metadata, 0o022) {
        return Err(SettingsError::UnsafePermissions);
    }
    Ok(metadata)
}

fn verify_ancestors(path: &Path) -> Result<(), SettingsError> {
    for ancestor in path.ancestors().skip(1) {
        verify_directory_ancestor(&fs::symlink_metadata(ancestor)?)?;
    }
    Ok(())
}

pub(crate) fn trusted_owner(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() == 0 || owned_by_current_user(metadata)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

pub(crate) fn verify_directory_ancestor(metadata: &fs::Metadata) -> Result<(), SettingsError> {
    if !metadata.is_dir() {
        return Err(SettingsError::UnsafePath);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Reject ancestors owned by other users or replaceable by them.
        // Allow sticky shared directories such as /tmp when ownership is verified at each level.
        let safe_user_dir = owned_by_current_user(metadata) && safe_mode(metadata, 0o022);
        let safe_root_dir =
            metadata.uid() == 0 && (metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0);
        if !safe_user_dir && !safe_root_dir {
            return Err(SettingsError::UnsafePermissions);
        }
    }
    Ok(())
}

fn read_regular(path: &Path, limit: u64, forbidden: u32) -> Result<Option<Vec<u8>>, SettingsError> {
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
        Err(err) => return Err(non_symlink_open_error(err)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(SettingsError::UnsafePath);
    }
    if !safe_mode(&meta, forbidden) {
        return Err(SettingsError::UnsafePermissions);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(SettingsError::InvalidSettings);
    }
    Ok(Some(bytes))
}

fn ensure_profile_dir(profile: &Path) -> Result<(), SettingsError> {
    // The profile, profiles directory, and root must be real directories; do not create through symlinks.
    let depth = if profile
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "profiles")
    {
        3
    } else {
        2
    };
    for path in profile.ancestors().take(depth) {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(SettingsError::LinkNotAllowed),
            Ok(meta) if !meta.is_dir() => return Err(SettingsError::UnsafePath),
            Ok(meta) if !safe_mode(&meta, 0o022) => return Err(SettingsError::UnsafePermissions),
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    create_dirs(profile)?;
    make_profile_private(profile)
}

#[cfg(unix)]
fn make_profile_private(profile: &Path) -> Result<(), SettingsError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    // The official CLI may create profiles with umask 022.
    // Open the real directory without following links and apply mode 0700 to the verified descriptor.
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(profile)
        .map_err(non_symlink_open_error)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() {
        return Err(SettingsError::UnsafePath);
    }
    if !safe_mode(&metadata, 0o022) {
        return Err(SettingsError::UnsafePermissions);
    }
    if metadata.mode() & 0o7777 != 0o700 {
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_profile_private(_: &Path) -> Result<(), SettingsError> {
    Err(SettingsError::UnsafePermissions)
}

fn create_dirs(path: &Path) -> Result<(), SettingsError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn local_destination(
    profile: &Path,
    relative: &str,
    create: bool,
) -> Result<PathBuf, SettingsError> {
    use std::path::Component;
    let path = Path::new(relative);
    let mut cursor = profile.to_path_buf();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(SettingsError::UnsafePath);
        };
        cursor.push(name);
        if components.peek().is_some() {
            match fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.is_dir() && safe_mode(&meta, 0o022) => (),
                Ok(_) => return Err(SettingsError::UnsafePath),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    if create {
                        create_dirs(&cursor)?;
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(cursor)
}

#[cfg(unix)]
fn parse_user_private_group(uid: u32, gid: u32, passwd: &str, group: &str) -> Option<u32> {
    let mut user_name: Option<&str> = None;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let (Some(name), Some(_), Some(uid_str), Some(gid_str)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(entry_uid) = uid_str.parse::<u32>() else {
            continue;
        };
        let Ok(entry_gid) = gid_str.parse::<u32>() else {
            continue;
        };
        if entry_uid == uid {
            if user_name.is_some() || name.is_empty() || entry_gid != gid {
                return None;
            }
            user_name = Some(name);
        } else if entry_gid == gid {
            return None;
        }
    }
    let user_name = user_name?;
    let mut matched = false;
    for line in group.lines() {
        let mut fields = line.split(':');
        let (Some(name), Some(_), Some(gid_str), Some(members)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(entry_gid) = gid_str.parse::<u32>() else {
            continue;
        };
        if entry_gid != gid {
            continue;
        }
        if matched || name != user_name {
            return None;
        }
        let members = members.trim();
        if !members.is_empty() && members.split(',').any(|member| member != user_name) {
            return None;
        }
        matched = true;
    }
    matched.then_some(gid)
}

#[cfg(unix)]
pub(crate) fn user_private_group() -> Option<u32> {
    use std::sync::OnceLock;
    static CACHED: OnceLock<Option<u32>> = OnceLock::new();
    *CACHED.get_or_init(|| {
        // SAFETY: geteuid and getegid take no inputs and do not mutate shared state.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let passwd = fs::read_to_string("/etc/passwd").ok()?;
        let group = fs::read_to_string("/etc/group").ok()?;
        parse_user_private_group(uid, gid, &passwd, &group)
    })
}

pub(crate) fn safe_mode(meta: &fs::Metadata, forbidden: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !owned_by_current_user(meta) {
            return false;
        }
        let mode = meta.mode();
        if mode & forbidden == 0 {
            return true;
        }
        // On systems with User Private Groups (e.g. Ubuntu default umask 0002), group-write on
        // non-secret files/directories (forbidden == 0o022) is writable only by the effective user.
        forbidden == 0o022
            && mode & 0o002 == 0
            && user_private_group().is_some_and(|upg| meta.gid() == upg)
    }
    #[cfg(not(unix))]
    {
        let _ = (meta, forbidden);
        false
    }
}

fn link_items(
    shared: &Path,
    profile: &Path,
    profile_target: &Path,
    private_sources: &[PathBuf],
    group: &'static str,
    managed: &mut Managed,
    warnings: &mut Vec<ShareWarning>,
) -> Result<(), SettingsError> {
    let original = shared.join(group);
    let prefix = format!("{group}/");
    if !entry_present(&original)? {
        return remove_managed_group(profile, &prefix, managed);
    }
    let Some(source) = resolve_optional_asset(&original, group, warnings)? else {
        return remove_managed_group(profile, &prefix, managed);
    };
    verify_profile_boundary(&source, profile_target)?;
    verify_shared_asset_boundary(&source, shared, private_sources)?;
    if !checked_source(&source)?.is_dir() {
        return Err(SettingsError::UnsafePath);
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in fs::read_dir(&source)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(canonical) = resolve_optional_asset(&entry.path(), group, warnings)? else {
            continue;
        };
        verify_profile_boundary(&canonical, profile_target)?;
        if source.starts_with(&canonical) {
            warn_once(
                warnings,
                group,
                "skipped a cyclic link pointing to an ancestor of the shared source",
            );
            continue;
        }
        verify_shared_asset_boundary(&canonical, shared, private_sources)?;
        let metadata = checked_source(&canonical)?;
        if !(metadata.is_file() || metadata.is_dir()) || canonical.to_str().is_none() {
            return Err(SettingsError::UnsafePath);
        }
        let relative = format!("{prefix}{name_str}");
        let destination = local_destination(profile, &relative, true)?;
        install_link(
            &relative,
            &destination,
            &canonical,
            managed,
            warnings,
            group,
        )?;
        seen.insert(relative);
    }
    // Remove stale managed links when the shared source is missing or broken.
    let stale: Vec<_> = managed
        .links
        .keys()
        .filter(|path| path.starts_with(&prefix) && !seen.contains(*path))
        .cloned()
        .collect();
    for relative in stale {
        remove_managed_link(profile, &relative, managed)?;
    }
    Ok(())
}

fn resolve_optional_asset(
    path: &Path,
    group: &'static str,
    warnings: &mut Vec<ShareWarning>,
) -> Result<Option<PathBuf>, SettingsError> {
    match resolve_link(path) {
        Ok(path) => Ok(Some(path)),
        Err(SettingsError::LinkMissing) => {
            warn_once(
                warnings,
                group,
                "skipped a symbolic link whose target was not found",
            );
            Ok(None)
        }
        Err(SettingsError::LinkLoop) => {
            warn_once(warnings, group, "skipped a cyclic symbolic link");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn link_project_memory(
    shared: &Path,
    profile: &Path,
    project: &Path,
    managed: &mut Managed,
    warnings: &mut Vec<ShareWarning>,
) -> Result<(), SettingsError> {
    let project = resolve_link(project)?;
    let slug: String = project
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let ancestor = shared.join("projects").join(&slug);
    let source = ancestor.join("memory");
    if !entry_present(&source)? {
        return Ok(());
    }
    // Prevent a memory link from targeting the projects directory or an entire other project.
    let canonical = resolve_link(&source)?;
    if canonical != source || !checked_source(&canonical)?.is_dir() {
        return Err(SettingsError::UnsafePath);
    }
    let relative = format!("projects/{slug}/memory");
    let destination = local_destination(profile, &relative, true)?;
    install_link(
        &relative,
        &destination,
        &canonical,
        managed,
        warnings,
        "project memory",
    )
}

fn link_sessions(
    shared: &Path,
    profile: &Path,
    managed: &mut Managed,
) -> Result<(), SettingsError> {
    let source = shared.join("sessions");
    if !entry_present(&source)? {
        return reject_local_session_links(profile);
    }
    let metadata = fs::symlink_metadata(&source)?;
    if !metadata.is_dir() {
        return Err(SettingsError::InvalidSessions);
    }
    if !safe_mode(&metadata, 0o022) {
        return Err(SettingsError::UnsafePermissions);
    }
    let canonical = resolve_link(&source)?;
    if canonical != source {
        return Err(SettingsError::InvalidSessions);
    }
    let relative = "sessions";
    let destination = profile.join(relative);
    if let Ok(meta) = fs::symlink_metadata(&destination) {
        if meta.file_type().is_symlink() {
            let target = resolve_link(&destination)?;
            if target == canonical
                && managed
                    .links
                    .get(relative)
                    .is_some_and(|prior| Path::new(prior) == canonical)
            {
                return Ok(());
            }
            return Err(SettingsError::InvalidSessions);
        }
        if !meta.is_dir() {
            return Err(SettingsError::InvalidSessions);
        }
        if !safe_mode(&meta, 0o022) {
            return Err(SettingsError::UnsafePermissions);
        }
        if fs::read_dir(&destination)?.next().is_some() {
            return Err(SettingsError::InvalidSessions);
        }
        fs::remove_dir(&destination)?;
    }
    symlink(&canonical, &destination)?;
    managed
        .links
        .insert(relative.into(), canonical.to_string_lossy().into_owned());
    Ok(())
}

fn install_link(
    relative: &str,
    destination: &Path,
    target: &Path,
    managed: &mut Managed,
    warnings: &mut Vec<ShareWarning>,
    item: &'static str,
) -> Result<(), SettingsError> {
    if let Some(previous) = managed.links.get(relative) {
        if let Ok(metadata) = fs::symlink_metadata(destination) {
            if metadata.file_type().is_symlink()
                && fs::read_link(destination)? == Path::new(previous)
            {
                if target == Path::new(previous) {
                    return Ok(());
                }
                fs::remove_file(destination)?;
            } else {
                managed.links.remove(relative);
                warn_once(warnings, item, "kept the unmanaged destination unchanged");
                return Ok(());
            }
        }
    } else if fs::symlink_metadata(destination).is_ok() {
        warn_once(warnings, item, "kept the unmanaged destination unchanged");
        return Ok(());
    }
    symlink(target, destination)?;
    managed
        .links
        .insert(relative.into(), target.to_string_lossy().into_owned());
    Ok(())
}

fn remove_managed_group(
    profile: &Path,
    prefix: &str,
    managed: &mut Managed,
) -> Result<(), SettingsError> {
    let matches: Vec<_> = managed
        .links
        .keys()
        .filter(|key| key.starts_with(prefix))
        .cloned()
        .collect();
    for relative in matches {
        remove_managed_link(profile, &relative, managed)?;
    }
    Ok(())
}

fn remove_managed_link(
    profile: &Path,
    relative: &str,
    managed: &mut Managed,
) -> Result<(), SettingsError> {
    let destination = local_destination(profile, relative, false)?;
    if fs::symlink_metadata(&destination).is_ok_and(|meta| meta.file_type().is_symlink())
        && managed
            .links
            .get(relative)
            .zip(fs::read_link(&destination).ok())
            .is_some_and(|(target, actual)| Path::new(target) == actual)
    {
        fs::remove_file(destination)?;
    }
    managed.links.remove(relative);
    Ok(())
}

fn read_manifest(profile: &Path) -> Result<Managed, SettingsError> {
    let path = profile.join(MANIFEST);
    let Some(bytes) = read_regular(&path, 1024 * 1024, 0o077)? else {
        return Ok(Managed::default());
    };
    let managed: Managed =
        serde_json::from_slice(&bytes).map_err(|_| SettingsError::InvalidSettings)?;
    for (key, target) in &managed.links {
        use std::path::Component;
        let components: Vec<_> = Path::new(key).components().collect();
        let trusted_shape = match components.as_slice() {
            [Component::Normal(group), Component::Normal(_)] => {
                *group == "skills" || *group == "agents"
            }
            [
                Component::Normal(group),
                Component::Normal(_),
                Component::Normal(leaf),
            ] => *group == "projects" && *leaf == "memory",
            [Component::Normal(name)] => *name == "sessions",
            _ => false,
        };
        if !trusted_shape || !Path::new(target).is_absolute() {
            return Err(SettingsError::UnsafePath);
        }
    }
    Ok(managed)
}

fn entry_present(path: &Path) -> Result<bool, SettingsError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn write_manifest(profile: &Path, managed: &Managed) -> Result<(), SettingsError> {
    atomic_write(
        &profile.join(MANIFEST),
        &serde_json::to_vec(managed).map_err(|_| SettingsError::InvalidSettings)?,
        0o600,
    )
}

fn atomic_write(path: &Path, data: &[u8], mode: u32) -> Result<(), SettingsError> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let parent = path.parent().ok_or(SettingsError::UnsafePath)?;
    let temp = parent.join(format!(
        ".ccport-tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let mut file = options.open(&temp)?;
    let result = (|| -> io::Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.map_err(Into::into)
}

fn lock(profile: &Path) -> Result<LockGuard, SettingsError> {
    #[cfg(unix)]
    {
        use std::os::unix::{fs::OpenOptionsExt, io::AsRawFd};
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(profile.join(LOCK))
            .map_err(non_symlink_open_error)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(SettingsError::UnsafePath);
        }
        if !safe_mode(&meta, 0o077) {
            return Err(SettingsError::UnsafePermissions);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            // SAFETY: The file owns the descriptor throughout the lock operation.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            return Err(error.into());
        }
        Ok(LockGuard { _file: file })
    }
    #[cfg(not(unix))]
    {
        let _ = profile;
        Err(SettingsError::UnsafePath)
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(unix)]
fn owned_by_current_user(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.uid() == unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn owned_by_current_user(_: &fs::Metadata) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_json(path: &Path, value: Value) {
        create_dirs(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    #[test]
    fn adopts_owner_only_writable_profile_created_by_claude_code() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().unwrap();
        let profile = temp.path().join("claude/profiles/mixed");
        let profiles = profile.parent().unwrap();
        create_dirs(&profile).unwrap();
        fs::set_permissions(profiles, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o755)).unwrap();
        let preserved = profile.join("fixture-existing-file");
        fs::write(&preserved, b"keep").unwrap();

        prepare(
            &profile,
            &temp.path().join("unused-shared"),
            temp.path(),
            &ShareOptions::default(),
        )
        .unwrap();

        assert_eq!(
            fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(profiles).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read(preserved).unwrap(), b"keep");
    }

    #[test]
    fn refuses_to_adopt_untrusted_profile_paths() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let temp = tempdir().unwrap();
        let profile = temp.path().join("claude/profiles/mixed");
        create_dirs(&profile).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o757)).unwrap();
        assert!(matches!(
            ensure_profile_dir(&profile),
            Err(SettingsError::UnsafePermissions)
        ));
        assert_eq!(
            fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
            0o757
        );
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o775)).unwrap();
        if user_private_group().is_some_and(|upg| fs::metadata(&profile).unwrap().gid() == upg) {
            ensure_profile_dir(&profile).unwrap();
            assert_eq!(
                fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
                0o700
            );
        } else {
            assert!(matches!(
                ensure_profile_dir(&profile),
                Err(SettingsError::UnsafePermissions)
            ));
            assert_eq!(
                fs::metadata(&profile).unwrap().permissions().mode() & 0o777,
                0o775
            );
        }
        fs::remove_dir(&profile).unwrap();
        let target = temp.path().join("other-profile");
        create_dirs(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &profile).unwrap();
        assert!(matches!(
            ensure_profile_dir(&profile),
            Err(SettingsError::LinkNotAllowed)
        ));
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn user_private_group_parser_accepts_only_single_user_private_groups() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nalice:x:1000:1000:Alice:/home/alice:/bin/bash\nbob:x:1001:1001:Bob:/home/bob:/bin/bash\n";
        let group = "root:x:0:\nalice:x:1000:\nbob:x:1001:bob\nstaff:x:20:alice,bob\n";
        assert_eq!(
            parse_user_private_group(1000, 1000, passwd, group),
            Some(1000)
        );
        assert_eq!(
            parse_user_private_group(1001, 1001, passwd, group),
            Some(1001)
        );
        assert_eq!(parse_user_private_group(1000, 20, passwd, group), None);
        let shared_group = "alice:x:1000:bob\n";
        assert_eq!(
            parse_user_private_group(1000, 1000, passwd, shared_group),
            None
        );
        let shared_primary =
            "alice:x:1000:1000::/home/alice:/bin/bash\nbob:x:1001:1000::/home/bob:/bin/bash\n";
        assert_eq!(
            parse_user_private_group(1000, 1000, shared_primary, group),
            None
        );
    }

    #[test]
    fn shares_allowlisted_settings_and_preserves_profile_values() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let profile = tmp.path().join("profile");
        let project = tmp.path().join("project");
        fs::create_dir_all(&shared).unwrap();
        fs::create_dir_all(&project).unwrap();
        write_json(
            &shared.join("settings.json"),
            serde_json::json!({
                "theme":"light", "statusLine":{"type":"command","command":"shared"},
                "env":{"ANTHROPIC_BASE_URL":"danger","SAFE":"yes"}, "hooks":{"x":[]}, "apiKeyHelper":"bad"
            }),
        );
        write_json(
            &profile.join("settings.json"),
            serde_json::json!({
                "theme":"dark", "model":"local-model", "permissions":{"deny":["x"]},
                "env":{"CLAUDE_CONFIG_DIR":"another-home","ANTHROPIC_AUTH_TOKEN":"dummy","LOCAL":"ok"}
            }),
        );
        let original_settings = fs::read(profile.join("settings.json")).unwrap();
        let result = prepare(&profile, &shared, &project, &ShareOptions::default()).unwrap();
        assert_eq!(result.overlay["theme"], "dark");
        assert_eq!(result.overlay["model"], "local-model");
        assert_eq!(result.overlay["statusLine"]["command"], "shared");
        assert!(result.overlay["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(result.overlay["env"]["SAFE"], "yes");
        assert_eq!(result.overlay["env"]["LOCAL"], "ok");
        assert!(result.overlay["env"].get("CLAUDE_CONFIG_DIR").is_none());
        assert!(result.overlay["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(result.overlay.get("hooks").is_none());
        assert!(result.overlay.get("apiKeyHelper").is_none());
        assert_eq!(
            fs::read(profile.join("settings.json")).unwrap(),
            original_settings
        );
    }

    #[test]
    fn symlinks_assets_and_never_replaces_unmanaged_paths() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let profile = tmp.path().join("profile");
        let project = tmp.path().join("project");
        fs::create_dir_all(shared.join("skills/item")).unwrap();
        create_dirs(&profile).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(shared.join("skills/item/SKILL.md"), "trusted").unwrap();
        fs::create_dir_all(profile.join("agents")).unwrap();
        fs::write(profile.join("agents/local"), "keep").unwrap();
        let options = ShareOptions {
            settings: false,
            agents: true,
            skills: true,
            ..Default::default()
        };
        prepare(&profile, &shared, &project, &options).unwrap();
        assert!(
            fs::symlink_metadata(profile.join("skills/item"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(profile.join("agents/local")).unwrap(), b"keep");
        prepare(&profile, &shared, &project, &options).unwrap();
        assert_eq!(fs::read(profile.join("agents/local")).unwrap(), b"keep");
    }

    #[test]
    fn shares_user_owned_symlinks_to_dotfiles_and_a_common_skill_directory() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join(".claude");
        let profile = tmp.path().join("profile");
        let project = tmp.path().join("project");
        let skills = tmp.path().join(".agents/skills/fixture");
        let settings = tmp.path().join("dotfiles/settings.json");
        create_dirs(&shared.join("agents")).unwrap();
        create_dirs(&skills).unwrap();
        create_dirs(&project).unwrap();
        fs::write(skills.join("SKILL.md"), "fixture skill").unwrap();
        write_json(
            &settings,
            serde_json::json!({"language":"Japanese","env":{"ANTHROPIC_AUTH_TOKEN":"dummy"}}),
        );
        let agent = tmp.path().join("dotfiles/agent.md");
        fs::write(&agent, "fixture agent").unwrap();
        symlink(Path::new("../.agents/skills"), &shared.join("skills")).unwrap();
        symlink(
            Path::new("../../dotfiles/agent.md"),
            &shared.join("agents/agent.md"),
        )
        .unwrap();
        symlink(
            Path::new("../dotfiles/settings.json"),
            &shared.join("settings.json"),
        )
        .unwrap();
        let prepared = prepare(&profile, &shared, &project, &ShareOptions::default()).unwrap();
        assert_eq!(prepared.overlay["language"], "Japanese");
        assert!(prepared.overlay.get("env").is_none());
        assert!(prepared.warnings.is_empty());
        assert_eq!(
            fs::read_link(profile.join("skills/fixture")).unwrap(),
            fs::canonicalize(skills).unwrap()
        );
        assert_eq!(
            fs::read_link(profile.join("agents/agent.md")).unwrap(),
            fs::canonicalize(agent).unwrap()
        );
        assert_eq!(ephemeral_overlay(&shared).unwrap()["language"], "Japanese");
    }

    #[test]
    fn rejects_external_sources_with_unsafe_permissions_and_links_back_into_profile() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let outside = tmp.path().join("outside");
        let profile = tmp.path().join("profile");
        let project = tmp.path().join("project");
        create_dirs(&shared.join("agents")).unwrap();
        create_dirs(&outside).unwrap();
        create_dirs(&profile.join("private")).unwrap();
        create_dirs(&project).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o777)).unwrap();
        symlink(&outside, &shared.join("skills")).unwrap();
        let opts = ShareOptions::default();
        let err = prepare(&profile, &shared, &project, &opts).unwrap_err();
        assert!(matches!(err.kind(), SettingsError::UnsafePermissions));
        assert!(err.to_string().contains("skills"));
        assert!(!err.to_string().contains("outside"));
        fs::remove_file(shared.join("skills")).unwrap();
        symlink(&profile.join("private"), &shared.join("agents/reverse")).unwrap();
        let err = prepare(&profile, &shared, &project, &opts).unwrap_err();
        assert!(matches!(err.kind(), SettingsError::ProfileOverlap));
        assert!(err.to_string().contains("agents"));
        assert!(!profile.join("agents/reverse").exists());
        assert!(matches!(
            validate_overlay(&serde_json::json!({"env":{"ANTHROPIC_AUTH_TOKEN":"x"}})),
            Err(SettingsError::ReservedKey)
        ));
    }

    #[test]
    fn refuses_unmanaged_sessions_and_isolates_project_memory() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let profile = tmp.path().join("profile");
        let project = tmp.path().join("project");
        fs::create_dir_all(shared.join("sessions")).unwrap();
        fs::create_dir_all(shared.join("projects")).unwrap();
        fs::create_dir_all(&project).unwrap();
        create_dirs(&profile.join("sessions")).unwrap();
        fs::write(profile.join("sessions/local"), "keep").unwrap();
        let opts = ShareOptions {
            settings: false,
            skills: false,
            agents: false,
            hooks: false,
            memory: false,
            sessions: true,
        };
        assert!(matches!(
            prepare(&profile, &shared, &project, &opts)
                .unwrap_err()
                .kind(),
            SettingsError::InvalidSessions
        ));
        fs::remove_file(profile.join("sessions/local")).unwrap();
        fs::remove_dir(profile.join("sessions")).unwrap();
        let slug: String = fs::canonicalize(&project)
            .unwrap()
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        fs::create_dir_all(shared.join("projects").join(&slug).join("memory")).unwrap();
        let opts = ShareOptions {
            memory: true,
            sessions: false,
            ..opts
        };
        prepare(&profile, &shared, &project, &opts).unwrap();
        assert!(
            fs::symlink_metadata(profile.join("projects").join(&slug).join("memory"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            !profile
                .join("projects")
                .join(&slug)
                .join("sessions")
                .exists()
        );
    }

    #[test]
    fn skips_optional_cycles_and_missing_entries_without_reusing_stale_links() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let project = tmp.path().join("project");
        let profile = tmp.path().join("profile");
        create_dirs(&shared.join("skills/ok")).unwrap();
        create_dirs(&shared.join("skills/old")).unwrap();
        create_dirs(&project).unwrap();
        let opts = ShareOptions::default();
        assert!(matches!(
            prepare(&shared.join("child"), &shared, &project, &opts)
                .unwrap_err()
                .kind(),
            SettingsError::ProfileOverlap
        ));
        assert!(!shared.join("child").exists());
        prepare(&profile, &shared, &project, &opts).unwrap();
        fs::remove_dir(shared.join("skills/old")).unwrap();
        symlink(Path::new("missing"), &shared.join("skills/old")).unwrap();
        symlink(Path::new("cycle"), &shared.join("skills/cycle")).unwrap();
        symlink(Path::new("."), &shared.join("skills/back")).unwrap();
        symlink(Path::new("agents"), &shared.join("agents")).unwrap();
        let prepared = prepare(&profile, &shared, &project, &opts).unwrap();
        assert_eq!(prepared.warnings.len(), 4);
        for (group, reason) in [
            ("skills", "not found"),
            ("skills", "cyclic"),
            ("agents", "cyclic"),
        ] {
            assert!(
                prepared
                    .warnings
                    .iter()
                    .any(|warning| warning.item == group && warning.reason.contains(reason))
            );
        }
        assert!(profile.join("skills/ok").is_dir());
        for path in ["skills/old", "skills/cycle", "skills/back", "agents"] {
            assert!(!entry_present(&profile.join(path)).unwrap());
        }
    }

    #[test]
    fn external_support_does_not_enable_sessions_links_or_projects_sharing() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let project = tmp.path().join("project");
        let profile = tmp.path().join("profile");
        let outside = tmp.path().join("other-sessions");
        create_dirs(&shared.join("projects")).unwrap();
        create_dirs(&project).unwrap();
        create_dirs(&outside).unwrap();
        symlink(&outside, &shared.join("sessions")).unwrap();
        let options = ShareOptions {
            sessions: true,
            ..ShareOptions::default()
        };
        let error = prepare(&profile, &shared, &project, &options).unwrap_err();
        assert!(matches!(error.kind(), SettingsError::InvalidSessions));
        assert!(error.to_string().contains("sessions"));
        symlink(Path::new("projects"), &shared.join("skills")).unwrap();
        assert!(matches!(
            prepare(&profile, &shared, &project, &ShareOptions::default())
                .unwrap_err()
                .kind(),
            SettingsError::UnsafePath
        ));
        assert!(!entry_present(&profile.join("projects")).unwrap());
    }

    #[test]
    fn never_links_projects_or_replaces_a_link_changed_by_the_user() {
        let tmp = tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let project = tmp.path().join("project");
        let profile = tmp.path().join("profile");
        create_dirs(&shared.join("projects/work")).unwrap();
        fs::write(
            shared.join("projects/work/session.jsonl"),
            "fixture-conversation",
        )
        .unwrap();
        create_dirs(&shared.join("skills/item")).unwrap();
        create_dirs(&project).unwrap();
        let opts = ShareOptions::default();
        prepare(&profile, &shared, &project, &opts).unwrap();
        assert!(!profile.join("projects").exists());
        let custom = tmp.path().join("custom");
        create_dirs(&custom).unwrap();
        let item = profile.join("skills/item");
        fs::remove_file(&item).unwrap();
        symlink(&custom, &item).unwrap();
        let prepared = prepare(&profile, &shared, &project, &opts).unwrap();
        assert!(
            prepared
                .warnings
                .iter()
                .any(|warning| warning.item == "skills" && warning.reason.contains("unmanaged"))
        );
        assert_eq!(fs::read_link(&item).unwrap(), custom);
    }

    #[test]
    fn settings_reserved_keys_rejected() {
        let value = serde_json::json!({"apiKeyHelper":"x"});
        assert!(matches!(
            validate_overlay(&value),
            Err(SettingsError::ReservedKey)
        ));
        let env = serde_json::json!({"env":{"CLAUDE_CODE_USE_BEDROCK":"1"}});
        assert!(matches!(
            validate_overlay(&env),
            Err(SettingsError::ReservedKey)
        ));
    }
}
