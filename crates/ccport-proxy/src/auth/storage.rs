use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};

use crate::{
    CredentialBinding, CredentialProfileId, CredentialRevision, CredentialSource, CredentialStore,
    CredentialValue, OwnedBackend, StatePaths, StoreError, StoredCredential,
};

/// Create a store for the specified credential source.
pub(crate) fn make_store(
    paths: &StatePaths,
    binding: &CredentialBinding,
) -> Result<Arc<dyn CredentialStore>, StoreError> {
    match &binding.source {
        CredentialSource::Owned {
            backend: OwnedBackend::File,
        } => Ok(Arc::new(FileStore {
            dir: paths.state_dir.join("credentials"),
        })),
        CredentialSource::Owned {
            backend: OwnedBackend::Keychain,
        } => {
            #[cfg(target_os = "macos")]
            {
                Ok(Arc::new(KeychainStore {
                    lock_dir: paths.state_dir.join("credentials"),
                }))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = paths;
                Err(StoreError::Unavailable)
            }
        }
        CredentialSource::CodexCliReadOnly { auth_file } => Ok(Arc::new(CodexReadOnlyStore {
            auth_file: auth_file.clone(),
        })),
        CredentialSource::OpenCodeGlmReadOnly { auth_file } => {
            Ok(Arc::new(OpenCodeGlmReadOnlyStore {
                auth_file: auth_file.clone(),
            }))
        }
        // This implementation does not handle other providers' storage formats.
        _ => Err(StoreError::Unavailable),
    }
}

struct FileStore {
    dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct DiskCredential {
    revision: u64,
    kind: String,
    access: String,
    refresh: String,
    account_id: Option<String>,
    expires_at_secs: u64,
}

impl CredentialStore for FileStore {
    fn load(&self, key: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
        match fs::symlink_metadata(&self.dir) {
            Ok(metadata) if !is_private_dir(&metadata) => return Err(StoreError::PermissionDenied),
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(map_io(error)),
        }
        // Open the canonical file that is atomically replaced. Status checks must not create directories or locks.
        self.load_locked(key)
    }

    fn compare_and_swap(
        &self,
        key: &CredentialProfileId,
        expected: Option<CredentialRevision>,
        next: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError> {
        let _lock = self.lock()?;
        let current = self.load_locked(key)?;
        if current.as_ref().map(|item| item.revision.clone()) != expected {
            return Err(StoreError::Conflict);
        }
        let revision = CredentialRevision(expected.map_or(1, |value| value.0.saturating_add(1)));
        if let Some(value) = next {
            let disk = match value {
                CredentialValue::Codex {
                    access,
                    refresh,
                    account_id,
                    expires_at,
                } => DiskCredential {
                    revision: revision.0,
                    kind: "codex".into(),
                    access: access.expose_secret().to_owned(),
                    refresh: refresh.expose_secret().to_owned(),
                    account_id,
                    expires_at_secs: expires_at
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| StoreError::InvalidFormat)?
                        .as_secs(),
                },
                CredentialValue::Glm(key) if crate::auth::valid_glm_bearer(key.expose_secret()) => {
                    DiskCredential {
                        revision: revision.0,
                        kind: "glm".into(),
                        access: key.expose_secret().to_owned(),
                        refresh: String::new(),
                        account_id: None,
                        expires_at_secs: 0,
                    }
                }
                CredentialValue::Glm(_) => return Err(StoreError::InvalidFormat),
            };
            self.write_atomic(key, &disk)?;
        } else if self.path(key).exists() {
            fs::remove_file(self.path(key)).map_err(map_io)?;
            self.sync_dir()?;
        }
        Ok(revision)
    }
}

impl FileStore {
    fn path(&self, key: &CredentialProfileId) -> PathBuf {
        self.dir
            .join(format!("{}.json", sha256_hex(key.as_str().as_bytes())))
    }

    fn lock(&self) -> Result<FileLock, StoreError> {
        ensure_private_dir(&self.dir)?;
        let path = self.dir.join(".lock");
        let file = open_private(&path, true)?;
        lock_file(file)
    }

    fn load_locked(
        &self,
        key: &CredentialProfileId,
    ) -> Result<Option<StoredCredential>, StoreError> {
        let path = self.path(key);
        let file = match open_existing_private(&path) {
            Ok(file) => file,
            Err(StoreError::Unavailable) if !path.exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata().map_err(map_io)?;
        if metadata.len() > 1024 * 1024 || !is_private_file(&metadata) {
            return Err(StoreError::PermissionDenied);
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io)?;
        if bytes.len() > 1024 * 1024 {
            return Err(StoreError::InvalidFormat);
        }
        decode_disk(&bytes).map(Some)
    }

    fn write_atomic(
        &self,
        key: &CredentialProfileId,
        disk: &DiskCredential,
    ) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec(disk).map_err(|_| StoreError::InvalidFormat)?;
        let target = self.path(key);
        let temp = self.dir.join(format!(
            ".{}.{}.tmp",
            sha256_hex(key.as_str().as_bytes()),
            std::process::id()
        ));
        let mut file = open_exclusive_private(&temp)?;
        let result = (|| {
            file.write_all(&bytes).map_err(map_io)?;
            file.sync_all().map_err(map_io)?;
            fs::rename(&temp, &target).map_err(map_io)?;
            self.sync_dir()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn sync_dir(&self) -> Result<(), StoreError> {
        File::open(&self.dir)
            .and_then(|file| file.sync_all())
            .map_err(map_io)
    }
}

#[cfg(target_os = "macos")]
struct KeychainStore {
    lock_dir: PathBuf,
}

#[cfg(target_os = "macos")]
impl CredentialStore for KeychainStore {
    fn load(&self, key: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
        self.load_locked(key)
    }

    fn compare_and_swap(
        &self,
        key: &CredentialProfileId,
        expected: Option<CredentialRevision>,
        next: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError> {
        let file_lock = FileStore {
            dir: self.lock_dir.clone(),
        };
        let _lock = file_lock.lock()?;
        let current = self.load_locked(key)?;
        if current.as_ref().map(|item| item.revision.clone()) != expected {
            return Err(StoreError::Conflict);
        }
        let revision = CredentialRevision(expected.map_or(1, |value| value.0.saturating_add(1)));
        let record = match next {
            Some(CredentialValue::Codex {
                access,
                refresh,
                account_id,
                expires_at,
            }) => DiskCredential {
                revision: revision.0,
                kind: "codex".into(),
                access: access.expose_secret().to_owned(),
                refresh: refresh.expose_secret().to_owned(),
                account_id,
                expires_at_secs: expires_at
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| StoreError::InvalidFormat)?
                    .as_secs(),
            },
            Some(CredentialValue::Glm(key))
                if crate::auth::valid_glm_bearer(key.expose_secret()) =>
            {
                DiskCredential {
                    revision: revision.0,
                    kind: "glm".into(),
                    access: key.expose_secret().to_owned(),
                    refresh: String::new(),
                    account_id: None,
                    expires_at_secs: 0,
                }
            }
            Some(CredentialValue::Glm(_)) => return Err(StoreError::InvalidFormat),
            None => {
                let account = keychain_account(&self.lock_dir, key);
                match security_framework::passwords::delete_generic_password(
                    KEYCHAIN_SERVICE,
                    &account,
                ) {
                    Ok(()) => (),
                    // Deleting a missing entry counts as a successful compare-and-swap.
                    Err(error) if error.code() == -25300 => (),
                    Err(_) => return Err(StoreError::Unavailable),
                }
                return Ok(revision);
            }
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| StoreError::InvalidFormat)?;
        let account = keychain_account(&self.lock_dir, key);
        security_framework::passwords::set_generic_password(KEYCHAIN_SERVICE, &account, &bytes)
            .map_err(|_| StoreError::Unavailable)?;
        Ok(revision)
    }
}

#[cfg(target_os = "macos")]
impl KeychainStore {
    fn load_locked(
        &self,
        key: &CredentialProfileId,
    ) -> Result<Option<StoredCredential>, StoreError> {
        let account = keychain_account(&self.lock_dir, key);
        let bytes =
            match security_framework::passwords::get_generic_password(KEYCHAIN_SERVICE, &account) {
                Ok(value) => value,
                Err(error) if error.code() == -25300 => return Ok(None),
                Err(_) => return Err(StoreError::Unavailable),
            };
        decode_disk(&bytes).map(Some)
    }
}

#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "ccport-proxy.credentials.v1";

#[cfg(target_os = "macos")]
fn keychain_account(namespace: &Path, key: &CredentialProfileId) -> String {
    let mut identity = namespace.as_os_str().as_encoded_bytes().to_vec();
    identity.push(0);
    identity.extend_from_slice(key.as_str().as_bytes());
    sha256_hex(&identity)
}

fn decode_disk(bytes: &[u8]) -> Result<StoredCredential, StoreError> {
    let disk: DiskCredential =
        serde_json::from_slice(bytes).map_err(|_| StoreError::InvalidFormat)?;
    if disk.revision == 0 {
        return Err(StoreError::InvalidFormat);
    }
    match disk.kind.as_str() {
        "codex" => Ok(StoredCredential {
            revision: CredentialRevision(disk.revision),
            value: CredentialValue::Codex {
                access: SecretString::from(disk.access),
                refresh: SecretString::from(disk.refresh),
                account_id: disk.account_id,
                expires_at: UNIX_EPOCH
                    .checked_add(Duration::from_secs(disk.expires_at_secs))
                    .ok_or(StoreError::InvalidFormat)?,
            },
        }),
        "glm" if crate::auth::valid_glm_bearer(&disk.access) => Ok(StoredCredential {
            revision: CredentialRevision(disk.revision),
            value: CredentialValue::Glm(SecretString::from(disk.access)),
        }),
        _ => Err(StoreError::InvalidFormat),
    }
}

struct CodexReadOnlyStore {
    auth_file: PathBuf,
}

struct OpenCodeGlmReadOnlyStore {
    auth_file: PathBuf,
}

impl CredentialStore for CodexReadOnlyStore {
    fn load(&self, _: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
        let file = match open_existing_private_or_user_file(&self.auth_file) {
            Ok(file) => file,
            Err(StoreError::Unavailable)
                if fs::symlink_metadata(&self.auth_file)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata().map_err(map_io)?;
        if !is_private_file(&metadata) || metadata.len() > 1024 * 1024 {
            return Err(StoreError::InvalidFormat);
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io)?;
        if bytes.len() > 1024 * 1024 {
            return Err(StoreError::InvalidFormat);
        }
        parse_codex_auth(&bytes).map(Some)
    }

    fn compare_and_swap(
        &self,
        _: &CredentialProfileId,
        _: Option<CredentialRevision>,
        _: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError> {
        Err(StoreError::ReadOnly)
    }
}

impl CredentialStore for OpenCodeGlmReadOnlyStore {
    fn load(&self, _: &CredentialProfileId) -> Result<Option<StoredCredential>, StoreError> {
        let file = match open_existing_private_or_user_file(&self.auth_file) {
            Ok(file) => file,
            Err(StoreError::Unavailable)
                if fs::symlink_metadata(&self.auth_file)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata().map_err(map_io)?;
        if !is_private_file(&metadata) || metadata.len() > 1024 * 1024 {
            return Err(StoreError::InvalidFormat);
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io)?;
        if bytes.len() > 1024 * 1024 {
            return Err(StoreError::InvalidFormat);
        }
        parse_opencode_glm_auth(&bytes).map(Some)
    }

    fn compare_and_swap(
        &self,
        _: &CredentialProfileId,
        _: Option<CredentialRevision>,
        _: Option<CredentialValue>,
    ) -> Result<CredentialRevision, StoreError> {
        Err(StoreError::ReadOnly)
    }
}

fn parse_opencode_glm_auth(bytes: &[u8]) -> Result<StoredCredential, StoreError> {
    let entries: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| StoreError::InvalidFormat)?;
    let key = entries
        .get("zai-coding-plan")
        .and_then(|entry| entry.get("key"))
        .and_then(serde_json::Value::as_str)
        .filter(|key| crate::auth::valid_glm_bearer(key))
        .ok_or(StoreError::InvalidFormat)?;
    Ok(StoredCredential {
        revision: CredentialRevision(1),
        value: CredentialValue::Glm(SecretString::from(key.to_owned())),
    })
}

#[derive(Deserialize)]
struct CodexAuth {
    tokens: Option<CodexTokens>,
    access_token: Option<String>,
    account_id: Option<String>,
    expires_at: Option<u64>,
}

#[derive(Deserialize)]
struct CodexTokens {
    access_token: Option<String>,
    account_id: Option<String>,
    expires_at: Option<u64>,
}

fn parse_codex_auth(bytes: &[u8]) -> Result<StoredCredential, StoreError> {
    let auth: CodexAuth = serde_json::from_slice(bytes).map_err(|_| StoreError::InvalidFormat)?;
    let access = auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.access_token.as_ref())
        .or(auth.access_token.as_ref())
        .filter(|token| !token.is_empty())
        .ok_or(StoreError::InvalidFormat)?;
    let account_id = auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.account_id.clone())
        .or(auth.account_id);
    let expires = auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.expires_at)
        .or(auth.expires_at)
        .or_else(|| jwt_exp(access));
    let expires_at = expires
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        .ok_or(StoreError::InvalidFormat)?;
    Ok(StoredCredential {
        revision: CredentialRevision(1),
        value: CredentialValue::Codex {
            access: SecretString::from(access.clone()),
            // Do not retrieve, save, or use refresh tokens managed by the CLI.
            refresh: SecretString::from(String::new()),
            account_id,
            expires_at,
        },
    })
}

fn jwt_exp(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("exp")?.as_u64()
}

pub(crate) fn try_process_lock(dir: &Path, identity: &str) -> Result<Option<FileLock>, StoreError> {
    ensure_private_dir(dir)?;
    let path = dir.join(format!(".process-{}.lock", sha256_hex(identity.as_bytes())));
    let file = open_private(&path, true)?;
    lock_file_nonblocking(file)
}

pub(crate) struct FileLock(File);
impl Drop for FileLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&self.0), libc::LOCK_UN);
        }
    }
}

fn lock_file_nonblocking(file: File) -> Result<Option<FileLock>, StoreError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            Ok(Some(FileLock(file)))
        } else {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(StoreError::Unavailable)
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Err(StoreError::Unavailable)
    }
}

fn lock_file(file: File) -> Result<FileLock, StoreError> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(StoreError::Unavailable);
        }
    }
    Ok(FileLock(file))
}

fn ensure_private_dir(path: &Path) -> Result<(), StoreError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(map_io)?;
    if !is_private_dir(&fs::symlink_metadata(path).map_err(map_io)?) {
        return Err(StoreError::PermissionDenied);
    }
    Ok(())
}

fn is_private_dir(metadata: &fs::Metadata) -> bool {
    if !metadata.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // geteuid takes no arguments and returns the caller's UID.
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    true
}

fn open_private(path: &Path, create: bool) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(map_io)?;
    if !is_private_file(&file.metadata().map_err(map_io)?) {
        return Err(StoreError::PermissionDenied);
    }
    Ok(file)
}

fn open_existing_private(path: &Path) -> Result<File, StoreError> {
    open_existing_private_or_user_file(path)
}

fn open_existing_private_or_user_file(path: &Path) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path).map_err(map_io)
}

fn open_exclusive_private(path: &Path) -> Result<File, StoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(map_io)
}

fn is_private_file(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.is_file()
            && metadata.nlink() == 1
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

fn map_io(error: std::io::Error) -> StoreError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => StoreError::PermissionDenied,
        std::io::ErrorKind::NotFound => StoreError::Unavailable,
        _ => StoreError::Unavailable,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glm_file_credentials_support_cas_login_and_logout() {
        let temp = tempfile::tempdir().unwrap();
        let store = FileStore {
            dir: temp.path().join("credentials"),
        };
        let profile = CredentialProfileId::new("glm-test").unwrap();
        let next = CredentialValue::Glm(SecretString::from("api-key".to_owned()));
        let revision = store.compare_and_swap(&profile, None, Some(next)).unwrap();
        let stored = store.load(&profile).unwrap().unwrap();
        assert_eq!(stored.revision, revision);
        let CredentialValue::Glm(key) = stored.value else {
            panic!("GLM value expected");
        };
        assert_eq!(key.expose_secret(), "api-key");
        let next = CredentialValue::Glm(SecretString::from("next-key".to_owned()));
        let revision = store
            .compare_and_swap(&profile, Some(revision), Some(next))
            .unwrap();
        assert_eq!(revision, CredentialRevision(2));
        assert_eq!(
            store
                .compare_and_swap(&profile, Some(revision), None)
                .unwrap(),
            CredentialRevision(3)
        );
        assert!(store.load(&profile).unwrap().is_none());
    }

    #[test]
    fn opencode_reader_only_reads_the_exact_entry_without_modifying_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("auth.json");
        let before = br#"{"zai":{"key":"wrong"},"zai-coding-plan":{"key":"plan-key"}}"#;
        fs::write(&path, before).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let store = OpenCodeGlmReadOnlyStore {
            auth_file: path.clone(),
        };
        let stored = store
            .load(&CredentialProfileId::new("glm-profile").unwrap())
            .unwrap()
            .unwrap();
        let CredentialValue::Glm(key) = stored.value else {
            panic!("GLM value expected");
        };
        assert_eq!(key.expose_secret(), "plan-key");
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(matches!(
            store.compare_and_swap(
                &CredentialProfileId::new("glm-profile").unwrap(),
                Some(CredentialRevision(1)),
                None
            ),
            Err(StoreError::ReadOnly)
        ));
    }

    #[test]
    fn opencode_reader_rejects_invalid_or_missing_exact_entry() {
        for bytes in [
            br#"{"zai":{"key":"only-other-provider"}}"#.as_slice(),
            br#"{"zai-coding-plan":{"key":"bad key"}}"#.as_slice(),
        ] {
            assert!(matches!(
                parse_opencode_glm_auth(bytes),
                Err(StoreError::InvalidFormat)
            ));
        }
    }

    #[test]
    fn codex_parser_does_not_retain_refresh_secret() {
        let json = br#"{"tokens":{"access_token":"access-value","refresh_token":"must-not-be-read","account_id":"acct","expires_at":2000000000}}"#;
        let stored = parse_codex_auth(json).unwrap();
        let CredentialValue::Codex {
            access,
            refresh,
            account_id,
            expires_at,
        } = stored.value
        else {
            panic!("Codex value expected");
        };
        assert_eq!(access.expose_secret(), "access-value");
        assert!(refresh.expose_secret().is_empty());
        assert_eq!(account_id.as_deref(), Some("acct"));
        assert_eq!(
            expires_at.duration_since(UNIX_EPOCH).unwrap().as_secs(),
            2_000_000_000
        );
    }
}
