use std::{
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::{Component, Path, PathBuf},
};

use ccport_proxy::IngressKey;
use serde_json::json;

use super::App;
use crate::{
    config,
    diagnostic::{CliError, Output, Response, Result},
    dispatch::SkillScope,
    launch::settings,
    profile,
};

struct BundledSkill {
    name: &'static str,
    body: &'static str,
}

const BUNDLE: &[BundledSkill] = &[BundledSkill {
    name: "ccport-agents",
    body: include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../skills/ccport-agents/SKILL.md"
    )),
}];

impl BundledSkill {
    fn description(&self) -> &'static str {
        self.body
            .lines()
            .skip(1)
            .take_while(|line| *line != "---")
            .find_map(|line| line.strip_prefix("description:"))
            .map(str::trim)
            .expect("bundled skill must have a one-line description")
    }
}

fn find(name: &str) -> Result<&'static BundledSkill> {
    BUNDLE
        .iter()
        .find(|skill| skill.name == name)
        .ok_or_else(|| {
            CliError::invalid(
                "unknown_skill",
                "Unknown bundled skill. Run ccport skills list to see what is available",
            )
        })
}

pub(crate) fn list(as_json: bool) -> Response {
    let mut text = String::new();
    let items: Vec<_> = BUNDLE
        .iter()
        .map(|skill| {
            let description = skill.description();
            let _ = writeln!(text, "{}\t{description}", skill.name);
            json!({"name": skill.name, "description": description})
        })
        .collect();
    Response::display(
        as_json,
        json!({"schema_version": 1, "skills": items}),
        text,
        0,
    )
}

pub(crate) fn show(name: &str) -> Result<Response> {
    Ok(Response {
        output: Output::Text(find(name)?.body.to_owned()),
        exit: 0,
    })
}

pub(crate) fn install(
    app: &App<'_>,
    name: &str,
    scope: SkillScope,
    profile_name: Option<&str>,
    force: bool,
) -> Result<Response> {
    let skill = find(name)?;
    if scope != SkillScope::Profile && profile_name.is_some() {
        return Err(CliError::invalid(
            "skill_scope_profile_conflict",
            "Use --profile only with --scope profile",
        ));
    }
    let (base, label) = match scope {
        SkillScope::Project => (
            ensure_dir(&app.paths.cwd, false)
                .and_then(|dir| ensure_dir(&dir.join(".claude"), false))?,
            "project",
        ),
        SkillScope::User => (ensure_dir(&app.paths.shared_root, true)?, "user"),
        SkillScope::Profile => {
            let loaded = config::load(app.config_file())?;
            let name = profile::select(&loaded.config, app.env, profile_name)?.0;
            let paths = app.paths.with_config(app.env, &loaded.config);
            let root = ensure_dir(&paths.claude_root, false)?;
            let parent = ensure_dir(&root.join("profiles"), false)?;
            (ensure_dir(&parent.join(name), false)?, "profile")
        }
    };
    let skills = ensure_dir(&base.join("skills"), scope == SkillScope::User)?;
    // Build the path from a bundled name and never follow links at the skill directory or file.
    let destination = ensure_dir(&skills.join(skill.name), false)?;
    write_skill(&destination, skill, force)?;
    Ok(Response {
        output: Output::Text(format!("Installed {} ({label} scope).\n", skill.name)),
        exit: 0,
    })
}

fn ensure_dir(path: &Path, allow_leaf_link: bool) -> Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(unsafe_path());
    }
    let mut resolved = PathBuf::new();
    resolve_dir(&mut resolved, path, allow_leaf_link, true, &mut 40)?;
    checked_directory(&resolved)?;
    Ok(resolved)
}

fn resolve_dir(
    resolved: &mut PathBuf,
    path: &Path,
    allow_leaf_link: bool,
    create: bool,
    remaining_links: &mut u8,
) -> Result<()> {
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        match part {
            Component::RootDir => *resolved = PathBuf::from("/"),
            Component::CurDir => (),
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                let meta = match fs::symlink_metadata(&resolved) {
                    Ok(meta) => meta,
                    Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                        create_dir(resolved)?;
                        continue;
                    }
                    Err(_) => return Err(unsafe_path()),
                };
                if meta.file_type().is_symlink() {
                    // Reject leaf symlinks except for user-scope entry points owned by the current user.
                    if !settings::trusted_owner(&meta)
                        || (parts.peek().is_none()
                            && (!allow_leaf_link || (create && !settings::safe_mode(&meta, 0))))
                    {
                        return Err(unsafe_path());
                    }
                    *remaining_links = remaining_links.checked_sub(1).ok_or_else(unsafe_path)?;
                    let target = fs::read_link(&resolved).map_err(|_| unsafe_path())?;
                    resolved.pop();
                    // Check intermediate components and never create missing link targets.
                    resolve_dir(resolved, &target, true, false, remaining_links)?;
                } else {
                    settings::verify_directory_ancestor(&meta).map_err(|_| unsafe_path())?;
                }
            }
            Component::Prefix(_) => return Err(unsafe_path()),
        }
    }
    Ok(())
}

fn create_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(_) => return Err(install_io()),
    }
    checked_directory(path)
}

fn checked_directory(path: &Path) -> Result<()> {
    let meta = settings::checked_source(path).map_err(|_| unsafe_path())?;
    if !meta.is_dir() {
        return Err(unsafe_path());
    }
    Ok(())
}

fn check_target(path: &Path, force: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || !settings::safe_mode(&meta, 0o022) => Err(unsafe_path()),
        Ok(_) if !force => Err(already_installed()),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(unsafe_path()),
    }
}

fn write_skill(dir: &Path, skill: &BundledSkill, force: bool) -> Result<()> {
    let target = dir.join("SKILL.md");
    check_target(&target, force)?;
    let random = IngressKey::generate()?;
    let temporary = dir.join(format!(".ccport-skill-{}", random.expose_secret()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&temporary).map_err(|_| install_io())?;
    let result = (|| {
        file.write_all(skill.body.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| install_io())?;
        if force {
            check_target(&target, true)?;
            fs::rename(&temporary, &target).map_err(|_| install_io())
        } else {
            // Publish a complete file without overwriting any concurrent installer’s file.
            fs::hard_link(&temporary, &target).map_err(|error| {
                if error.kind() == io::ErrorKind::AlreadyExists {
                    already_installed()
                } else {
                    install_io()
                }
            })
        }
    })();
    drop(file);
    let _ = fs::remove_file(temporary);
    result
}

fn already_installed() -> CliError {
    CliError::invalid(
        "skill_already_installed",
        "The existing SKILL.md was not changed. Review it before using --force to replace it",
    )
}

fn unsafe_path() -> CliError {
    CliError::invalid(
        "unsafe_skill_destination",
        "The skill destination is unsafe. Check directory ownership, write permissions, and symbolic links",
    )
}

fn install_io() -> CliError {
    CliError::failure(
        "skill_install_io",
        "Could not write the skill to its destination",
    )
}
