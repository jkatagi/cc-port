use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use ccport_proxy::IngressKey;
use serde_json::Value;

use super::settings;
use crate::diagnostic::{CliError, Result};

pub(crate) struct SessionFiles {
    directory: PathBuf,
}

impl SessionFiles {
    pub(crate) fn new() -> Result<Self> {
        let parent = fs::canonicalize(std::env::temp_dir()).map_err(|_| io_error())?;
        Self::within(&parent)
    }

    fn within(parent: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            // This nonce names the file; it is not used for ingress authentication.
            let nonce = IngressKey::generate()?;
            let directory = parent.join(format!("ccport-session-{}", nonce.expose_secret()));
            let mut builder = fs::DirBuilder::new();
            builder
                .mode(0o700)
                .create(&directory)
                .map_err(|_| io_error())?;
            Ok(Self { directory })
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
            Err(io_error())
        }
    }

    pub(crate) fn settings(&self, overlay: &Value) -> Result<PathBuf> {
        let data = serde_json::to_vec(overlay).map_err(|_| io_error())?;
        self.write("settings.json", &data)
    }

    pub(crate) fn append_prompt(&self, user: Option<String>, hint: &str) -> Result<PathBuf> {
        let combined = match user {
            Some(user) => format!("{user}\n\n{hint}\n"),
            None => format!("{hint}\n"),
        };
        self.write("append-prompt.txt", combined.as_bytes())
    }

    fn write(&self, name: &str, data: &[u8]) -> Result<PathBuf> {
        let file = self.directory.join(name);
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&file)
            .and_then(|mut output| output.write_all(data))
            .map_err(|_| io_error())?;
        Ok(file)
    }
}

impl Drop for SessionFiles {
    fn drop(&mut self) {
        // Remove only the directory this process created exclusively.
        let _ = fs::remove_dir_all(&self.directory);
    }
}

pub(crate) fn overlay(
    mut base: Value,
    explicit: Option<Value>,
    child_env: &mut BTreeMap<OsString, OsString>,
    delegated: bool,
) -> Result<Value> {
    let original = base.clone();
    if let Some(explicit) = explicit {
        settings::merge_values(&mut base, explicit);
    }
    preserve_restrictions(&mut base, &original)?;
    let root = base.as_object_mut().ok_or_else(invalid_settings)?;
    if delegated {
        // Discard unused integrations before checking for embedded credentials.
        // The launcher may still add its own delegation policy hooks afterward.
        root.remove("mcpServers");
        root.remove("hooks");
    }
    // Leave the source settings intact and let the launch plan select the effective model.
    root.remove("model");
    if let Some(raw) = root.remove("env") {
        let entries = raw.as_object().ok_or_else(invalid_settings)?;
        for (key, value) in entries {
            let uppercase = key.to_ascii_uppercase();
            if settings::reserved_env(&uppercase) {
                continue;
            }
            if key.is_empty()
                || key.contains(['=', '\0'])
                || matches!(
                    uppercase.as_str(),
                    "HOME"
                        | "USERPROFILE"
                        | "XDG_CONFIG_HOME"
                        | "XDG_STATE_HOME"
                        | "XDG_DATA_HOME"
                        | "XDG_CACHE_HOME"
                        | "LD_PRELOAD"
                        | "LD_LIBRARY_PATH"
                )
                || uppercase.starts_with("DYLD_")
            {
                return Err(invalid_settings());
            }
            let text = match value {
                Value::String(s) if !s.contains('\0') => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return Err(invalid_settings()),
            };
            child_env.insert(key.into(), text.into());
        }
    }
    // Do not copy settings that may contain embedded credentials into the temporary file.
    if contains_embedded_credentials(&base) {
        return Err(invalid_settings());
    }
    Ok(base)
}

fn preserve_restrictions(base: &mut Value, original: &Value) -> Result<()> {
    let Some(permissions) = base.get_mut("permissions") else {
        return Ok(());
    };
    let permissions = permissions.as_object_mut().ok_or_else(invalid_settings)?;
    if permissions.get("defaultMode").and_then(Value::as_str) == Some("bypassPermissions") {
        return Err(invalid_settings());
    }
    for key in ["deny", "ask"] {
        if let Some(previous) = original.get("permissions").and_then(|value| value.get(key)) {
            let previous = previous.as_array().ok_or_else(invalid_settings)?;
            let retained = permissions
                .entry(key)
                .or_insert_with(|| Value::Array(vec![]));
            let retained = retained.as_array_mut().ok_or_else(invalid_settings)?;
            for rule in previous {
                if !retained.contains(rule) {
                    retained.push(rule.clone());
                }
            }
        }
    }
    Ok(())
}

fn contains_embedded_credentials(value: &Value) -> bool {
    match value {
        Value::Object(object) => object.iter().any(|(key, value)| {
            let key = key.to_ascii_lowercase().replace(['-', '_'], "");
            matches!(
                key.as_str(),
                "authorization"
                    | "proxyauthorization"
                    | "apikey"
                    | "xapikey"
                    | "token"
                    | "accesstoken"
                    | "refreshtoken"
                    | "clientsecret"
                    | "password"
                    | "credentials"
                    | "cookie"
                    | "headers"
                    | "env"
            ) || contains_embedded_credentials(value)
        }),
        Value::Array(values) => values.iter().any(contains_embedded_credentials),
        _ => false,
    }
}

fn invalid_settings() -> CliError {
    CliError::invalid(
        "unsafe_launch_settings",
        "Launch settings contain unsafe values or embedded credentials; their contents were not printed",
    )
}

fn io_error() -> CliError {
    CliError::failure(
        "session_files_error",
        "Could not create temporary launch settings",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn temp_files_are_private_and_cleaned_on_drop() {
        let parent = tempfile::tempdir().unwrap();
        let files = SessionFiles::within(parent.path()).unwrap();
        let output = files.settings(&json!({"theme":"dark"})).unwrap();
        let append = files
            .append_prompt(Some("user guidance".into()), "GLM guidance")
            .unwrap();
        assert_eq!(
            fs::metadata(&files.directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for file in [&output, &append] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::read_to_string(append).unwrap(),
            "user guidance\n\nGLM guidance\n"
        );
        drop(files);
        assert!(!output.exists());
    }

    #[test]
    fn overlay_keeps_env_out_of_disk_and_preserves_denies() {
        let mut env = BTreeMap::new();
        let overlay_value = overlay(json!({"env":{"DISPLAY_SETTING":"hello","ANTHROPIC_API_KEY":"dummy"},"permissions":{"deny":["Read"]}}), Some(json!({"permissions":{"deny":["Bash"]}})), &mut env, false).unwrap();
        assert!(overlay_value.get("env").is_none());
        assert_eq!(
            overlay_value["permissions"]["deny"],
            json!(["Bash", "Read"])
        );
        assert_eq!(
            env,
            BTreeMap::from([(OsString::from("DISPLAY_SETTING"), OsString::from("hello"))])
        );
        assert!(
            overlay(
                json!({"mcpServers":{"x":{"headers":{"Authorization":"dummy"}}}}),
                None,
                &mut env,
                false,
            )
            .is_err()
        );
    }
}
