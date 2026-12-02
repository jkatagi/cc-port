use std::{fmt::Write, fs, time::Duration};

use ccport_proxy::{
    DiagnosticSeverity, ProbeOutcome, ProbeRequest, ProfileRoutingPolicy, ProxyErrorKind,
    ResolveOptions,
};
use serde_json::json;

use super::{App, LocalRuntime, auth};
use crate::{
    diagnostic::{Check, Response, Result, Status, checks_exit},
    platform,
};

pub(crate) async fn run(
    app: &App<'_>,
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    from_file: bool,
    live: bool,
    json_output: bool,
) -> Result<Response> {
    let mut checks = vec![
        Check {
            code: "configuration",
            status: Status::Ok,
            provider: None,
            message: if from_file {
                "Validated the configuration format and references"
            } else {
                "No saved configuration; using built-in defaults"
            },
        },
        if platform::claude_bin(app.env, app.paths).is_some() {
            Check {
                code: "claude_executable",
                status: Status::Ok,
                provider: None,
                message: "Found the Claude Code executable without running it",
            }
        } else {
            Check {
                code: "claude_missing",
                status: Status::SetupRequired,
                provider: None,
                message: "Install Claude Code or set CCPORT_CLAUDE_BIN",
            }
        },
    ];
    let profile_dir = crate::profile::claude_dir(&app.paths.claude_root, policy.name.as_str());
    for directory in [&app.paths.state, &profile_dir] {
        match fs::symlink_metadata(directory) {
            Ok(meta) if !trusted_directory(&meta) => checks.push(Check {
                code: "unsafe_directory_permissions",
                status: Status::Error,
                provider: None,
                message: "Check ownership and permissions of the state and isolated settings directories",
            }),
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => checks.push(Check {
                code: "directory_unavailable",
                status: Status::Error,
                provider: None,
                message: "Could not inspect the state or isolated settings directory",
            }),
            _ => (),
        }
    }
    let diagnostic = runtime.diagnose(policy).await;
    let mut catalog = None;
    match diagnostic {
        Ok(report) => {
            catalog = report.catalog;
            for issue in report.issues {
                let status = match issue.severity {
                    DiagnosticSeverity::Info => Status::Ok,
                    DiagnosticSeverity::Warning => Status::Warning,
                    DiagnosticSeverity::Error => Status::Error,
                };
                checks.push(Check {
                    code: issue.code,
                    status,
                    provider: issue.provider.map(|p| p.as_str()),
                    message: "Local proxy diagnostic result",
                });
            }
        }
        Err(err) if err.kind() == ProxyErrorKind::NotImplemented => (),
        Err(err) if err.kind() == ProxyErrorKind::MissingCredential => (),
        Err(_) => checks.push(Check {
            code: "local_proxy_diagnostic_failed",
            status: Status::Error,
            provider: None,
            message: "Local proxy diagnostics failed",
        }),
    }
    for (check, _, _) in auth::collect(runtime, policy, None, app.clock).await? {
        checks.push(check);
    }
    let catalog_result = match catalog {
        Some(catalog) => Ok(catalog),
        None => {
            runtime
                .catalog(&ResolveOptions {
                    routing: policy.clone(),
                })
                .await
        }
    };
    let (generation, catalog_check) = match catalog_result {
        Ok(snapshot) if snapshot.entries().is_empty() => (
            Some(snapshot.generation()),
            Check {
                code: "catalog_empty",
                status: Status::SetupRequired,
                provider: None,
                message: "The local catalog has no models",
            },
        ),
        Ok(snapshot) => (
            Some(snapshot.generation()),
            Check {
                code: "catalog_available",
                status: Status::Ok,
                provider: None,
                message: "The local model catalog is available",
            },
        ),
        Err(err) if err.kind() == ProxyErrorKind::NotImplemented => (
            None,
            Check {
                code: "catalog_unimplemented",
                status: Status::Warning,
                provider: None,
                message: "The model catalog for this profile is not yet available",
            },
        ),
        Err(_) => (
            None,
            Check {
                code: "catalog_unavailable",
                status: Status::Error,
                provider: None,
                message: "Could not read the local model catalog",
            },
        ),
    };
    checks.push(catalog_check);
    if policy.allowed.contains(&ccport_proxy::ProviderId::Glm) {
        checks.push(Check { code: "glm_plan_scope", status: Status::Warning, provider: Some("glm"), message: "The GLM Coding Plan is limited to supported tools and uses. Direct and proxy connections are separate paths" });
    }
    if live {
        for &provider in &policy.allowed {
            let request = ProbeRequest {
                routing: policy.clone(),
                provider,
                model: None,
                explicitly_authorized: true,
                timeout: Duration::from_secs(5),
            };
            let result = runtime.probe(request).await;
            let (code, status, message) = match result {
                Ok(report) => match report.outcome {
                    ProbeOutcome::Available => (
                        report.code,
                        Status::Ok,
                        "The upstream connectivity check passed",
                    ),
                    ProbeOutcome::Unsupported | ProbeOutcome::Skipped => (
                        report.code,
                        Status::Skipped,
                        "Skipped the upstream check: no supported probe is available",
                    ),
                    ProbeOutcome::Blocked => (
                        report.code,
                        Status::Skipped,
                        "Skipped the upstream check: the configuration does not permit it",
                    ),
                    ProbeOutcome::AuthenticationRequired => (
                        report.code,
                        Status::SetupRequired,
                        "The upstream check requires authentication",
                    ),
                    ProbeOutcome::RateLimited => (
                        report.code,
                        Status::Warning,
                        "The upstream rate limit prevented the connectivity check",
                    ),
                    _ => (
                        report.code,
                        Status::Error,
                        "Could not reach the upstream service",
                    ),
                },
                Err(error) if error.kind() == ProxyErrorKind::NotImplemented => (
                    "no_supported_probe",
                    Status::Skipped,
                    "Skipped the upstream check: no supported probe is available",
                ),
                Err(error) if error.kind() == ProxyErrorKind::MissingCredential => (
                    "missing_credential",
                    Status::SetupRequired,
                    "The upstream check requires authentication",
                ),
                Err(_) => (
                    "live_probe_failed",
                    Status::Error,
                    "The upstream connectivity check failed",
                ),
            };
            checks.push(Check {
                code,
                status,
                provider: Some(provider.as_str()),
                message,
            });
        }
    }
    let mode = if live {
        "includes explicitly requested upstream checks"
    } else {
        "offline"
    };
    let mut text = format!("Profile: {} ({mode})\n", policy.name.as_str());
    for check in &checks {
        let _ = writeln!(text, "{}: {}", check.code, check.message);
    }
    Ok(Response::display(
        json_output,
        json!({ "schema_version": 1, "profile": policy.name.as_str(), "offline": !live, "catalog_generation": generation, "checks": checks }),
        text,
        checks_exit(&checks),
    ))
}

fn trusted_directory(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and does not access memory through pointers.
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        meta.is_dir()
    }
}
