pub(crate) mod auth;
pub(crate) mod doctor;
pub(crate) mod hook;
pub(crate) mod mcp;
pub(crate) mod models;
pub(crate) mod profiles;
pub(crate) mod serve;
pub(crate) mod skills;
pub(crate) mod statusline;

use std::{path::Path, sync::Arc};

use ccport_proxy::{
    AuthAction, AuthObserver, CatalogSnapshot, CredentialProfileId, CredentialStatus,
    DiagnosticReport, LogoutOptions, LogoutOutcome, ProbeReport, ProbeRequest,
    ProfileRoutingPolicy, ProxyError, ProxyRuntime, ResolveOptions, ShutdownSignal,
};

pub(crate) trait LocalRuntime {
    async fn catalog(
        &self,
        options: &ResolveOptions,
    ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError>;
    async fn refresh_catalog(
        &self,
        options: &ResolveOptions,
    ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError>;
    async fn probe(&self, request: ProbeRequest) -> std::result::Result<ProbeReport, ProxyError>;
    async fn auth_status(
        &self,
        profile: &CredentialProfileId,
    ) -> std::result::Result<CredentialStatus, ProxyError>;
    async fn auth_login(
        &self,
        profile: &CredentialProfileId,
        action: AuthAction,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> std::result::Result<CredentialStatus, ProxyError>;
    async fn auth_logout(
        &self,
        profile: &CredentialProfileId,
        options: LogoutOptions,
    ) -> std::result::Result<LogoutOutcome, ProxyError>;
    async fn diagnose(
        &self,
        routing: &ProfileRoutingPolicy,
    ) -> std::result::Result<DiagnosticReport, ProxyError>;
}

impl LocalRuntime for ProxyRuntime {
    async fn catalog(
        &self,
        options: &ResolveOptions,
    ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError> {
        self.catalog(options).await
    }
    async fn refresh_catalog(
        &self,
        options: &ResolveOptions,
    ) -> std::result::Result<Arc<CatalogSnapshot>, ProxyError> {
        self.refresh_catalog(options).await
    }
    async fn probe(&self, request: ProbeRequest) -> std::result::Result<ProbeReport, ProxyError> {
        self.probe(request).await
    }
    async fn auth_status(
        &self,
        profile: &CredentialProfileId,
    ) -> std::result::Result<CredentialStatus, ProxyError> {
        self.auth_status(profile).await
    }
    async fn auth_login(
        &self,
        profile: &CredentialProfileId,
        action: AuthAction,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> std::result::Result<CredentialStatus, ProxyError> {
        self.auth_login(profile, action, observer, cancel).await
    }
    async fn auth_logout(
        &self,
        profile: &CredentialProfileId,
        options: LogoutOptions,
    ) -> std::result::Result<LogoutOutcome, ProxyError> {
        self.auth_logout(profile, options).await
    }
    async fn diagnose(
        &self,
        routing: &ProfileRoutingPolicy,
    ) -> std::result::Result<DiagnosticReport, ProxyError> {
        self.diagnose(routing).await
    }
}

pub(crate) struct App<'a> {
    pub(crate) env: &'a crate::platform::Environment,
    pub(crate) paths: &'a crate::platform::Paths,
    pub(crate) clock: &'a dyn crate::platform::Clock,
    pub(crate) child: &'a dyn crate::platform::ChildRunner,
}

impl App<'_> {
    pub(crate) fn config_file(&self) -> &Path {
        &self.paths.config
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use ccport_proxy::{
        CredentialMode, CredentialState, Freshness, ModelAvailability, ModelCapabilities,
        ModelEntry, ModelLane, ModelSource, ModelVisibility, ProviderId,
    };
    use std::{collections::BTreeMap, time::SystemTime};

    use super::*;

    pub(crate) struct Fake {
        pub(crate) credential: CredentialState,
        pub(crate) fail: bool,
    }

    impl LocalRuntime for Fake {
        async fn catalog(
            &self,
            options: &ResolveOptions,
        ) -> Result<Arc<CatalogSnapshot>, ProxyError> {
            if self.fail {
                return Err(ProxyError::not_implemented("fixture-secret"));
            }
            let id = options.routing.bindings.get(&ProviderId::OpenAi).unwrap();
            Ok(Arc::new(CatalogSnapshot::new(
                11,
                [
                    ("openai:gpt-fixture", ModelVisibility::Listed),
                    ("openai:gpt-hidden", ModelVisibility::Hidden),
                ]
                .into_iter()
                .map(|(model, visibility)| ModelEntry {
                    public_id: model.parse().unwrap(),
                    provider: ProviderId::OpenAi,
                    upstream_id: model.trim_start_matches("openai:").into(),
                    credential_profile: id.clone(),
                    lane: ModelLane::Native,
                    service_tier: None,
                    capabilities: ModelCapabilities {
                        max_context_tokens: std::num::NonZeroU32::new(200_000),
                        max_output_tokens: std::num::NonZeroU32::new(20_000),
                        ..ModelCapabilities::default()
                    },
                    availability: ModelAvailability::Ready,
                    source: ModelSource::BuiltIn,
                    freshness: Freshness::BuiltIn,
                    visibility,
                })
                .collect(),
                BTreeMap::new(),
            )?))
        }

        async fn refresh_catalog(
            &self,
            options: &ResolveOptions,
        ) -> Result<Arc<CatalogSnapshot>, ProxyError> {
            let local = self.catalog(options).await?;
            let mut entries = local.entries().to_vec();
            for entry in &mut entries {
                entry.freshness = Freshness::Stale {
                    age: std::time::Duration::from_secs(360),
                };
            }
            Ok(Arc::new(CatalogSnapshot::new(
                12,
                entries,
                BTreeMap::new(),
            )?))
        }

        async fn probe(&self, request: ProbeRequest) -> Result<ProbeReport, ProxyError> {
            assert!(request.explicitly_authorized);
            assert!(request.timeout.as_secs() <= 5);
            Ok(ProbeReport {
                provider: request.provider,
                model: None,
                outcome: ccport_proxy::ProbeOutcome::Unsupported,
                code: "no_supported_probe",
            })
        }

        async fn auth_status(
            &self,
            profile: &CredentialProfileId,
        ) -> Result<CredentialStatus, ProxyError> {
            if self.fail {
                return Err(ProxyError::not_implemented("fixture-secret"));
            }
            Ok(CredentialStatus {
                profile: profile.clone(),
                provider: ProviderId::OpenAi,
                mode: CredentialMode::Owned(ccport_proxy::OwnedBackend::File),
                state: self.credential,
                expires_at: None,
                code: None,
                client_registered: Some(true),
                granted_scopes_present: Some(true),
                chatgpt_tokens_use_direct: Some(true),
                resource_invoke_granted: Some(true),
                last_observed_at: None,
            })
        }

        async fn auth_login(
            &self,
            profile: &CredentialProfileId,
            _action: AuthAction,
            _observer: Arc<dyn AuthObserver>,
            _cancel: ShutdownSignal,
        ) -> Result<CredentialStatus, ProxyError> {
            self.auth_status(profile).await
        }

        async fn auth_logout(
            &self,
            profile: &CredentialProfileId,
            _options: LogoutOptions,
        ) -> Result<LogoutOutcome, ProxyError> {
            self.auth_status(profile).await?;
            Ok(LogoutOutcome {
                remote_revoked: true,
                local_session_cleared: true,
                registration_forgotten: false,
                already_signed_out: false,
            })
        }

        async fn diagnose(
            &self,
            _routing: &ProfileRoutingPolicy,
        ) -> Result<DiagnosticReport, ProxyError> {
            Ok(DiagnosticReport {
                issues: Vec::new(),
                credentials: Vec::new(),
                catalog: None,
                glm_capability_table_version: None,
            })
        }
    }

    pub(crate) struct FixedClock;
    impl crate::platform::Clock for FixedClock {
        fn now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn offline_commands_check_setup_and_preserve_json_and_secrets() {
        use crate::{
            config,
            diagnostic::Response,
            platform::{Environment, Paths, SystemChild},
        };
        use serde_json::Value;
        use std::{fs, os::unix::fs::PermissionsExt};

        fn check(response: Response, code: u8) -> Value {
            assert_eq!(response.exit, code);
            let mut bytes = Vec::new();
            response.output.write(&mut bytes).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("fixture-secret"));
            let document: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(document["schema_version"], 1);
            assert_eq!(document["error"]["code"].is_string(), code != 0);
            document
        }

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("claude");
        fs::write(&bin, "#!/bin/sh\nexit 9\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let env = Environment::fixture(&[
            ("HOME", temp.path().as_os_str()),
            ("CCPORT_CLAUDE_BIN", bin.as_os_str()),
        ]);
        let paths = Paths::resolve(&env, temp.path().to_owned()).unwrap();
        let loaded = config::load(&paths.config).unwrap();
        let policy = loaded
            .config
            .get("openai")
            .unwrap()
            .policy("openai")
            .unwrap();
        let app = App {
            env: &env,
            paths: &paths,
            clock: &FixedClock,
            child: &SystemChild,
        };
        let ready = Fake {
            credential: CredentialState::Usable,
            fail: false,
        };
        let missing = Fake {
            credential: CredentialState::Missing,
            fail: false,
        };
        let unavailable = Fake {
            credential: CredentialState::Unavailable,
            fail: false,
        };

        let doc = check(
            super::models::run(&ready, &policy, false, true)
                .await
                .unwrap(),
            0,
        );
        assert_eq!(doc["refresh_requested"], false);
        assert_eq!(doc["stale"], false);
        let refreshed = check(
            super::models::run(&ready, &policy, true, true)
                .await
                .unwrap(),
            0,
        );
        assert_eq!(refreshed["refresh_requested"], true);
        assert_eq!(refreshed["stale"], true);
        assert!(refreshed["stale_reason"].is_string());
        let live = check(
            super::doctor::run(&app, &ready, &policy, false, true, true)
                .await
                .unwrap(),
            0,
        );
        assert_eq!(live["offline"], false);
        assert!(
            live["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|check| check["status"] == "skipped")
        );
        assert_eq!(doc["models"].as_array().unwrap().len(), 1);
        assert_eq!(doc["models"][0]["id"], "openai:gpt-fixture");
        for (fake, exit) in [(&ready, 0), (&missing, 2), (&unavailable, 1)] {
            check(
                super::doctor::run(&app, fake, &policy, false, false, true)
                    .await
                    .unwrap(),
                exit,
            );
            check(
                super::auth::run(fake, &policy, None, &FixedClock, true)
                    .await
                    .unwrap(),
                exit,
            );
        }
        let failed = Fake {
            credential: CredentialState::Unavailable,
            fail: true,
        };
        let error = match super::models::run(&failed, &policy, false, true).await {
            Ok(_) => panic!("catalog failure expected"),
            Err(error) => error,
        };
        assert_eq!(error.document()["error"]["code"], "not_implemented");
        assert!(!error.document().to_string().contains("fixture-secret"));
        assert!(!paths.state.exists());
    }
}
