use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::{CredentialProfileId, OwnedBackend, ProxyError, StoreError, auth::SiwcCredential};

const MAX_FILE_SIZE: u64 = 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_RETRY: Duration = Duration::from_millis(20);
const SESSION_SERVICE: &str = "ccport-proxy.siwc.session.v1";

/// OAuth client registration bound to one observed account, if already verified.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Registration {
    pub client_id: String,
    pub sub_digest: Option<String>,
    /// Random enrollment identity, stable across refresh and ordinary logout.
    pub generation: String,
}

impl Registration {
    pub(crate) fn new(client_id: String, sub_digest: Option<String>) -> Self {
        Self {
            client_id,
            sub_digest,
            generation: uuid::Uuid::new_v4().to_string(),
        }
    }
}

/// Provider model metadata cached against a verified client and account digest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PersistedModels {
    pub client_id: String,
    pub sub_digest: String,
    pub registration_generation: String,
    pub models: Vec<CachedModel>,
    pub observed_at: SystemTime,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct CachedModel {
    pub slug: String,
    pub display_name: String,
}

#[derive(Serialize, Deserialize)]
struct DiskSession {
    client_id: String,
    sub_digest: String,
    issuer: String,
    access: String,
    refresh: Option<String>,
    expires_at: Timestamp,
    granted_scopes: Option<Vec<String>>,
    observed_at: Timestamp,
    revision: u64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Timestamp {
    seconds: u64,
    nanos: u32,
}

impl TryFrom<SystemTime> for Timestamp {
    type Error = StoreError;

    fn try_from(value: SystemTime) -> Result<Self, Self::Error> {
        let duration = value
            .duration_since(UNIX_EPOCH)
            .map_err(|_| StoreError::InvalidFormat)?;
        Ok(Self {
            seconds: duration.as_secs(),
            nanos: duration.subsec_nanos(),
        })
    }
}

impl TryFrom<Timestamp> for SystemTime {
    type Error = StoreError;

    fn try_from(value: Timestamp) -> Result<Self, Self::Error> {
        if value.nanos >= 1_000_000_000 {
            return Err(StoreError::InvalidFormat);
        }
        UNIX_EPOCH
            .checked_add(Duration::new(value.seconds, value.nanos))
            .ok_or(StoreError::InvalidFormat)
    }
}

#[derive(Serialize, Deserialize)]
struct DiskModels {
    client_id: String,
    sub_digest: String,
    registration_generation: String,
    models: Vec<CachedModel>,
    observed_at: Timestamp,
}

/// Isolated SIWC persistence. Construction is deliberately side-effect free.
pub(crate) struct SiwcStore {
    root: PathBuf,
    profile: CredentialProfileId,
    backend: OwnedBackend,
}

impl SiwcStore {
    pub(crate) fn new(
        state_dir: &Path,
        profile: &CredentialProfileId,
        backend: OwnedBackend,
    ) -> Self {
        Self {
            root: state_dir.join("siwc"),
            profile: profile.clone(),
            backend,
        }
    }

    fn profile_key(&self) -> &str {
        self.profile.as_str()
    }

    fn registration_path(&self) -> PathBuf {
        self.root
            .join("registrations")
            .join(format!("{}.json", self.profile_key()))
    }

    fn session_path(&self) -> PathBuf {
        self.root
            .join("sessions")
            .join(format!("{}.json", self.profile_key()))
    }

    fn models_path(&self) -> PathBuf {
        self.root
            .join("models")
            .join(format!("{}.json", self.profile_key()))
    }

    /// Acquire the cross-process lock without blocking an async executor thread.
    pub(crate) async fn lock(&self) -> Result<ProcessLock, ProxyError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || acquire_lock(root))
            .await
            .map_err(|_| store_error(StoreError::Unavailable))?
            .map_err(store_error)
    }

    /// Return the persistent host UUID shared by every SIWC profile in this state directory.
    pub(crate) async fn host_id(&self) -> Result<String, ProxyError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = acquire_lock(root.clone())?;
            host_id_sync(&root)
        })
        .await
        .map_err(|_| store_error(StoreError::Unavailable))?
        .map_err(store_error)
    }

    pub(crate) async fn registration(&self) -> Result<Option<Registration>, ProxyError> {
        let path = self.registration_path();
        tokio::task::spawn_blocking(move || read_json(&path))
            .await
            .map_err(|_| store_error(StoreError::Unavailable))?
            .map_err(store_error)
    }

    /// Save or forget the local registration. `None` removes it atomically under the lock.
    pub(crate) async fn save_registration(
        &self,
        lock: &ProcessLock,
        value: Option<Registration>,
    ) -> Result<(), ProxyError> {
        self.validate_lock(lock)?;
        let guard = lock.file.clone();
        let path = self.registration_path();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            save_json(&path, value.as_ref())
        })
        .await
        .map_err(|_| store_error(StoreError::Unavailable))?
        .map_err(store_error)
    }

    fn validate_lock(&self, lock: &ProcessLock) -> Result<(), ProxyError> {
        if lock.root == self.root {
            Ok(())
        } else {
            Err(store_error(StoreError::Unavailable))
        }
    }

    pub(crate) async fn session(&self) -> Result<Option<SiwcCredential>, ProxyError> {
        match self.backend {
            OwnedBackend::File => {
                let path = self.session_path();
                tokio::task::spawn_blocking(move || read_json::<DiskSession>(&path))
                    .await
                    .map_err(|_| store_error(StoreError::Unavailable))?
                    .map_err(store_error)?
                    .map(decode_session)
                    .transpose()
                    .map_err(store_error)
            }
            OwnedBackend::Keychain => {
                #[cfg(target_os = "macos")]
                {
                    let root = self.root.clone();
                    let profile = self.profile.clone();
                    tokio::task::spawn_blocking(move || keychain_read(&root, &profile))
                        .await
                        .map_err(|_| store_error(StoreError::Unavailable))?
                        .map_err(store_error)?
                        .map(decode_session)
                        .transpose()
                        .map_err(store_error)
                }
                #[cfg(not(target_os = "macos"))]
                Err(store_error(StoreError::Unavailable))
            }
        }
    }

    /// Compare-and-swap by revision; absence is revision `None`. CAS is checked under flock.
    pub(crate) async fn save_session(
        &self,
        lock: &ProcessLock,
        expected: Option<u64>,
        next: Option<SiwcCredential>,
    ) -> Result<(), ProxyError> {
        self.validate_lock(lock)?;
        let guard = lock.file.clone();
        #[cfg(target_os = "macos")]
        let root = self.root.clone();
        #[cfg(target_os = "macos")]
        let profile = self.profile.clone();
        let backend = self.backend;
        let path = self.session_path();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let current = match backend {
                OwnedBackend::File => read_json::<DiskSession>(&path)?,
                OwnedBackend::Keychain => {
                    #[cfg(target_os = "macos")]
                    {
                        keychain_read(&root, &profile)?
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        return Err(StoreError::Unavailable);
                    }
                }
            };
            if current.as_ref().map(|item| item.revision) != expected {
                return Err(StoreError::Conflict);
            }
            match next {
                Some(credential) => {
                    if expected.is_some_and(|revision| revision == u64::MAX)
                        || credential.revision != expected.map_or(1, |revision| revision + 1)
                    {
                        return Err(StoreError::Conflict);
                    }
                    let disk = encode_session(&credential)?;
                    match backend {
                        OwnedBackend::File => save_json(&path, Some(&disk)),
                        OwnedBackend::Keychain => {
                            #[cfg(target_os = "macos")]
                            {
                                keychain_write(&root, &profile, Some(&disk))
                            }
                            #[cfg(not(target_os = "macos"))]
                            {
                                Err(StoreError::Unavailable)
                            }
                        }
                    }
                }
                None => match backend {
                    OwnedBackend::File => remove_file(&path),
                    OwnedBackend::Keychain => {
                        #[cfg(target_os = "macos")]
                        {
                            keychain_write(&root, &profile, None)
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            Err(StoreError::Unavailable)
                        }
                    }
                },
            }
        })
        .await
        .map_err(|_| store_error(StoreError::Unavailable))?
        .map_err(store_error)
    }

    pub(crate) async fn models(&self) -> Result<Option<PersistedModels>, ProxyError> {
        let path = self.models_path();
        tokio::task::spawn_blocking(move || read_json::<DiskModels>(&path))
            .await
            .map_err(|_| store_error(StoreError::Unavailable))?
            .map_err(store_error)?
            .map(|disk| {
                Ok(PersistedModels {
                    client_id: disk.client_id,
                    sub_digest: disk.sub_digest,
                    registration_generation: disk.registration_generation,
                    models: disk.models,
                    observed_at: disk.observed_at.try_into()?,
                })
            })
            .transpose()
            .map_err(store_error)
    }

    /// Store the cache under the profile lock; `None` invalidates it.
    pub(crate) async fn save_models(
        &self,
        lock: &ProcessLock,
        value: Option<PersistedModels>,
    ) -> Result<(), ProxyError> {
        self.validate_lock(lock)?;
        let guard = lock.file.clone();
        let path = self.models_path();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let disk = value
                .map(|item| {
                    Ok(DiskModels {
                        client_id: item.client_id,
                        sub_digest: item.sub_digest,
                        registration_generation: item.registration_generation,
                        models: item.models,
                        observed_at: item.observed_at.try_into()?,
                    })
                })
                .transpose()?;
            save_json(&path, disk.as_ref())
        })
        .await
        .map_err(|_| store_error(StoreError::Unavailable))?
        .map_err(store_error)
    }
}

/// Holds the process-wide flock until dropped.
pub(crate) struct ProcessLock {
    root: PathBuf,
    file: Arc<File>,
}

fn acquire_lock(root: PathBuf) -> Result<ProcessLock, StoreError> {
    ensure_private_dir(&root)?;
    let path = root.join(".lock");
    let file = open_private(&path, true)?;
    let started = std::time::Instant::now();
    loop {
        // flock is advisory and process-scoped; LOCK_NB lets us enforce a bounded wait.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(ProcessLock {
                root,
                file: Arc::new(file),
            });
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock
            && error.raw_os_error() != Some(libc::EAGAIN)
            && error.raw_os_error() != Some(libc::EINTR)
        {
            return Err(map_io(error));
        }
        if started.elapsed() >= LOCK_TIMEOUT {
            return Err(StoreError::Unavailable);
        }
        std::thread::sleep(LOCK_RETRY);
    }
}

fn host_id_sync(root: &Path) -> Result<String, StoreError> {
    let path = root.join("host.json");
    if let Some(existing) = read_json::<HostId>(&path)? {
        if existing
            .host_id
            .strip_prefix("urn:uuid:")
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .is_some_and(|id| id.get_version_num() == 4)
        {
            return Ok(existing.host_id);
        }
        return Err(StoreError::InvalidFormat);
    }
    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    save_json(
        &path,
        Some(&HostId {
            host_id: id.clone(),
        }),
    )?;
    Ok(id)
}

#[derive(Serialize, Deserialize)]
struct HostId {
    host_id: String,
}

fn encode_session(value: &SiwcCredential) -> Result<DiskSession, StoreError> {
    if value.revision == 0
        || value.client_id.is_empty()
        || value.sub_digest.is_empty()
        || value.issuer.is_empty()
    {
        return Err(StoreError::InvalidFormat);
    }
    Ok(DiskSession {
        client_id: value.client_id.clone(),
        sub_digest: value.sub_digest.clone(),
        issuer: value.issuer.clone(),
        access: value.access.expose_secret().to_owned(),
        refresh: value
            .refresh
            .as_ref()
            .map(|token| token.expose_secret().to_owned()),
        expires_at: value.expires_at.try_into()?,
        granted_scopes: value
            .granted_scopes
            .as_ref()
            .map(|scopes| scopes.iter().cloned().collect()),
        observed_at: value.observed_at.try_into()?,
        revision: value.revision,
    })
}

fn decode_session(value: DiskSession) -> Result<SiwcCredential, StoreError> {
    if value.revision == 0
        || value.client_id.is_empty()
        || value.sub_digest.is_empty()
        || value.issuer.is_empty()
    {
        return Err(StoreError::InvalidFormat);
    }
    Ok(SiwcCredential {
        client_id: value.client_id,
        sub_digest: value.sub_digest,
        issuer: value.issuer,
        access: SecretString::from(value.access),
        refresh: value.refresh.map(SecretString::from),
        expires_at: value.expires_at.try_into()?,
        granted_scopes: value
            .granted_scopes
            .map(|scopes| scopes.into_iter().collect()),
        observed_at: value.observed_at.try_into()?,
        revision: value.revision,
    })
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, StoreError> {
    let parent = path.parent().ok_or(StoreError::Unavailable)?;
    if let Some(root) = parent
        .parent()
        .filter(|root| root.file_name().is_some_and(|name| name == "siwc"))
        && !private_dir_exists(root)?
    {
        return Ok(None);
    }
    if !private_dir_exists(parent)? {
        return Ok(None);
    }
    let file = match open_existing_private(path) {
        Ok(file) => file,
        Err(StoreError::Unavailable) if !path_exists_without_following(path)? => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata().map_err(map_io)?;
    if !is_private_file(&metadata) || metadata.len() > MAX_FILE_SIZE {
        return Err(StoreError::PermissionDenied);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_FILE_SIZE + 1)
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if bytes.len() as u64 > MAX_FILE_SIZE {
        return Err(StoreError::InvalidFormat);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| StoreError::InvalidFormat)
}

fn save_json<T: Serialize>(path: &Path, value: Option<&T>) -> Result<(), StoreError> {
    let parent = path.parent().ok_or(StoreError::Unavailable)?;
    ensure_private_dir(parent)?;
    let Some(value) = value else {
        return remove_file(path);
    };
    if let Ok(metadata) = fs::symlink_metadata(path)
        && !is_private_file(&metadata)
    {
        return Err(StoreError::PermissionDenied);
    }
    let bytes = serde_json::to_vec(value).map_err(|_| StoreError::InvalidFormat)?;
    if bytes.len() as u64 > MAX_FILE_SIZE {
        return Err(StoreError::InvalidFormat);
    }
    let name = path
        .file_name()
        .ok_or(StoreError::Unavailable)?
        .to_string_lossy();
    let temp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut file = open_exclusive_private(&temp)?;
    let result = (|| {
        file.write_all(&bytes).map_err(map_io)?;
        file.sync_all().map_err(map_io)?;
        fs::rename(&temp, path).map_err(map_io)?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(map_io)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn remove_file(path: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !is_private_file(&metadata) {
                return Err(StoreError::PermissionDenied);
            }
            fs::remove_file(path).map_err(map_io)?;
            File::open(path.parent().ok_or(StoreError::Unavailable)?)
                .and_then(|dir| dir.sync_all())
                .map_err(map_io)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(map_io(error)),
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || metadata.file_type().is_symlink() || !is_private_dir(&metadata)
            {
                return Err(StoreError::PermissionDenied);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent()
                && parent != path
            {
                if path.file_name().is_some_and(|name| name == "siwc") {
                    // Apply SIWC's private-mode requirements only inside this store, not to XDG ancestors.
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)
                        .map_err(map_io)?;
                    let metadata = fs::symlink_metadata(parent).map_err(map_io)?;
                    if !metadata.is_dir()
                        || metadata.uid() != unsafe { libc::geteuid() }
                        || !parent_dir_mode_safe(&metadata)
                    {
                        return Err(StoreError::PermissionDenied);
                    }
                } else {
                    ensure_private_dir(parent)?;
                }
            }
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => (),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(map_io(err)),
            }
            if !private_dir_exists(path)? {
                return Err(StoreError::Unavailable);
            }
        }
        Err(error) => return Err(map_io(error)),
    }
    Ok(())
}

fn parent_dir_mode_safe(metadata: &fs::Metadata) -> bool {
    let mode = metadata.permissions().mode();
    if mode & 0o022 == 0 {
        return true;
    }
    if mode & 0o002 != 0 {
        return false;
    }
    use std::sync::OnceLock;
    static UPG: OnceLock<Option<u32>> = OnceLock::new();
    let upg = *UPG.get_or_init(|| {
        // SAFETY: geteuid and getegid take no inputs and do not mutate shared state.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let passwd = fs::read_to_string("/etc/passwd").ok()?;
        let group = fs::read_to_string("/etc/group").ok()?;
        let mut user_name: Option<&str> = None;
        for line in passwd.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(_), Some(uid_s), Some(gid_s)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let (Ok(u), Ok(g)) = (uid_s.parse::<u32>(), gid_s.parse::<u32>()) else {
                continue;
            };
            if u == uid {
                if user_name.is_some() || name.is_empty() || g != gid {
                    return None;
                }
                user_name = Some(name);
            } else if g == gid {
                return None;
            }
        }
        let user_name = user_name?;
        let mut matched = false;
        for line in group.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(_), Some(gid_s), Some(members)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(g) = gid_s.parse::<u32>() else {
                continue;
            };
            if g != gid {
                continue;
            }
            if matched || name != user_name {
                return None;
            }
            let members = members.trim();
            if !members.is_empty() && members.split(',').any(|m| m != user_name) {
                return None;
            }
            matched = true;
        }
        matched.then_some(gid)
    });
    upg.is_some_and(|g| metadata.gid() == g)
}

fn private_dir_exists(path: &Path) -> Result<bool, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && is_private_dir(&metadata) => Ok(true),
        Ok(_) => Err(StoreError::PermissionDenied),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(map_io(err)),
    }
}

fn open_private(path: &Path, create: bool) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    if create {
        options.create(true).mode(0o600);
    }
    let file = options.open(path).map_err(map_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    if !is_private_file(&metadata) {
        return Err(StoreError::PermissionDenied);
    }
    Ok(file)
}

fn open_existing_private(path: &Path) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    let file = options.open(path).map_err(map_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    if !is_private_file(&metadata) {
        return Err(StoreError::PermissionDenied);
    }
    Ok(file)
}

fn open_exclusive_private(path: &Path) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    options.open(path).map_err(map_io)
}

fn path_exists_without_following(path: &Path) -> Result<bool, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(map_io(error)),
    }
}

fn is_private_dir(metadata: &fs::Metadata) -> bool {
    metadata.uid() == unsafe { libc::geteuid() } && metadata.permissions().mode() & 0o777 == 0o700
}

fn is_private_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.permissions().mode() & 0o777 == 0o600
        && metadata.nlink() == 1
}

fn map_io(error: std::io::Error) -> StoreError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => StoreError::PermissionDenied,
        std::io::ErrorKind::NotFound => StoreError::Unavailable,
        _ => StoreError::Unavailable,
    }
}

fn store_error(error: StoreError) -> ProxyError {
    ProxyError::CredentialStoreFailure(error)
}

#[cfg(target_os = "macos")]
fn keychain_account(root: &Path, profile: &CredentialProfileId) -> String {
    use sha2::{Digest, Sha256};
    let mut bytes = root.as_os_str().as_encoded_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(profile.as_str().as_bytes());
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(target_os = "macos")]
fn keychain_read(
    root: &Path,
    profile: &CredentialProfileId,
) -> Result<Option<DiskSession>, StoreError> {
    let account = keychain_account(root, profile);
    match security_framework::passwords::get_generic_password(SESSION_SERVICE, &account) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| StoreError::InvalidFormat),
        Err(error) if error.code() == -25300 => Ok(None),
        Err(_) => Err(StoreError::Unavailable),
    }
}

#[cfg(target_os = "macos")]
fn keychain_write(
    root: &Path,
    profile: &CredentialProfileId,
    value: Option<&DiskSession>,
) -> Result<(), StoreError> {
    let account = keychain_account(root, profile);
    match value {
        Some(value) => {
            let bytes = serde_json::to_vec(value).map_err(|_| StoreError::InvalidFormat)?;
            security_framework::passwords::set_generic_password(SESSION_SERVICE, &account, &bytes)
                .map_err(|_| StoreError::Unavailable)
        }
        None => {
            match security_framework::passwords::delete_generic_password(SESSION_SERVICE, &account)
            {
                Ok(()) => Ok(()),
                Err(error) if error.code() == -25300 => Ok(()),
                Err(_) => Err(StoreError::Unavailable),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "ccport-siwc-store-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn profile(name: &str) -> CredentialProfileId {
        CredentialProfileId::new(name).unwrap()
    }

    #[tokio::test]
    async fn constructor_is_side_effect_free_and_host_id_is_shared() {
        let dir = TempDir::new();
        let first = SiwcStore::new(&dir.0, &profile("one"), OwnedBackend::File);
        let second = SiwcStore::new(&dir.0, &profile("two"), OwnedBackend::File);
        assert!(!dir.0.join("siwc").exists());
        let a = first.host_id().await.unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(a.strip_prefix("urn:uuid:").unwrap())
                .unwrap()
                .get_version_num(),
            4
        );
        assert_eq!(second.host_id().await.unwrap(), a);
    }

    #[tokio::test]
    async fn state_parent_can_be_readable_but_siwc_directories_are_private() {
        let dir = TempDir::new();
        let state = dir.0.join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        let store = SiwcStore::new(&state, &profile("fixture"), OwnedBackend::File);
        assert!(store.session().await.unwrap().is_none());
        assert!(!state.join("siwc").exists());
        assert!(store.host_id().await.unwrap().starts_with("urn:uuid:"));
        assert_eq!(
            fs::metadata(state.join("siwc")).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(state.join("siwc/host.json")).unwrap().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn registration_and_models_are_profile_scoped_and_removable() {
        let dir = TempDir::new();
        let one = SiwcStore::new(&dir.0, &profile("one"), OwnedBackend::File);
        let two = SiwcStore::new(&dir.0, &profile("two"), OwnedBackend::File);
        let lock = one.lock().await.unwrap();
        let registration = Registration {
            client_id: "client".into(),
            sub_digest: None,
            generation: "enrollment-1".into(),
        };
        one.save_registration(&lock, Some(registration.clone()))
            .await
            .unwrap();
        assert_eq!(one.registration().await.unwrap(), Some(registration));
        assert_eq!(two.registration().await.unwrap(), None);
        let models = PersistedModels {
            client_id: "client".into(),
            sub_digest: "digest".into(),
            registration_generation: "enrollment-1".into(),
            models: vec![CachedModel {
                slug: "gpt-test".into(),
                display_name: "Test".into(),
            }],
            observed_at: UNIX_EPOCH + Duration::from_secs(123),
        };
        one.save_models(&lock, Some(models.clone())).await.unwrap();
        assert_eq!(one.models().await.unwrap(), Some(models));
        one.save_models(&lock, None).await.unwrap();
        assert_eq!(one.models().await.unwrap(), None);
        one.save_registration(&lock, None).await.unwrap();
        assert_eq!(one.registration().await.unwrap(), None);
    }

    #[tokio::test]
    async fn file_session_cas_preserves_secrets_and_rejects_stale_revision() {
        let dir = TempDir::new();
        let store = SiwcStore::new(&dir.0, &profile("session"), OwnedBackend::File);
        let lock = store.lock().await.unwrap();
        let credential = SiwcCredential {
            client_id: "client".into(),
            sub_digest: "digest".into(),
            issuer: "https://auth.openai.com".into(),
            access: SecretString::from("access-private"),
            refresh: Some(SecretString::from("refresh-private")),
            expires_at: UNIX_EPOCH + Duration::from_secs(500),
            granted_scopes: Some(BTreeSet::from(["resource.invoke".to_owned()])),
            observed_at: UNIX_EPOCH + Duration::from_secs(200),
            revision: 1,
        };
        store
            .save_session(&lock, None, Some(credential.clone()))
            .await
            .unwrap();
        assert_eq!(store.session().await.unwrap().unwrap().revision, 1);
        let disk = fs::read_to_string(store.session_path()).unwrap();
        assert!(disk.contains("access-private"));
        assert_eq!(
            store
                .save_session(&lock, None, None)
                .await
                .unwrap_err()
                .kind(),
            crate::ProxyErrorKind::CredentialStoreFailure
        );
        assert_eq!(
            store
                .session()
                .await
                .unwrap()
                .unwrap()
                .access
                .expose_secret(),
            "access-private"
        );
        store.save_session(&lock, Some(1), None).await.unwrap();
        assert!(store.session().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn symlink_and_hard_link_state_is_rejected() {
        let dir = TempDir::new();
        let store = SiwcStore::new(&dir.0, &profile("unsafe"), OwnedBackend::File);
        let lock = store.lock().await.unwrap();
        store
            .save_registration(
                &lock,
                Some(Registration {
                    client_id: "client".into(),
                    sub_digest: None,
                    generation: "enrollment-1".into(),
                }),
            )
            .await
            .unwrap();
        let path = store.registration_path();
        let actual = dir.0.join("outside");
        fs::write(&actual, b"{}").unwrap();
        fs::set_permissions(&actual, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&actual, &path).unwrap();
        assert!(store.registration().await.is_err());
        fs::remove_file(path).unwrap();
        fs::hard_link(&actual, store.registration_path()).unwrap();
        assert!(store.registration().await.is_err());
    }
}
