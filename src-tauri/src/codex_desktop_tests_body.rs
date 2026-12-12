    use super::*;

    #[tokio::test]
    async fn codex_desktop_renderer_observer_leaves_a_disappeared_shell_closed() {
        let discovery = CodexCdpDiscovery {
            complete: true,
            attempted_ports: vec![DEFAULT_CODEX_DEBUG_PORT],
            ..CodexCdpDiscovery::default()
        };

        for _ in 0..2 {
            let error = repair_running_codex_model_picker(&discovery)
                .await
                .expect_err("a closed shell supplies no renderer to repair");
            assert_eq!(error, "No Codex Desktop renderer is available.");
        }
    }

    #[test]
    fn codex_desktop_launch_serializes_concurrent_callers_during_process_visibility_gap() {
        let receipt = Mutex::new(None);
        let start = std::sync::Barrier::new(2);
        let launches = std::sync::atomic::AtomicUsize::new(0);
        let attempt = || {
            start.wait();
            launch_after_process_check(
                &receipt,
                || {
                    assert!(matches!(
                        receipt.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    Ok(None)
                },
                codex_desktop_already_running,
                || {
                    assert!(matches!(
                        receipt.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    launches.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
            )
        };

        let results = std::thread::scope(|scope| {
            let first = scope.spawn(attempt);
            let second = scope.spawn(attempt);
            [first.join().unwrap(), second.join().unwrap()]
        });

        assert_eq!(launches.load(Ordering::Relaxed), 1);
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .any(|error| error.contains("already pending")));
    }

    #[test]
    fn codex_desktop_launch_can_retry_after_an_error_or_expired_receipt() {
        let receipt = Mutex::new(None);
        let attempt = |result| {
            launch_after_process_check(
                &receipt,
                || Ok(None),
                codex_desktop_already_running,
                || result,
            )
        };

        assert_eq!(
            attempt(Err("activation failed".into())),
            Err("activation failed".into())
        );
        assert!(attempt(Ok(())).is_ok());

        *receipt.lock().unwrap() = Some(Instant::now());
        assert!(attempt(Ok(())).is_ok());
    }

    #[test]
    fn unit_tests_do_not_schedule_live_request_health_warning_sync() {
        let scheduled = std::cell::Cell::new(false);
        schedule_codex_request_health_warning_sync(|| scheduled.set(true));
        assert!(
            !scheduled.get(),
            "unit tests must not inject warnings into the running Codex app"
        );
    }

    /// 返回当前测试平台的 Desktop 主程序文件名。
    fn desktop_test_executable_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "Codex.exe"
        } else {
            "Codex"
        }
    }

    /// 返回当前测试平台应被拒绝的小写 CLI/app-server 文件名。
    fn cli_test_executable_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "codex.exe"
        } else {
            "codex"
        }
    }

    #[test]
    fn codex_startup_toggle_is_explicit_and_idempotent() {
        assert!(!should_launch_codex_desktop_with_ccswitch(false, false));
        assert!(!should_launch_codex_desktop_with_ccswitch(false, true));
        assert!(should_launch_codex_desktop_with_ccswitch(true, false));
        assert!(!should_launch_codex_desktop_with_ccswitch(true, true));
    }

    #[test]
    fn codex_launch_timezone_is_scoped_to_the_child_command() {
        let mut command = Command::new("codex-desktop-placeholder");
        apply_codex_launch_timezone(&mut command, Some("Asia/Taipei"));

        let timezone = command
            .get_envs()
            .find_map(|(key, value)| {
                (key == "TZ").then(|| value.map(|value| value.to_string_lossy().to_string()))
            })
            .flatten();
        assert_eq!(timezone.as_deref(), Some("Asia/Taipei"));

        let mut disabled = Command::new("codex-desktop-placeholder");
        apply_codex_launch_timezone(&mut disabled, None);
        assert!(!disabled.get_envs().any(|(key, _)| key == "TZ"));
    }

    #[test]
    fn codex_runtime_timezone_is_read_from_the_renderer_value() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "timezone": "Asia/Taipei",
                        "utcOffsetMinutes": 480
                    }
                }
            }
        });

        let timezone =
            codex_runtime_timezone_from_evaluation(&evaluation).expect("valid runtime timezone");
        assert_eq!(timezone.timezone, "Asia/Taipei");
        assert_eq!(timezone.utc_offset, "+08:00");
    }

    #[test]
    fn codex_renderer_timezone_override_uses_the_configured_iana_identifier() {
        assert_eq!(
            codex_timezone_override_parameters("America/Los_Angeles"),
            json!({ "timezoneId": "America/Los_Angeles" })
        );
    }

    /// 按当前平台构造一个能通过 Desktop 主程序校验的测试文件。
    ///
    /// Windows/Linux 是文件名级校验，直接写文件即可；macOS 要求 bundle 元数据
    /// （CFBundleIdentifier=com.openai.codex + CFBundleExecutable），构造最小
    /// Codex.app 结构（44b9de42 起 macOS 校验以 bundle 身份为准）。
    fn write_desktop_test_executable(dir: &Path) -> PathBuf {
        let name = desktop_test_executable_name();
        if cfg!(target_os = "macos") {
            let bundle = dir.join("Codex.app");
            let contents = bundle.join("Contents");
            let macos_dir = contents.join("MacOS");
            std::fs::create_dir_all(&macos_dir).expect("create fake bundle MacOS dir");
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key>
    <string>{name}</string>
    <key>CFBundleIdentifier</key>
    <string>{CODEX_DESKTOP_BUNDLE_IDENTIFIER}</string>
</dict>
</plist>
"#
                ),
            )
            .expect("write fake bundle Info.plist");
            let executable = macos_dir.join(name);
            std::fs::write(&executable, "").expect("write fake bundle executable");
            executable
        } else {
            let executable = dir.join(name);
            std::fs::write(&executable, "").expect("write desktop exe");
            executable
        }
    }

    #[test]
    fn catalog_projection_accepts_model_and_slug_fields() {
        let value = json!({
            "models": [
                { "model": "qwen3.6", "display_name": "Qwen 3.6" },
                { "slug": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" },
                { "id": "gpt-5.4-mini" }
            ]
        });
        let (names, models) = codex_model_entries_from_catalog_value(&value);
        assert_eq!(names, vec!["qwen3.6", "deepseek-v4-flash", "gpt-5.4-mini"]);
        assert!(models.iter().all(|model| model["hidden"] == false));
        assert_eq!(models[0]["displayName"], "Qwen 3.6");
    }

    #[test]
    fn catalog_projection_withholds_ambiguous_identities_before_exclusions() {
        for field in ["model", "id"] {
            for enabled in [true, false] {
                for reverse in [true, false] {
                    let first = json!({ "model": "GPT-6.2-Sol" });
                    let mut second = json!({ "enabled": enabled });
                    second[field] = json!(" gpt-6.2-SOL ");
                    let mut entries = vec![first, second];
                    if reverse {
                        entries.reverse();
                    }
                    entries.push(json!({ "slug": " legacy-slug " }));
                    entries.push(json!({ "name": " legacy-name " }));

                    let (names, models) =
                        codex_model_entries_from_catalog_value(&json!({ "models": entries }));

                    assert_eq!(names, vec!["legacy-slug", "legacy-name"]);
                    assert_eq!(models.len(), 2);
                }
            }
        }
    }

    #[test]
    fn catalog_projection_prefers_public_ids_and_keeps_distinct_upstream_routes() {
        for enabled in [true, false] {
            let value = json!({
                "models": [
                    { "slug": " SHARED " },
                    { "name": "shared" },
                    { "id": "shared", "slug": "upstream", "enabled": enabled },
                    { "model": "one", "upstreamModel": "upstream" },
                    { "model": "two", "upstreamModel": "upstream" }
                ]
            });
            let (names, models) = codex_model_entries_from_catalog_value(&value);
            let expected = if enabled {
                vec!["shared", "one", "two"]
            } else {
                vec!["one", "two"]
            };

            assert_eq!(names, expected);
            assert_eq!(models.len(), expected.len());
        }
    }

    #[test]
    fn catalog_projection_excludes_disabled_models() {
        let value = json!({
            "models": [
                { "model": "included-model", "enabled": true },
                { "model": "excluded-model", "enabled": false },
                { "model": "legacy-model" }
            ]
        });

        let (names, models) = codex_model_entries_from_catalog_value(&value);

        assert_eq!(names, vec!["included-model", "legacy-model"]);
        assert_eq!(
            models
                .iter()
                .filter_map(|model| model.get("model").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["included-model", "legacy-model"]
        );
        let projection = codex_model_catalog_projection_from_value(
            &json!({
                "models": [{ "model": "excluded-model", "enabled": false }]
            }),
            None,
            None,
        )
        .expect("structurally valid catalog remains authoritative after exclusions");
        assert!(projection.catalog_available);
        assert!(projection.model_names.is_empty());
    }

    #[test]
    fn catalog_projection_does_not_invent_unknown_reasoning_defaults() {
        let value = json!({
            "models": [{ "model": "unknown-third-party", "display_name": "Unknown" }]
        });
        let (_, models) = codex_model_entries_from_catalog_value(&value);

        assert!(models[0].get("defaultReasoningEffort").is_none());
        assert!(models[0].get("supportedReasoningEfforts").is_none());
    }

    #[test]
    fn canonical_projection_rejects_top_level_arrays_but_inline_fallback_accepts_them() {
        let legacy_array = json!([{"model": "legacy-model"}]);
        assert!(codex_model_catalog_projection_from_value(&legacy_array, None, None).is_none());

        let fallback = codex_model_catalog_projection_from_value_with_shape(
            &legacy_array,
            None,
            Some("codex_model_router_v2".to_string()),
            None,
            true,
        )
        .expect("inline fallback may use the native array shape");
        assert_eq!(fallback.model_names, vec!["legacy-model"]);
        assert!(!fallback.model_names.is_empty());
    }

    #[test]
    /// 结构上完整的空目录必须阻止陈旧 cache 或内联目录回退。
    fn catalog_projection_preserves_authoritative_empty_and_accepts_malformed_fallback_source() {
        let empty = json!({ "models": [] });
        let empty_projection = codex_model_catalog_projection_from_value(&empty, None, None)
            .expect("empty catalog is an authoritative projection");
        assert!(empty_projection.catalog_available);
        assert!(empty_projection.model_names.is_empty());

        let fallback = json!({
            "models": [
                { "model": "gpt-5.6-sol", "display_name": "GPT-5.6-Sol" },
                { "model": "qwen3.6", "display_name": "Qwen3.6 Local" }
            ]
        });
        let projection = codex_model_catalog_projection_from_value(
            &fallback,
            Some("qwen3.6".to_string()),
            Some("codex_model_router_v2".to_string()),
        )
        .expect("fallback catalog projection");

        assert_eq!(
            projection.model_names,
            vec!["gpt-5.6-sol".to_string(), "qwen3.6".to_string()]
        );
        assert_eq!(projection.default_model.as_deref(), Some("qwen3.6"));
        assert!(projection.catalog_available);
        assert!(
            codex_model_catalog_projection_from_value(&json!({ "unexpected": true }), None, None)
                .is_none(),
            "malformed catalog values remain unavailable and may use a fallback source"
        );
    }

    #[test]
    fn catalog_source_selection_rejects_cross_provider_catalogs_and_caches() {
        let stale_catalog = json!({
            "ccSwitchModelProvider": "old-provider",
            "models": [{"model": "old-model"}]
        });
        let stale_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "old-provider",
            "models": [{"model": "old-cache-model"}]
        });
        let inline = json!({"models": [{"model": "current-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            Some(&stale_catalog),
            Some(&stale_cache),
            Some(&inline),
            Some("current-model".into()),
            Some("current-provider".into()),
            None,
        )
        .expect("current provider inline fallback");
        assert_eq!(projection.model_names, vec!["current-model"]);
        assert!(select_cc_switch_model_catalog_projection(
            Some(&stale_catalog),
            Some(&stale_cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());
    }

    #[test]
    fn catalog_source_selection_requires_provider_binding_for_fallback_cache() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "models": [{"model": "unknown-owner-model"}]
        });
        assert!(select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());

        let current_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": [{"model": "current-model"}]
        });
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&current_cache),
            None,
            None,
            Some("current-provider".into()),
            None,
        )
        .expect("same-provider fallback cache");
        assert_eq!(projection.model_names, vec!["current-model"]);
    }

    #[test]
    fn catalog_source_selection_retains_bound_and_legacy_authoritative_empty_catalogs() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": [{"model": "stale-model"}]
        });
        for catalog in [
            json!({"models": []}),
            json!({"ccSwitchModelProvider": "current-provider", "models": []}),
        ] {
            let projection = select_cc_switch_model_catalog_projection(
                Some(&catalog),
                Some(&cache),
                None,
                None,
                Some("current-provider".into()),
                None,
            )
            .expect("current authoritative empty catalog");
            assert!(projection.catalog_available);
            assert!(projection.model_names.is_empty());
        }
    }

    const CATALOG_REVISION_A: &str =
        "sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const CATALOG_REVISION_B: &str =
        "sha256-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn catalog_source_selection_rejects_other_revisions_in_the_same_provider_bucket() {
        let provider = "codex_model_router_v2";
        let next_empty = json!({
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": []
        });
        let next_malformed = json!({
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": "malformed"
        });
        let next_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_B,
            "models": [{"model": "next-model"}]
        });
        let current_inline = json!({"models": [{"model": "current-model"}]});

        for catalog in [Some(&next_empty), Some(&next_malformed), None] {
            let projection = select_cc_switch_model_catalog_projection(
                catalog,
                Some(&next_cache),
                Some(&current_inline),
                None,
                Some(provider.into()),
                Some(CATALOG_REVISION_A),
            )
            .expect("current TOML inline fallback");
            assert_eq!(projection.model_names, vec!["current-model"]);
            assert_eq!(
                projection.catalog_revision.as_deref(),
                Some(CATALOG_REVISION_A)
            );

            assert!(select_cc_switch_model_catalog_projection(
                catalog,
                Some(&next_cache),
                None,
                None,
                Some(provider.into()),
                Some(CATALOG_REVISION_A),
            )
            .is_none());
        }

        let projection = select_cc_switch_model_catalog_projection(
            Some(&next_empty),
            Some(&next_cache),
            Some(&current_inline),
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_B),
        )
        .expect("committed canonical empty catalog");
        assert!(projection.catalog_available);
        assert!(projection.model_names.is_empty());
        assert_eq!(
            serde_json::to_value(projection).unwrap()["catalogRevision"],
            CATALOG_REVISION_B
        );
    }

    #[test]
    fn catalog_source_selection_uses_only_the_committed_side_of_legacy_migration() {
        let provider = "custom";
        let legacy_catalog = json!({"models": [{"model": "legacy-model"}]});
        let legacy_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "models": [{"model": "legacy-cache-model"}]
        });
        let committed_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "ccSwitchModelCatalogRevision": CATALOG_REVISION_A,
            "models": [{"model": "committed-model"}]
        });
        let inline = json!({"models": [{"model": "inline-model"}]});

        let legacy = select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&committed_cache),
            Some(&inline),
            None,
            Some(provider.into()),
            None,
        )
        .expect("legacy canonical catalog before migration commits");
        assert_eq!(legacy.model_names, vec!["legacy-model"]);
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("catalogRevision")
            .is_none());
        assert!(select_cc_switch_model_catalog_projection(
            Some(&committed_cache),
            Some(&committed_cache),
            None,
            None,
            Some(provider.into()),
            None,
        )
        .is_none());

        let committed = select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&committed_cache),
            Some(&inline),
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_A),
        )
        .expect("bound cache after migration commits");
        assert_eq!(committed.model_names, vec!["committed-model"]);
        assert!(select_cc_switch_model_catalog_projection(
            Some(&legacy_catalog),
            Some(&legacy_cache),
            None,
            None,
            Some(provider.into()),
            Some(CATALOG_REVISION_A),
        )
        .is_none());
    }

    #[test]
    fn catalog_source_selection_prefers_current_inline_models_to_a_legacy_cache() {
        let provider = "custom";
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": provider,
            "models": [{"model": "legacy-cache-model"}]
        });
        let inline = json!({"models": [{"model": "current-inline-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some(provider.into()),
            None,
        )
        .expect("current TOML inline fallback");
        assert_eq!(projection.model_names, vec!["current-inline-model"]);
    }

    #[test]
    fn picker_catalog_load_failure_does_not_become_an_empty_installation() {
        let error = "The active Codex config changed while reading its catalog".to_string();
        let result = resolve_codex_model_picker_catalog(Err(error.clone()));

        assert_eq!(result.unwrap_err(), error);
    }

    #[test]
    fn picker_catalog_resolution_distinguishes_empty_authority_from_unmanaged_release() {
        let empty = codex_model_catalog_projection_from_value(
            &json!({"models": []}),
            None,
            Some("managed-provider".to_string()),
        )
        .expect("authoritative empty catalog");
        let (managed, released) =
            resolve_codex_model_picker_catalog(Ok(CodexModelCatalogLoadOutcome::Managed(empty)))
                .expect("managed empty catalog is usable");
        assert!(managed.catalog_available);
        assert!(managed.model_names.is_empty());
        assert!(!released);

        let (unmanaged, released) =
            resolve_codex_model_picker_catalog(Ok(CodexModelCatalogLoadOutcome::Unmanaged {
                model_provider: Some("openai".to_string()),
            }))
            .expect("unmanaged config releases picker ownership");
        assert_eq!(unmanaged.model_provider.as_deref(), Some("openai"));
        assert!(!unmanaged.catalog_available);
        assert!(released);
    }

    #[test]
    fn catalog_source_selection_does_not_treat_empty_fallbacks_as_usable() {
        let cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "current-provider",
            "models": []
        });
        let inline = json!({"models": []});
        assert!(select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some("current-provider".into()),
            None,
        )
        .is_none());

        let inline = json!({"models": [{"model": "current-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            None,
            Some(&cache),
            Some(&inline),
            None,
            Some("current-provider".into()),
            None,
        )
        .expect("empty cache must not shadow usable inline models");
        assert!(projection.catalog_available);
        assert_eq!(projection.model_names, vec!["current-model"]);
    }

    #[test]
    fn catalog_payload_selection_preserves_only_same_provider_usable_catalogs() {
        let previous = json!({
            "modelProvider": "codex_model_router_v2",
            "catalogAvailable": true,
            "defaultModel": "sol-relay",
            "modelNames": ["sol-relay"],
            "models": [{"model": "sol-relay"}]
        });
        let unavailable_same_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": false,
                "defaultModel": null,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(
            unavailable_same_provider["modelNames"],
            json!(["sol-relay"])
        );
        assert_eq!(unavailable_same_provider["catalogAvailable"], true);
        let released_same_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({"modelProvider": "codex_model_router_v2", "catalogAvailable": false,
                "catalogReleased": true, "modelNames": [], "models": []}),
        );
        assert_eq!(released_same_provider["catalogAvailable"], false);
        assert_eq!(released_same_provider["modelNames"], json!([]));

        let unavailable_other_provider = run_catalog_payload_selection_probe(
            previous.clone(),
            json!({
                "modelProvider": "openrouter",
                "catalogAvailable": false,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(unavailable_other_provider["modelNames"], json!([]));
        assert_eq!(unavailable_other_provider["catalogAvailable"], false);

        let authoritative_empty = run_catalog_payload_selection_probe(
            previous,
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": true,
                "defaultModel": null,
                "modelNames": [],
                "models": []
            }),
        );
        assert_eq!(authoritative_empty["modelNames"], json!([]));
        assert_eq!(authoritative_empty["models"], json!([]));
        assert_eq!(authoritative_empty["catalogAvailable"], true);
    }

    #[test]
    fn live_catalog_ownership_requires_valid_pointer_and_preserves_managed_snapshot() {
        let error = parse_codex_live_config_snapshot(
            "experimental_bearer_token = \"redacted-secret-marker\" trailing-invalid",
        )
        .unwrap_err();
        assert!(!error.contains("redacted-secret-marker"));
        assert!(!error.contains("experimental_bearer_token"));
        let directory = tempfile::tempdir().expect("snapshot directory");
        for text in ["", "model_provider = \"custom\""] {
            let config = text.parse::<toml::Value>().unwrap();
            assert!(
                codex_catalog_path_from_live_snapshot(&config, text, directory.path())
                    .unwrap()
                    .is_none()
            );
        }
        let text = "model_catalog_json = 123";
        assert!(codex_catalog_path_from_live_snapshot(
            &text.parse().unwrap(),
            text,
            directory.path()
        )
        .is_err());
        let text =
            "model_provider = \"custom\"\nmodel_catalog_json = \"cc-switch-model-catalog.json\"";
        assert!(codex_catalog_path_from_live_snapshot(
            &text.parse().unwrap(),
            text,
            directory.path()
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn empty_marker_snapshot_resolves_managed_catalog_before_stale_fallbacks() {
        let directory = tempfile::tempdir().expect("snapshot directory");
        let config_text = "model_provider = \"custom\"\n# ccswitch-empty-model-catalog-revision: sha256-0000000000000000000000000000000000000000000000000000000000000000\n";
        let config = config_text.parse::<toml::Value>().unwrap();
        assert!(config.get("model_catalog_json").is_none());

        let path = codex_catalog_path_from_live_snapshot(&config, config_text, directory.path())
            .expect("standalone empty-catalog marker should be valid")
            .expect("marker-only snapshots resolve the managed catalog path");
        assert_eq!(
            path,
            directory
                .path()
                .join(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        );

        let stale_cache = json!({
            "etag": "cc-switch-model-catalog",
            "ccSwitchModelProvider": "custom",
            "models": [{"model": "stale-cache-model"}]
        });
        let inline = json!({"models": [{"model": "stale-inline-model"}]});
        let projection = select_cc_switch_model_catalog_projection(
            Some(&json!({"ccSwitchModelProvider": "custom", "ccSwitchModelCatalogRevision": "sha256-0000000000000000000000000000000000000000000000000000000000000000", "models": []})),
            Some(&stale_cache),
            Some(&inline),
            None,
            Some("custom".to_owned()),
            Some("sha256-0000000000000000000000000000000000000000000000000000000000000000"),
        )
        .expect("the managed empty catalog remains authoritative");
        assert!(projection.model_names.is_empty());
        assert!(projection.catalog_available);
    }
    #[test]
    fn empty_marker_with_external_pointer_keeps_external_config_but_uses_managed_catalog() {
        let directory = tempfile::tempdir().expect("snapshot directory");
        let config_text = "model_provider = \"custom\"\nmodel_catalog_json = \"user-owned-catalog.json\"\n# ccswitch-empty-model-catalog-revision: sha256-0000000000000000000000000000000000000000000000000000000000000000\n";
        let config = config_text.parse::<toml::Value>().unwrap();

        let path = codex_catalog_path_from_live_snapshot(&config, config_text, directory.path())
            .expect("external pointers remain valid snapshots")
            .expect("marker + external pointer should use managed canonical catalog");
        assert_eq!(
            path,
            directory
                .path()
                .join(crate::codex_config::CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        );
        assert_eq!(
            config
                .get("model_catalog_json")
                .and_then(toml::Value::as_str),
            Some("user-owned-catalog.json")
        );
    }

    #[test]
    fn released_model_picker_preserves_history_normalization_and_rejects_old_model_scopes() {
        let release_core = include_str!("resources/codex_desktop/model_picker_release.js");
        let scope_core = app_server_model_list_scope_core_script();
        let probe = format!(
            r#"
const normalizedCatalogProvider = (value) => typeof value === "string" && value.trim() ? value.trim() : null;
{scope_core}
{release_core}
const client = {{hostId: "local"}};
const before = captureModelListScope("model/list", {{}}, client);
releaseCodexModelPicker("codex_model_router_v2");
releaseCodexModelPicker("unmanaged-next-provider");
JSON.stringify({{
  before: Boolean(before), after: Boolean(captureModelListScope("model/list", {{}}, client)),
  priorResponseAccepted: Boolean(modelListProjectionForScope(before, client, {{}})),
  history: normalizeAppServerRequestParams("thread/list", {{limit: 20}}),
  resume: normalizeAppServerRequestParams("thread/resume", {{threadId: "thread-1"}}),
  released: state.catalogReleased,
}});
"#
        );
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({"modelProvider": "codex_model_router_v2", "catalogAvailable": true}),
            &probe,
        );
        assert_eq!(
            result,
            json!({"before": true, "after": false, "priorResponseAccepted": false,
            "history": {"limit": 20, "modelProviders": []}, "resume": {"threadId": "thread-1", "modelProvider": "unmanaged-next-provider"}, "released": true})
        );
    }

    #[test]
    fn unmanaged_manual_compatibility_still_runs_history_sync_and_installs_request_patch() {
        let script = build_model_picker_unlock_script_with_state(
            &CodexModelCatalogProjection::empty(),
            true,
        );
        assert!(script.contains("if (true) incomingPayload.catalogReleased = true"));
        assert!(script.contains("await installAppServerPatch()"));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(script.contains("if (!state.catalogReleased) patchStatsig()"));
    }

    #[test]
    fn model_list_patch_scope_requires_local_current_provider_and_marks_stale_catalogs() {
        let result = run_model_list_scope_probe(
            json!({
                "modelProvider": "codex_model_router_v2",
                "catalogAvailable": true
            }),
            r#"
const local = {hostId: "local"};
const remote = {hostId: "remote"};
const localParams = {modelProvider: "codex_model_router_v2"};
const localParamsWithoutProvider = {};
const scope = captureModelListScope("model/list", localParams, local);
const scopeWithoutProvider = captureModelListScope("model/list", localParamsWithoutProvider, local);
const remoteScope = captureModelListScope("model/list", localParams, remote);
const missingHostScope = captureModelListScope("model/list", localParams, {});
const localViewScope = captureModelListScope("model/list", localParams, null, true);
const remoteViewScope = captureModelListScope(
  "model/list", {...localParams, hostId: "remote"}, null, true
);
const wrongProviderScope = captureModelListScope(
  "model/list", {modelProvider: "openai"}, local
);
const current = modelListProjectionForScope(scope, local, localParams);
state.catalogProviderEpoch = 1;
const stale = modelListProjectionForScope(scope, local, localParams);
state.payload = {...state.payload, modelProvider: "openrouter"};
const switched = modelListProjectionForScope(scope, local, localParams);
JSON.stringify({
  local: Boolean(scope),
  localWithoutProvider: Boolean(scopeWithoutProvider),
  remote: remoteScope,
  missingHost: missingHostScope,
  localView: Boolean(localViewScope),
  remoteView: remoteViewScope,
  wrongProvider: wrongProviderScope,
  currentUsesUpstreamMetadata: current?.canonicalOnly === false,
  staleUsesCanonicalMetadata: stale?.canonicalOnly === true,
  switched: Boolean(switched),
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "local": true,
                "localWithoutProvider": true,
                "remote": null,
                "missingHost": null,
                "localView": true,
                "remoteView": null,
                "wrongProvider": null,
                "currentUsesUpstreamMetadata": true,
                "staleUsesCanonicalMetadata": true,
                "switched": false
            })
        );
    }

    fn run_model_picker_patch_core_probe(probe: &str) -> serde_json::Value {
        run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "qwen3.6",
                "catalogAvailable": true,
                "modelNames": ["qwen3.6", "deepseek-v4-flash"],
                "models": [
                    {"model": "qwen3.6", "displayName": "Qwen 3.6", "hidden": false},
                    {"model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash", "hidden": false}
                ]
            }),
            probe,
        )
    }

    fn run_catalog_payload_selection_probe(previous: Value, incoming: Value) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const previousPayload = {};\nconst incomingPayload = {};\n{}\nJSON.stringify(selectCatalogPayload(previousPayload, incomingPayload));",
            previous,
            incoming,
            catalog_payload_selection_core_script(),
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute catalog payload selection core");
            serde_json::from_str(&json_text).expect("parse catalog payload selection result")
        })
    }

    fn run_model_list_scope_probe(payload: Value, probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{ payload: {}, catalogProviderEpoch: 0 }};
const currentModelProvider = () => state.payload?.modelProvider || null;
const normalizedCatalogProvider = (value) =>
  typeof value === "string" && value.trim() ? value.trim() : null;
{}
{}
"#,
            payload,
            app_server_model_list_scope_core_script(),
            probe,
        );
        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute model list scope core");
            serde_json::from_str(&json_text).expect("parse model list scope result")
        })
    }

    fn run_model_picker_patch_core_probe_with_payload(
        payload: Value,
        probe: &str,
    ) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const payload = {{ catalogAvailable: true, ...{} }};\nconst state = {{ payload }};\n{}\n{}",
            payload,
            model_picker_patch_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute model picker patch core");
            serde_json::from_str(&json_text).expect("parse model picker patch probe result")
        })
    }

    fn run_guardian_v2_compatibility_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "{}\n{}",
            guardian_v2_compatibility_patch_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute Guardian V2 compatibility core");
            serde_json::from_str(&json_text).expect("parse Guardian V2 compatibility result")
        })
    }

    fn run_app_server_request_normalization_probe_with_payload(
        payload: Value,
        probe: &str,
    ) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            "const payload = {};\nconst state = {{ payload }};\n{}\n{}",
            payload,
            app_server_request_normalization_core_script(),
            probe
        );

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute app-server request normalization core");
            serde_json::from_str(&json_text).expect("parse app-server request normalization result")
        })
    }

    fn run_history_lineage_hydration_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!("{}\n{}", history_lineage_hydration_core_script(), probe);

        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute history lineage hydration core");
            serde_json::from_str(&json_text).expect("parse history lineage hydration result")
        })
    }

    fn run_async_history_lineage_hydration_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!("{}\n{}", history_lineage_hydration_core_script(), probe);
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start async history lineage hydration probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute history lineage hydration job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__historyLineageResult")
                .expect("read async history lineage hydration result");
            serde_json::from_str(&json_text).expect("parse async history lineage hydration result")
        })
    }

    fn run_codex_continuation_probe(probe: &str) -> serde_json::Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let probe = format!(
            r#"
// Simulate the backend's authorized prepare/commit handshake for existing
// client-binding probes; the runtime itself never auto-commits a prepared job.
const runCodexContinuation = async (threadId, recoveryId, model, observedAtMs) => {{
  const started = state.startCodexContinuation(threadId, recoveryId, model, observedAtMs);
  if (!started.started) return {{ submitted: false, reason: started.reason }};
  for (let pending = 0; pending < 256; pending += 1) {{
    const job = state.readCodexContinuationJob(recoveryId);
    if (job?.status === "prepared") state.commitCodexContinuation(recoveryId);
    if (job?.status === "completed") return job;
    await Promise.resolve();
  }}
  throw new Error("The simulated authorized continuation did not finish");
}};
{probe}
"#
        );
        let script = format!(
            r#"
const state = {{}};
const verifiedProbeClient = (value) => {{
  const client = {{ hostId: "local", getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}}, ...value }};
  const original = client.__ccSwitchOriginalSendRequest || client.sendRequest?.bind(client);
  if (typeof original !== "function") return client;
  const wrapper = async (method, params, options) => {{
    rememberCodexUserTurnAction(method, params);
    return original(method, params, options);
  }};
  Object.defineProperty(wrapper, "__ccSwitchRequestHook", {{value: Object.freeze({{client, original, version: "standalone"}})}});
  client.__ccSwitchOriginalSendRequest = original;
  client.sendRequest = wrapper;
  client.__ccSwitchModelRequestPatch = "standalone";
  return client;
}};
Object.defineProperty(state, "appServerClients", {{
  set(clients) {{ this.clients = clients.map(verifiedProbeClient); }},
  get() {{ return this.clients; }},
}});
state.appServerClients = [];
const storage = {{}};
const localStorage = {{
  getItem: (key) => storage[key] || null,
  setItem: (key, value) => {{ storage[key] = value; }},
}};
const installAppServerPatch = async () => {{}};
const recordFailure = () => {{}};
const setTimeout = (callback) => globalThis.__continuationTimer ? globalThis.__continuationTimer(callback) : 1;
const clearTimeout = () => {{}};
{}
{}
{}
"#,
            app_server_module_client_discovery_core_script(),
            codex_continuation_core_script(),
            probe,
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start Codex continuation probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute Codex continuation job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__codexContinuationResult")
                .expect("read Codex continuation probe result");
            serde_json::from_str(&json_text).expect("parse Codex continuation probe result")
        })
    }

    fn run_summary_handoff_probe(probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const installAppServerPatch = async () => {{}};
const recordFailure = () => {{}};
const setTimeout = (callback) => {{ callback(); return 1; }};
const historySyncCalls = [];
const triggerLocalThreadCatalogSync = (options) => {{
  historySyncCalls.push(options);
  state.historySyncPromise ??= new Promise(() => {{}});
  return state.historySyncPromise;
}};
{}
{}
{}
"#,
            model_picker_patch_core_script(),
            summary_handoff_core_script(),
            probe
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start manual summary handoff probe");
        });
        while runtime
            .execute_pending_job()
            .expect("execute manual summary handoff job")
        {}
        context.with(|ctx| {
            let json_text: String = ctx
                .eval("globalThis.__summaryHandoffResult")
                .expect("read manual summary handoff result");
            serde_json::from_str(&json_text).expect("parse manual summary handoff result")
        })
    }

    fn run_request_health_warning_probe(suppressed: bool, setup: &str, probe: &str) -> Value {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const storage = new Map();
const localStorage = {{
  getItem: (key) => storage.get(key) ?? null,
  setItem: (key, value) => storage.set(key, value),
  removeItem: (key) => storage.delete(key),
}};
const timers = new Map();
let nextTimer = 1;
const setTimeout = (callback) => {{ const id = nextTimer++; timers.set(id, callback); return id; }};
const clearTimeout = (id) => timers.delete(id);
class Element {{
  constructor(tag) {{ this.tag = tag; this.children = []; this.style = {{}}; this.attributes = {{}}; }}
  appendChild(child) {{ child.parent = this; this.children.push(child); return child; }}
  append(...children) {{ children.forEach((child) => this.appendChild(child)); }}
  replaceChildren(...children) {{ this.children = []; this.append(...children); }}
  setAttribute(name, value) {{ this.attributes[name] = String(value); }}
  getAttribute(name) {{ return this.attributes[name] ?? null; }}
  remove() {{
    if (this.parent) this.parent.children = this.parent.children.filter((child) => child !== this);
    this.parent = null;
  }}
  querySelectorAll(selector) {{
    const attribute = selector.slice(1, -1);
    return this.children.flatMap((child) => [
      ...(Object.hasOwn(child.attributes, attribute) ? [child] : []),
      ...child.querySelectorAll(selector),
    ]);
  }}
}}
const root = new Element("body");
const document = {{
  body: root,
  documentElement: root,
  createElement: (tag) => new Element(tag),
  getElementById: (id) => {{
    const find = (element) => element.id === id ? element : element.children.map(find).find(Boolean);
    return find(root) || null;
  }},
}};
const warning = {{ token: "pending-review", expiresAtMs: Date.now() + 60000, title: "Request paused" }};
const storageKey = "ccswitch-request-health-warnings-v1";
const containerId = "ccswitch-request-health-warning-container";
{}
{}
{}
"#,
            setup,
            request_health_warning_core_script(suppressed),
            probe
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute Request Health warning overlay");
            serde_json::from_str(&json_text).expect("parse Request Health warning overlay result")
        })
    }

    #[test]
    fn manual_summary_uses_the_runtime_bypass_discriminator() {
        let result = run_summary_handoff_probe(
            r#"
let summaryPrompt = null;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") {
    summaryPrompt = params.input[0].text;
    return { turn: { id: "summary-turn" } };
  }
  return { thread: { id: "source-thread", status: { type: "idle" }, turns: [
    { id: "summary-turn", status: "completed", items: [{ role: "assistant", text: "Handoff summary" }] },
  ] } };
} }];
void runSummarizeSession("source-thread").then((result) => {
  globalThis.__summaryHandoffResult = JSON.stringify({ result, summaryPrompt });
});
"#,
        );
        let prompt = result["summaryPrompt"]
            .as_str()
            .expect("summary turn prompt");
        assert_eq!(prompt, manual_summary_request_prompt());
        assert!(prompt.contains(MANUAL_SUMMARY_REQUEST_MARKER));
        assert!(
            prompt.contains(MANUAL_SUMMARY_REQUEST_INSTRUCTION),
            "the production summary prompt must match the Request Health bypass guard"
        );
        assert_eq!(result["result"]["summary"], "Handoff summary");
    }

    #[test]
    fn manual_summary_waits_for_idle_without_interrupting_source_turn() {
        let result = run_summary_handoff_probe(
            r#"
let reads = 0;
let interrupted = false;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/interrupt") {
    interrupted = true;
    throw new Error("source interruption is not allowed");
  }
  if (method === "turn/start") return { turn: { id: "summary-turn" } };
  reads += 1;
  if (reads === 1) return { thread: { id: "source-thread", status: { type: "active" }, turns: [
    { id: "active-turn", status: "inProgress" },
  ] } };
  return { thread: { id: "source-thread", status: { type: "idle" }, turns: [
    { id: "summary-turn", status: "completed", items: [{ role: "assistant", text: "Handoff summary" }] },
  ] } };
} }];
void runSummarizeSession("source-thread").then((result) => {
  globalThis.__summaryHandoffResult = JSON.stringify({ result, interrupted });
});
"#,
        );
        assert_eq!(result["result"]["summary"], "Handoff summary");
        assert_eq!(result["interrupted"], false);
    }

    #[test]
    fn fresh_summary_handoff_does_not_invent_medium_for_models_without_an_effort() {
        let result = run_summary_handoff_probe(
            r#"
const starts = [];
const source = {
  id: "source-thread",
  projectId: "project",
  cwd: "C:\\repo",
  model: "xiaomi/mimo-v2.6-flash",
  modelProvider: "openrouter",
  status: { type: "idle" },
};
const fresh = {
  id: "fresh-thread",
  projectId: source.projectId,
  cwd: source.cwd,
  model: source.model,
  modelProvider: source.modelProvider,
  name: "Fresh MiMo",
};
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "thread/start") {
    starts.push(params);
    return { thread: fresh };
  }
  if (method === "turn/start") return { turn: { id: "ack-turn" } };
  if (method === "thread/read") {
    const threadId = params.threadId;
    return threadId === source.id
      ? { thread: source }
      : { thread: { ...fresh, turns: [{ id: "ack-turn", status: "completed" }] } };
  }
  throw new Error(`unexpected method ${method}`);
} }];
void runFreshSessionFromSummary("source-thread", "Continue this work").then((result) => {
  globalThis.__summaryHandoffResult = JSON.stringify({ result, starts, historySyncCalls });
});
"#,
        );
        assert_eq!(result["result"]["newThreadId"], "fresh-thread");
        assert_eq!(result["historySyncCalls"], json!([{ "explicit": true }]));
        assert_eq!(result["starts"][0]["model"], "xiaomi/mimo-v2.6-flash");
        assert_eq!(result["starts"][0]["modelProvider"], "openrouter");
        assert_eq!(result["starts"][0]["config"], json!({}));
    }

    #[test]
    fn fresh_summary_handoff_preserves_explicit_supported_efforts_only() {
        let result = run_summary_handoff_probe(
            r#"
const cases = [
  { id: "medium-thread", model: "model-medium", reasoningEffort: "medium" },
  { id: "high-thread", model: "model-high", reasoningEffort: "high" },
  { id: "empty-thread", model: "model-empty", reasoningEffort: "" },
  { id: "invalid-thread", model: "model-invalid", reasoningEffort: "ultra" },
];
const sources = Object.fromEntries(cases.map((item) => [item.id, {
  ...item,
  projectId: "project",
  cwd: "C:\\repo",
  modelProvider: "provider",
  status: { type: "idle" },
}]));
const freshById = new Map();
const starts = [];
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "thread/start") {
    const source = cases.find((item) => item.model === params.model);
    const fresh = {
      ...sources[source.id],
      id: `${source.id}-fresh`,
      name: "Fresh handoff",
    };
    starts.push(params);
    freshById.set(fresh.id, fresh);
    return { thread: fresh };
  }
  if (method === "turn/start") return { turn: { id: "ack-turn" } };
  if (method === "thread/read") {
    if (sources[params.threadId]) return { thread: sources[params.threadId] };
    const fresh = freshById.get(params.threadId);
    return { thread: { ...fresh, turns: [{ id: "ack-turn", status: "completed" }] } };
  }
  throw new Error(`unexpected method ${method}`);
} }];
void (async () => {
  for (const item of cases)
    await runFreshSessionFromSummary(item.id, "Continue this work");
  globalThis.__summaryHandoffResult = JSON.stringify({ starts });
})();
"#,
        );
        let configs = result["starts"]
            .as_array()
            .expect("thread/start calls")
            .iter()
            .map(|start| start["config"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            configs,
            vec![
                json!({ "model_reasoning_effort": "medium" }),
                json!({ "model_reasoning_effort": "high" }),
                json!({}),
                json!({}),
            ]
        );
    }

    #[test]
    fn request_health_warning_overlay_can_enable_after_suppressed_injection() {
        let result = run_request_health_warning_probe(
            true,
            "",
            r#"
state.syncRequestHealthWarnings([warning], false);
JSON.stringify({
  cards: document.getElementById(containerId)?.children.length || 0,
  stored: JSON.parse(localStorage.getItem(storageKey) || "[]").map((item) => item.token),
});
"#,
        );
        assert_eq!(result["cards"], 1);
        assert_eq!(result["stored"], json!(["pending-review"]));
    }

    #[test]
    fn request_health_warning_overlay_disable_clears_and_rejects_stale_updates() {
        let result = run_request_health_warning_probe(
            false,
            "",
            r#"
state.syncRequestHealthWarnings([warning], false);
const staleExpiryCallbacks = [...timers.values()];
state.syncRequestHealthWarnings([], true);
state.syncRequestHealthWarnings([warning]);
for (const callback of staleExpiryCallbacks) callback();
JSON.stringify({
  containerPresent: Boolean(document.getElementById(containerId)),
  stored: localStorage.getItem(storageKey),
  timer: state.requestHealthWarningExpiryTimer,
  scheduledTimers: timers.size,
});
"#,
        );
        assert_eq!(result["containerPresent"], false);
        assert_eq!(result["stored"], Value::Null);
        assert_eq!(result["timer"], Value::Null);
        assert_eq!(result["scheduledTimers"], 0);
    }

    #[test]
    fn request_health_warning_overlay_does_not_restore_storage_after_reenable() {
        let result = run_request_health_warning_probe(
            true,
            "localStorage.setItem(storageKey, JSON.stringify([warning]));",
            r#"
state.syncRequestHealthWarnings([], false);
JSON.stringify({
  containerPresent: Boolean(document.getElementById(containerId)),
  stored: localStorage.getItem(storageKey),
});
"#,
        );
        assert_eq!(result["containerPresent"], false);
        assert_eq!(result["stored"], Value::Null);
    }

    #[test]
    fn terminal_error_policy_renderer_and_rust_share_contract() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/terminalErrorPolicy.json"
        ))
        .expect("parse shared terminal-error fixtures");
        let cases_json = serde_json::to_string(&cases).expect("encode terminal-error fixtures");
        let result = run_codex_continuation_probe(&format!(
            r#"
const cases = {cases_json};
globalThis.__codexContinuationResult = JSON.stringify(cases.map((testCase) => {{
  const disposition = classifyCodexContinuationThread({{
    id: "exact-thread", model: "request-model",
    turns: [{{ id: "failed-turn", status: "failed", error: testCase.error }}],
  }}, "exact-thread", "request-model");
  return {{
    ready: disposition.ready,
    code: codexContinuationTerminalErrorCode(testCase.event, {{ error: testCase.error }}),
  }};
}}));
"#,
        ));
        for (case, renderer) in cases.iter().zip(result.as_array().unwrap()) {
            let backend = crate::proxy::providers::codex_terminal::terminal_error_code(
                case["event"].as_str().unwrap(),
                &json!({ "error": case["error"] }),
            );
            assert_eq!(backend, case["expectedCode"].as_str(), "{}", case["name"]);
            assert_eq!(
                renderer["code"].as_str(),
                backend,
                "renderer and backend categories disagree: {}",
                case["name"],
            );
            assert_eq!(
                renderer["ready"],
                backend.is_none(),
                "renderer and backend disagree: {}",
                case["name"],
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_requires_exact_model_before_cdp_discovery() {
        for model in ["", "  ", "unknown", " UNKNOWN "] {
            let result = submit_codex_continuation(
                "exact-thread",
                "model-binding-regression",
                model,
                1000,
                None,
                |_| panic!("invalid models must be rejected before authorization or CDP discovery"),
            )
            .await
            .expect_err("missing model must fail closed");
            assert_eq!(result, "The interrupted Codex model is required");
        }
    }

    #[test]
    fn codex_continuation_targets_only_the_exact_failed_thread_without_picker_overrides() {
        let result = run_codex_continuation_probe(
            r#"
const calls = [];
const failed = { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [{ id: "failed-turn", status: "failed", error: { message: "server overloaded" } }] };
state.appServerClients = [
  { sendRequest: async () => ({ thread: { ...failed, id: "wrong-thread" } }) },
  {
    sendRequest: async () => { throw new Error("the picker wrapper must not be called"); },
    __ccSwitchOriginalSendRequest: async (method, params) => {
      calls.push({ method, params });
      if (method === "thread/read") {
        if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
        return { thread: { ...failed, turns: [] } };
      }
      if (method === "thread/turns/list") {
        return { data: failed.turns.map((turn) => ({ ...turn, items: [], itemsView: "notLoaded" })), nextCursor: null };
      }
      if (method === "turn/start") return { turn: { id: "continue-turn" } };
      throw new Error("Unexpected recovery RPC");
    },
  },
];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, calls });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(
            result["calls"],
            json!([
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "thread/read", "params": { "threadId": "exact-thread", "includeTurns": false } },
                { "method": "thread/turns/list", "params": { "threadId": "exact-thread", "cursor": null, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded" } },
                { "method": "turn/start", "params": { "threadId": "exact-thread", "input": [{ "type": "text", "text": "continue" }] } },
            ])
        );
    }

    #[tokio::test]
    async fn codex_continuation_rechecks_authorization_after_cdp_connection() {
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind simulated CDP server");
        let address = listener.local_addr().unwrap();
        let authorized = Arc::new(AtomicBool::new(true));
        let authorization_stages = Arc::new(Mutex::new(Vec::new()));
        let checked_stages = authorization_stages.clone();
        let server_authorized = authorized.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let enabled = socket.next().await.unwrap().unwrap();
            let enabled: Value = serde_json::from_str(enabled.to_text().unwrap()).unwrap();
            assert_eq!(enabled["method"], "Runtime.enable");
            server_authorized.store(false, Ordering::Release);
            socket
                .send(Message::Text(
                    json!({"id": enabled["id"], "result": {}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            match tokio::time::timeout(Duration::from_millis(250), socket.next()).await {
                Ok(Some(Ok(Message::Text(message)))) => {
                    let message: Value = serde_json::from_str(&message).unwrap();
                    message["method"].as_str().map(str::to_string)
                }
                _ => None,
            }
        });
        let result = evaluate_cdp_expression_if_authorized(
            &format!("ws://{address}"),
            "state.commitCodexContinuation('simulated-recovery')",
            &move |final_commit| {
                checked_stages.lock().unwrap().push(final_commit);
                authorized.load(Ordering::Acquire)
            },
        )
        .await
        .expect("inspect simulated authorization boundary");
        assert!(result.is_none());
        assert_eq!(server.await.unwrap(), None);
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
    }

    #[test]
    fn codex_continuation_bridge_checks_runtime_identity_before_every_operation() {
        let start = codex_continuation_bridge_script(
            "startCodexContinuation",
            "'exact-thread', 'isolated-recovery', 'request-model', 1000",
        );
        let poll =
            codex_continuation_bridge_script("readCodexContinuationJob", "'isolated-recovery'");
        let confirm =
            codex_continuation_bridge_script("confirmCodexContinuation", "'isolated-recovery'");
        let commit =
            codex_continuation_bridge_script("commitCodexContinuation", "'isolated-recovery'");
        let cancel =
            codex_continuation_bridge_script("cancelCodexContinuation", "'isolated-recovery'");
        let proxy_turns = json!([{
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "observedAtMs": 1000,
        }]);
        let collect = codex_native_usage_limit_collect_script(&proxy_turns.to_string(), None);
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let script = format!(
            r#"
const window = {{}};
const calls = [];
const operations = [() => {start}, () => {poll}, () => {confirm}, () => {commit}, () => {cancel}, () => {collect}];
const missing = operations.map((operation) => operation());
const state = {{rendererRuntimeFingerprint: 'stale-runtime'}};
for (const method of ['startCodexContinuation', 'readCodexContinuationJob', 'confirmCodexContinuation', 'commitCodexContinuation', 'cancelCodexContinuation', 'collectCodexNativeUsageLimitCandidates']) {{
  state[method] = function(...args) {{ calls.push({{method, args, bound: this === state}}); return {{accepted: true}}; }};
}}
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const stale = operations.map((operation) => operation());
const staleCalls = calls.length;
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
const current = operations.map((operation) => operation());
state.rendererRuntimeFingerprint = 'replaced-after-preparation';
const replaced = [operations[1](), operations[2](), operations[3](), operations[5]()];
const replacedCalls = calls.length;
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
const inheritedState = Object.create(state);
inheritedState.rendererRuntimeFingerprint = {runtime_fingerprint:?};
window[{MODEL_PICKER_PATCH_KEY:?}] = inheritedState;
const inherited = operations.map((operation) => operation());
JSON.stringify({{missing, stale, staleCalls, current, replaced, replacedCalls, inherited, calls}});
"#
        );
        let runtime = rquickjs::Runtime::new().expect("create bridge JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create bridge JavaScript context");
        context.with(|ctx| {
            let encoded: String = ctx.eval(script).expect("execute generated continuation bridges");
            let result: Value = serde_json::from_str(&encoded).unwrap();
            for category in ["missing", "stale", "replaced", "inherited"] {
                for unavailable in result[category].as_array().unwrap() {
                    assert_eq!(
                        unavailable,
                        &json!({
                            "started": false, "status": "unavailable",
                            "reason": "Codex compatibility layer is not ready"
                        }),
                        "{category} runtime must not invoke a continuation method"
                    );
                }
            }
            assert_eq!(result["staleCalls"], 0);
            assert_eq!(result["replacedCalls"], 6);
            assert_eq!(
                result["current"],
                json!([
                    {"accepted": true}, {"accepted": true}, {"accepted": true},
                    {"accepted": true}, {"accepted": true}, {"accepted": true}
                ])
            );
            assert_eq!(
                result["calls"],
                json!([
                    {"method": "startCodexContinuation", "args": ["exact-thread", "isolated-recovery", "request-model", 1000], "bound": true},
                    {"method": "readCodexContinuationJob", "args": ["isolated-recovery"], "bound": true},
                    {"method": "confirmCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "commitCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "cancelCodexContinuation", "args": ["isolated-recovery"], "bound": true},
                    {"method": "collectCodexNativeUsageLimitCandidates", "args": [proxy_turns, null], "bound": true}
                ])
            );
        });
    }

    async fn codex_continuation_test_targets(
        responses: Vec<Value>,
    ) -> (
        Vec<CdpTarget>,
        u16,
        std::sync::Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        codex_continuation_test_targets_with_evaluations(
            responses
                .into_iter()
                .map(|value| Some(json!({"result": {"value": value}})))
                .collect(),
        )
        .await
    }

    async fn codex_continuation_test_targets_with_evaluations(
        responses: Vec<Option<Value>>,
    ) -> (
        Vec<CdpTarget>,
        u16,
        std::sync::Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind isolated continuation CDP server");
        let address = listener.local_addr().unwrap();
        let expressions = std::sync::Arc::new(Mutex::new(Vec::new()));
        let recorded = expressions.clone();
        let server = tokio::spawn(async move {
            let mut responses = std::collections::VecDeque::from(responses);
            while let Some(response) = responses.pop_front() {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                for method in ["Runtime.enable", "Runtime.evaluate"] {
                    let command = socket.next().await;
                    if method == "Runtime.evaluate"
                        && response.as_ref().is_some_and(|response| {
                            response
                                .get("expectAuthorizationRefusal")
                                .and_then(Value::as_bool)
                                == Some(true)
                        })
                    {
                        assert!(
                            !matches!(command, Some(Ok(Message::Text(_)))),
                            "revoked authorization must not send Runtime.evaluate"
                        );
                        break;
                    }
                    let command = command.unwrap().unwrap();
                    let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
                    assert_eq!(command["method"], method);
                    let result = if method == "Runtime.evaluate" {
                        recorded.lock().unwrap().push(
                            command["params"]["expression"]
                                .as_str()
                                .unwrap()
                                .to_string(),
                        );
                        let Some(response) = response.as_ref() else {
                            socket
                                .close(None)
                                .await
                                .expect("close simulated CDP websocket");
                            let peer_close =
                                tokio::time::timeout(Duration::from_secs(1), socket.next())
                                    .await
                                    .expect("peer must acknowledge the simulated close");
                            assert!(
                                matches!(peer_close, Some(Ok(Message::Close(_))) | None),
                                "unexpected simulated close acknowledgement: {peer_close:?}"
                            );
                            break;
                        };
                        if let Some(millis) = response
                            .get("advanceTimeMillis")
                            .and_then(Value::as_u64)
                            .filter(|millis| *millis > 0)
                        {
                            // Advance only during a scripted evaluation. Let the
                            // clock run normally while loopback I/O is pending.
                            tokio::time::pause();
                            tokio::time::advance(Duration::from_millis(millis)).await;
                            tokio::time::resume();
                        }
                        response.clone()
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .unwrap();
                    if let Some(millis) = result
                        .get("advanceAfterReplyMillis")
                        .and_then(Value::as_u64)
                    {
                        // Send the last status before expiring its job deadline.
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_millis(millis)).await;
                        tokio::time::resume();
                    }
                }
            }
        });
        let targets = ["unready-renderer", "ready-renderer"]
            .into_iter()
            .map(|id| CdpTarget {
                id: id.to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "codex://desktop".to_string(),
                web_socket_debugger_url: Some(format!("ws://{address}")),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            })
            .collect();
        (targets, address.port(), expressions, server)
    }

    #[test]
    fn codex_continuation_bridge_serializes_optional_exact_aggressive_turn() {
        let script = |expected_turn_id| {
            codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                Some("request-model"),
                1000,
                CodexContinuationIntent::Aggressive { expected_turn_id },
            )
        };

        let (unbound, _) = script(None).unwrap();
        assert!(unbound.contains(r#""startCodexContinuation""#));
        assert!(unbound.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", "request-model", 1000)"#
        ));
        let (bound, _) = script(Some(r#"failed"\turn"#)).unwrap();
        assert!(bound.contains(r#""startCodexContinuation""#));
        assert!(bound.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", "request-model", 1000, "failed\"\\turn")"#
        ));

        let too_long = "x".repeat(257);
        for turn_id in [
            "",
            " failed-turn",
            "failed-turn ",
            "failed\nturn",
            too_long.as_str(),
        ] {
            assert_eq!(
                script(Some(turn_id)).unwrap_err(),
                "An exact interrupted Codex turn id is required"
            );
        }
    }

    #[test]
    fn codex_continuation_bridge_allows_null_model_only_for_native_usage_limits() {
        let (script, recovery_id) = codex_continuation_start_script(
            "exact-thread",
            "exact-recovery",
            None,
            1000,
            CodexContinuationIntent::UsageLimit {
                expected_turn_id: "failed-turn",
                evidence: CodexRibbonEvidence::NativeUsageLimit,
            },
        )
        .unwrap();
        assert_eq!(recovery_id, r#""exact-recovery""#);
        assert!(script.contains("\"startCodexUsageLimitContinuation\""));
        assert!(script.contains(
            r#"operation.call(state, "exact-thread", "exact-recovery", null, 1000, "failed-turn", true, false)"#
        ));

        for intent in [
            CodexContinuationIntent::Aggressive {
                expected_turn_id: None,
            },
            CodexContinuationIntent::UsageLimit {
                expected_turn_id: "failed-turn",
                evidence: CodexRibbonEvidence::ProxyWithNativeModel,
            },
        ] {
            let missing_model = codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                None,
                1000,
                intent,
            );
            assert_eq!(
                missing_model.unwrap_err(),
                "The interrupted Codex model is required"
            );
            let (script, _) = codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                Some(" request-model "),
                1000,
                intent,
            )
            .unwrap();
            assert!(script.contains(r#""exact-thread", "exact-recovery", "request-model", 1000"#));
        }
    }

    #[test]
    fn only_the_exact_proxy_request_model_enables_missing_native_model_on_the_bridge() {
        let script = |expected_model, evidence| {
            codex_continuation_start_script(
                "exact-thread",
                "exact-recovery",
                expected_model,
                1000,
                CodexContinuationIntent::UsageLimit {
                    expected_turn_id: "failed-turn",
                    evidence,
                },
            )
        };
        for (evidence, flags) in [
            (CodexRibbonEvidence::NativeUsageLimit, "true, false"),
            (CodexRibbonEvidence::ProxyWithNativeModel, "false, false"),
            (CodexRibbonEvidence::ProxyWithRequestModel, "false, true"),
        ] {
            let (script, _) = script(Some("router/gpt-test"), evidence).unwrap();
            assert!(script.contains(&format!(
                r#"operation.call(state, "exact-thread", "exact-recovery", "router/gpt-test", 1000, "failed-turn", {flags})"#
            )));
        }
        for model in [None, Some("unknown"), Some("https://example.invalid")] {
            assert!(script(model, CodexRibbonEvidence::ProxyWithRequestModel).is_err());
        }
    }

    #[tokio::test]
    async fn codex_usage_limit_continuation_keeps_a_deferred_turn_unsubmitted() {
        let (targets, port, _, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "usageLimitDeferred": true
            }),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-usage-limit-continuation",
            "\"isolated-recovery\"",
            &|_| panic!("a deferred turn cannot be authorized"),
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let result = result.unwrap().unwrap();
        assert!(result.usage_limit_deferred);
        assert!(!result.submitted);
        assert!(!result.mutation_attempted);
        assert!(result.turn_id.is_none());
    }

    #[tokio::test]
    async fn native_usage_limit_collection_retries_after_bridge_install() {
        let scan_id = Uuid::parse_str("82c73e1b-d347-422c-9f50-85b071b0152c").unwrap();
        let candidate = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let (targets, _, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({
                    "result": {"value": {"status": "unavailable"}}
                })),
                Some(json!({"result": {"value": null}})),
                Some(json!({
                    "result": {"value": {
                        "complete": true,
                        "candidates": [&candidate]
                    }}
                })),
            ])
            .await;
        let websocket_url = targets[0]
            .web_socket_debugger_url
            .as_deref()
            .expect("test target must expose a websocket URL");

        let snapshot =
            collect_native_usage_limit_candidates(websocket_url, "[]", Some(scan_id), &|_| true)
                .await
                .expect("bridge retry must return the recovered snapshot");
        server.abort();

        assert!(snapshot.complete);
        assert_eq!(snapshot.candidates.len(), 1);
        assert_eq!(
            snapshot.candidates[0],
            ObservedUsageLimitTurn::deserialize(&candidate).unwrap()
        );
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 3);
        assert!(expressions[0].contains(NATIVE_USAGE_LIMIT_COLLECT_METHOD));
        assert!(expressions[0].contains(&format!(r#"operation.call(state, [], "{scan_id}")"#)));
        assert!(expressions[1].contains("rendererRuntimeFingerprint"));
        assert!(expressions[1].contains("runPromise"));
        assert_eq!(expressions[2], expressions[0]);
    }

    #[test]
    fn native_usage_limit_collection_accepts_only_valid_observations() {
        let candidate = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let mut invalid_model = candidate.clone();
        invalid_model["model"] = json!("unknown");
        let mut invalid_time = candidate.clone();
        invalid_time["observedAtMs"] = json!(0);
        let mut invalid_id = candidate.clone();
        invalid_id["threadId"] = json!("x".repeat(257));
        let evaluation = json!({"result": {"result": {"value": {
            "complete": true,
            "candidates": [&candidate, invalid_model, invalid_time, invalid_id, {"threadId": "incomplete"}]
        }}}});
        let observations = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
        assert!(!observations.complete);
        assert_eq!(
            observations.candidates,
            vec![ObservedUsageLimitTurn::deserialize(&candidate).unwrap()]
        );
    }

    #[test]
    fn native_usage_limit_collection_distinguishes_empty_from_unavailable() {
        let evaluation = |value: Value| json!({"result": {"result": {"value": value}}});
        for complete in [true, false] {
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&evaluation(json!({
                    "complete": complete,
                    "candidates": []
                }))),
                Some(NativeUsageLimitSnapshot {
                    complete,
                    ..Default::default()
                })
            );
        }
        for unavailable in [
            Value::Null,
            json!({"status": "unavailable"}),
            json!({"candidates": []}),
        ] {
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&evaluation(unavailable)),
                None
            );
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_unready_turns() {
        let unready = json!({
            "threadId": "main-thread",
            "turnId": "failed-turn",
            "readAtMs": 1500,
        });
        let expected = UnreadyUsageLimitTurn::deserialize(&unready).unwrap();
        let evaluate = |complete: bool, unready_turns: Value| {
            native_usage_limit_candidates_from_evaluation(&json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "unreadyTurns": unready_turns,
            }}}}))
            .unwrap()
        };
        for complete in [false, true] {
            let snapshot = evaluate(complete, json!([&unready]));
            assert_eq!(snapshot.unready_turns, vec![expected.clone()]);
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);

            let malformed = json!({ "threadId": "main-thread", "turnId": " ", "readAtMs": 0 });
            let snapshot = evaluate(complete, json!([&unready, malformed]));
            assert_eq!(snapshot.unready_turns, vec![expected.clone()]);
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_manual_turns() {
        let interrupted = json!({
            "threadId": "main-thread",
            "turnId": "interrupted-turn",
            "readAtMs": 1500,
        });
        let malformed = json!({
            "threadId": "main-thread",
            "turnId": "interrupted-turn",
            "readAtMs": 0,
        });
        let expected = UnreadyUsageLimitTurn::deserialize(&interrupted).unwrap();
        for field in ["interruptedTurns", "unloadedFailureTurns"] {
            for complete in [false, true] {
                for (receipts, expected_turns, valid) in [
                    (json!([&interrupted]), vec![expected.clone()], true),
                    (
                        json!([&interrupted, &malformed]),
                        vec![expected.clone()],
                        false,
                    ),
                    (json!({ "turns": [&interrupted] }), Vec::new(), false),
                ] {
                    let snapshot = native_usage_limit_candidates_from_evaluation(&json!({
                        "result": { "result": { "value": {
                            "complete": complete,
                            "scanInProgress": !complete,
                            "candidates": [],
                            (field): receipts,
                        } } }
                    }))
                    .unwrap();
                    if field == "interruptedTurns" {
                        assert_eq!(snapshot.interrupted_turns, expected_turns);
                        assert!(snapshot.unloaded_failure_turns.is_empty());
                    } else {
                        assert_eq!(snapshot.unloaded_failure_turns, expected_turns);
                        assert!(snapshot.interrupted_turns.is_empty());
                    }
                    assert!(snapshot.candidates.is_empty());
                    assert_eq!(snapshot.complete, complete && valid);
                    assert_eq!(snapshot.scan_in_progress, !complete && valid);
                }
            }
        }
    }

    #[test]
    fn native_usage_limit_collection_accepts_progress_only_from_valid_partial_snapshots() {
        for (complete, progress, candidates, expected) in [
            (false, json!(true), json!([]), true),
            (true, json!(true), json!([]), false),
            (false, json!(false), json!([]), false),
            (false, json!("true"), json!([]), false),
            (
                false,
                json!(true),
                json!([{"threadId": "incomplete"}]),
                false,
            ),
        ] {
            let evaluation = json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": progress,
                "candidates": candidates,
            }}}});
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
            assert_eq!(snapshot.scan_in_progress, expected);
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_thread_conflicts_in_partial_snapshots() {
        let evaluation = |complete, conflicts: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": [{
                    "threadId": "other-thread",
                    "turnId": "failed-turn",
                    "model": "request-model",
                    "observedAtMs": 1000,
                }],
                "conflictingThreadIds": conflicts,
            }}}})
        };
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!(["shared-thread"]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.conflicting_thread_ids, vec!["shared-thread"]);
            assert_eq!(snapshot.candidates.len(), 1);
        }

        let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
            true,
            json!([
                "shared-thread",
                "",
                " padded-id",
                "x".repeat(257),
                "tab\tid",
                42
            ]),
        ))
        .unwrap();
        assert!(!snapshot.complete);
        assert_eq!(snapshot.conflicting_thread_ids, vec!["shared-thread"]);
        assert_eq!(snapshot.candidates.len(), 1);

        let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
            true,
            json!("shared-thread"),
        ))
        .unwrap();
        assert!(!snapshot.complete);
        assert!(snapshot.conflicting_thread_ids.is_empty());
        assert_eq!(snapshot.candidates.len(), 1);
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_stale_proxy_turns() {
        let stale_turn = json!({
            "threadId": "exact-thread",
            "turnId": "failed-turn",
            "observedAtMs": 1000,
        });
        let expected = ProxyUsageLimitTurn::deserialize(&stale_turn).unwrap();
        let evaluation = |complete: bool, stale_proxy_turns: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "staleProxyTurns": stale_proxy_turns,
            }}}})
        };
        for complete in [true, false] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([&stale_turn]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);
            assert_eq!(snapshot.stale_proxy_turns, vec![expected.clone()]);
        }

        let mixed_turns = json!([
            &stale_turn,
            {"threadId": "", "turnId": "failed-turn", "observedAtMs": 1000},
            {"threadId": "exact-thread", "turnId": " padded-id", "observedAtMs": 1000},
            {"threadId": "exact-thread", "turnId": "failed-turn", "observedAtMs": 0},
            {"threadId": "exact-thread", "turnId": "failed-turn"}
        ]);
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                mixed_turns.clone(),
            ))
            .unwrap();
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
            assert_eq!(snapshot.stale_proxy_turns, vec![expected.clone()]);

            let malformed = evaluation(complete, stale_turn.clone());
            assert_eq!(
                native_usage_limit_candidates_from_evaluation(&malformed),
                None
            );
        }
    }

    #[test]
    fn native_usage_limit_collection_validates_exact_proxy_blocker_receipts() {
        let blocked = ProxyUsageLimitTurn {
            thread_id: "blocked-thread".into(),
            turn_id: "blocked-turn".into(),
            observed_at_ms: 1000,
        };
        let parse = |complete, receipts: Value| {
            native_usage_limit_candidates_from_evaluation(&json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": [],
                "blockedProxyTurns": receipts,
            }}}}))
        };
        for complete in [true, false] {
            let result = parse(complete, json!([&blocked])).unwrap();
            assert_eq!(result.complete, complete);
            assert_eq!(result.blocked_proxy_turns, vec![blocked.clone()]);
            assert!(result.stale_proxy_turns.is_empty());
        }

        let invalid =
            json!({"threadId": "blocked-thread", "turnId": "blocked-turn", "observedAtMs": 0});
        let result = parse(true, json!([&blocked, &invalid])).unwrap();
        assert!(!result.complete);
        assert_eq!(result.blocked_proxy_turns, vec![blocked]);
        assert_eq!(parse(true, invalid), None);
    }

    #[test]
    fn native_usage_limit_collection_validates_completion_and_absence_receipts() {
        let completed = ProxyUsageLimitTurn {
            thread_id: "completed-thread".into(),
            turn_id: "completed-turn".into(),
            observed_at_ms: 1000,
        };
        let unlisted = ProxyUsageLimitTurn {
            thread_id: "unlisted-thread".into(),
            turn_id: "unlisted-turn".into(),
            observed_at_ms: 2000,
        };
        let mut snapshot = json!({
            "complete": true,
            "candidates": [],
            "completedProxyTurns": [&completed],
            "unlistedProxyTurns": [&unlisted],
        });
        let parse = |snapshot: &Value| {
            native_usage_limit_candidates_from_evaluation(
                &json!({"result": {"result": {"value": snapshot}}}),
            )
        };
        let parsed = parse(&snapshot).unwrap();
        assert!(parsed.complete);
        assert_eq!(parsed.completed_proxy_turns, vec![completed]);
        assert_eq!(parsed.unlisted_proxy_turns, vec![unlisted]);
        assert!(parsed.stale_proxy_turns.is_empty());

        snapshot["completedProxyTurns"][0]["observedAtMs"] = json!(0);
        let parsed = parse(&snapshot).unwrap();
        assert!(!parsed.complete);
        assert!(parsed.completed_proxy_turns.is_empty());

        snapshot["unlistedProxyTurns"] = json!({"threadId": "unlisted-thread"});
        assert_eq!(parse(&snapshot), None);
    }

    #[test]
    fn native_usage_limit_collection_validates_main_chat_proxy_turns() {
        let confirmed_turn = json!({
            "threadId": "main-thread",
            "turnId": "failed-turn",
            "model": "request-model",
            "observedAtMs": 1000,
        });
        let expected = ObservedUsageLimitTurn::deserialize(&confirmed_turn).unwrap();
        let evaluation = |complete: bool, confirmations: Value| {
            json!({"result": {"result": {"value": {
                "complete": complete,
                "scanInProgress": !complete,
                "candidates": [],
                "mainChatProxyTurns": confirmations,
            }}}})
        };
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([&confirmed_turn]),
            ))
            .unwrap();
            assert_eq!(snapshot.complete, complete);
            assert_eq!(snapshot.scan_in_progress, !complete);
            assert!(snapshot.candidates.is_empty());
            assert_eq!(snapshot.main_chat_proxy_turns, vec![expected.clone()]);
        }

        let mut unknown_model = confirmed_turn.clone();
        unknown_model["model"] = json!("unknown");
        let mut null_model = confirmed_turn.clone();
        null_model["model"] = Value::Null;
        let mut missing_model = confirmed_turn.clone();
        missing_model.as_object_mut().unwrap().remove("model");
        let mut invalid_id = confirmed_turn.clone();
        invalid_id["turnId"] = json!(" padded-id");
        let mut invalid_time = confirmed_turn.clone();
        invalid_time["observedAtMs"] = json!(0);
        for complete in [false, true] {
            let snapshot = native_usage_limit_candidates_from_evaluation(&evaluation(
                complete,
                json!([
                    &confirmed_turn,
                    &unknown_model,
                    &null_model,
                    &missing_model,
                    &invalid_id,
                    &invalid_time
                ]),
            ))
            .unwrap();
            assert!(!snapshot.complete);
            assert!(!snapshot.scan_in_progress);
            assert_eq!(snapshot.main_chat_proxy_turns, vec![expected.clone()]);
        }

        let snapshot =
            native_usage_limit_candidates_from_evaluation(&evaluation(true, confirmed_turn))
                .unwrap();
        assert!(!snapshot.complete);
        assert!(snapshot.main_chat_proxy_turns.is_empty());
    }

    #[test]
    fn native_usage_limit_collection_keeps_every_valid_session() {
        let candidates: Vec<_> = (0..70)
            .map(|index| {
                json!({
                    "threadId": format!("thread-{index}"),
                    "turnId": format!("turn-{index}"),
                    "model": "request-model",
                    "observedAtMs": 1000,
                })
            })
            .collect();
        let last = ObservedUsageLimitTurn::deserialize(candidates.last().unwrap()).unwrap();
        for complete in [true, false] {
            let evaluation = json!({"result": {"result": {"value": {
                "complete": complete,
                "candidates": &candidates
            }}}});
            let observations = native_usage_limit_candidates_from_evaluation(&evaluation).unwrap();
            assert_eq!(observations.complete, complete);
            assert_eq!(observations.candidates.len(), 70);
            assert_eq!(observations.candidates.last(), Some(&last));
        }
    }

    #[test]
    fn native_usage_limit_install_recovers_reload_and_preserves_current_full_bridge() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let recovery_runtime = format!(
            r#"(() => {{
              installations++;
              window[patchKey] = {{rendererRuntimeFingerprint: "current",
                recoveryOnly: true, {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
            }})()"#,
        );
        let install = guarded_codex_native_recovery_install_script("current", &recovery_runtime);
        context.with(|ctx| {
            let counts: Vec<u8> = ctx
                .eval(format!(
                    r#"const window = {{}};
                    const patchKey = {MODEL_PICKER_PATCH_KEY:?};
                    let installations = 0;
                    const counts = [];
                    {install};
                    counts.push(installations);
                    {install};
                    counts.push(installations);
                    delete window[patchKey];
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "current",
                      {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "current", runPromise: {{}}}};
                    {install};
                    counts.push(installations);
                    window[patchKey] = {{rendererRuntimeFingerprint: "stale",
                      {NATIVE_USAGE_LIMIT_COLLECT_METHOD}() {{ return []; }}}};
                    {install};
                    counts.push(installations);
                    counts;"#,
                ))
                .expect("run the guarded renderer install against each state");
            assert_eq!(counts, [1, 1, 2, 2, 2, 3]);
        });
    }

    #[tokio::test]
    async fn codex_continuation_tries_ready_renderer_after_client_discovery_failure() {
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({"cancelled": true, "mutationAttempted": false}),
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({
                "status": "completed", "submitted": true, "mutationAttempted": true,
                "turnId": "continued-turn",
                "reason": "Continuation submitted to the interrupted Codex thread"
            }),
        ])
        .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorization_stages.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await;
        server.abort();
        let result = result.unwrap().expect("a ready renderer must submit");
        assert!(
            result.submitted,
            "unready renderer must not starve a ready one"
        );
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
        assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        assert_eq!(
            diagnostics,
            vec!["target unready-renderer: Codex Desktop request client was not found"]
        );
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 9);
        assert_eq!(
            expressions
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn usage_limit_continuation_tries_ready_renderer_after_unavailable_read() {
        for during_confirmation in [false, true] {
            let mut replies = vec![json!({"started": true})];
            if during_confirmation {
                replies.extend([json!({"status": "prepared"}), json!({"started": true})]);
            }
            replies.extend([
                json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
                }),
                json!({"cancelled": true, "mutationAttempted": false}),
                json!({"started": true}),
                json!({"status": "prepared"}),
                json!({"started": true}),
                json!({"status": "confirmed"}),
                json!({"started": true}),
                json!({
                "status": "completed", "submitted": true, "mutationAttempted": true,
                "turnId": "continued-turn"
                }),
            ]);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(replies).await;
            let authorization_stages = Mutex::new(Vec::new());
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-usage-limit-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    true
                },
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().expect("a ready renderer must submit");
            assert!(result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap();
            let confirmation_calls = if during_confirmation { 2 } else { 0 };
            assert_eq!(expressions.len(), 9 + confirmation_calls);
            assert!(expressions[2 + confirmation_calls].contains("cancelCodexContinuation"));
            assert_eq!(
                expressions
                    .iter()
                    .filter(|expression| expression.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_never_falls_through_a_stop_or_uncertain_mutation() {
        for completed in [
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": true,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": true,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "AutoRecovery", "usageLimitDeferred": true,
                "usageLimitReadUnavailable": true,
                "reason": "Codex thread/read timed out"
            }),
            json!({
                "status": "completed", "submitted": false,
                "reason": "Codex Desktop request client was not found"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The user changed or stopped the Codex thread before continuation"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The interrupted Codex thread is still active"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "intent": "UsageLimitResume", "usageLimitDeferred": true,
                "reason": "The usage-limited Codex turn is still active"
            }),
            json!({
                "status": "completed", "submitted": false, "mutationAttempted": false,
                "reason": "The latest Codex turn needs a user action"
            }),
        ] {
            let expected_mutation = completed["mutationAttempted"].as_bool().unwrap_or(false);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(vec![json!({"started": true}), completed]).await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| panic!("a stopped preparation must not authorize a mutation"),
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().expect("preserve the first stop decision");
            assert!(!result.submitted);
            assert_eq!(result.mutation_attempted, expected_mutation);
            assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn codex_continuation_preserves_uncertainty_when_runtime_is_lost_after_commit() {
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({
                "started": false, "status": "unavailable",
                "reason": "Codex compatibility layer is not ready"
            }),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|_| true,
            &mut Vec::new(),
        )
        .await;
        server.abort();
        assert!(result.unwrap_err().contains("result is uncertain"));
        let expressions = expressions.lock().unwrap();
        assert_eq!(expressions.len(), 6);
        assert_eq!(
            expressions
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn codex_continuation_advances_after_precommit_transport_or_evaluation_failure() {
        for (phase, failure) in [
            ("start", None),
            (
                "start",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("poll", None),
            (
                "poll",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("confirm", None),
            (
                "confirm",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
            ("confirmed_poll", None),
            (
                "confirmed_poll",
                Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
            ),
        ] {
            let mut evaluations = Vec::new();
            if phase != "start" {
                evaluations.push(Some(json!({"result": {"value": {"started": true}}})));
            }
            if matches!(phase, "confirm" | "confirmed_poll") {
                evaluations.push(Some(json!({"result": {"value": {"status": "prepared"}}})));
            }
            if phase == "confirmed_poll" {
                evaluations.push(Some(json!({"result": {"value": {"started": true}}})));
            }
            let read_only_prefix_len = evaluations.len();
            evaluations.push(failure);
            evaluations.push(Some(
                json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}}),
            ));
            evaluations.extend([
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {
                    "status": "completed", "submitted": true, "mutationAttempted": true,
                    "turnId": "continued-turn",
                    "reason": "Continuation submitted to the interrupted Codex thread"
                }}})),
            ]);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets_with_evaluations(evaluations).await;
            let authorization_stages = Mutex::new(Vec::new());
            let mut diagnostics = Vec::new();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|final_commit| {
                        authorization_stages.lock().unwrap().push(final_commit);
                        true
                    },
                    &mut diagnostics,
                ),
            )
            .await;
            server.abort();
            let result = result
                .expect("a failed read-only renderer must not consume the readiness deadline")
                .expect("read-only CDP failures must advance to another renderer")
                .expect("the second renderer must be ready");
            assert!(
                result.submitted,
                "{phase} failure must not starve a ready renderer"
            );
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            assert_eq!(diagnostics.len(), 1);
            assert!(diagnostics[0].starts_with("target unready-renderer:"));
            let expressions = expressions.lock().unwrap();
            assert_eq!(expressions.len(), read_only_prefix_len + 8);
            assert_eq!(
                expressions
                    .iter()
                    .filter(|expression| expression.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_never_reuses_an_inherited_final_confirmation() {
        for inherited_statuses in [vec!["confirmed"], vec!["confirming", "confirmed"]] {
            let mut responses = vec![json!({"started": true})];
            responses.extend(
                inherited_statuses
                    .iter()
                    .map(|status| json!({"status": status})),
            );
            responses.push(json!({"cancelled": true, "mutationAttempted": false}));
            let (mut targets, port, expressions, server) =
                codex_continuation_test_targets(responses).await;
            targets.truncate(1);
            let mut diagnostics = Vec::new();
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|_| panic!("an inherited final read must not authorize any mutation"),
                    &mut diagnostics,
                ),
            )
            .await
            .expect("an inherited confirmation must be refused without the preparation deadline")
            .expect("an inherited confirmation can be cancelled without mutation");
            server
                .await
                .expect("the isolated CDP fixture must complete");
            assert!(result.is_none());
            assert_eq!(diagnostics.len(), 1);
            let recorded = expressions.lock().unwrap();
            assert_eq!(recorded.len(), inherited_statuses.len() + 2);
            assert!(recorded.last().unwrap().contains("cancelCodexContinuation"));
            assert_eq!(
                recorded
                    .iter()
                    .filter(|expression| expression.contains("confirmCodexContinuation")
                        || expression.contains("commitCodexContinuation"))
                    .count(),
                0,
                "another invocation's confirmed closure must not be refreshed or sent"
            );
        }
    }

    #[tokio::test]
    async fn codex_continuation_rechecks_final_authorization_after_renderer_confirmation() {
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"expectAuthorizationRefusal": true})),
                Some(json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}})),
            ])
            .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    let recorded = expressions.lock().unwrap();
                    assert_eq!(
                        recorded.len(),
                        4,
                        "native authorization must wait for the final confirmation response"
                    );
                    assert!(recorded[2].contains("confirmCodexContinuation"));
                    assert!(recorded[3].contains("readCodexContinuationJob"));
                    // Simulate a canonical policy/provider change after the
                    // renderer's final await but before native authorization.
                    !final_commit
                },
                &mut diagnostics,
            ),
        )
        .await
        .expect("authorization refusal and cancellation must remain bounded")
        .expect("authorization refusal must not become an uncertain mutation")
        .expect("the exact prepared renderer must report the refusal");
        server
            .await
            .expect("the isolated CDP fixture must complete");
        assert!(!result.submitted);
        assert!(!result.mutation_attempted);
        assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
        assert!(result.message.contains("authorization was revoked"));
        assert!(result.usage_limit_deferred);
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        assert_eq!(diagnostics.len(), 1);
        let recorded = expressions.lock().unwrap();
        assert_eq!(recorded.len(), 5);
        assert!(recorded[4].contains("cancelCodexContinuation"));
        assert_eq!(
            recorded
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            0,
            "revoked final authorization must leave the shared sender untouched"
        );
    }

    #[tokio::test]
    async fn codex_continuation_never_advances_after_postcommit_transport_or_evaluation_failure() {
        for failure in [
            None,
            Some(json!({"exceptionDetails": {"text": "isolated exception"}})),
        ] {
            let exception = failure.is_some();
            let (targets, port, expressions, server) =
                codex_continuation_test_targets_with_evaluations(vec![
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": {"status": "prepared"}}})),
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": {"status": "confirmed"}}})),
                    Some(json!({"result": {"value": {"started": true}}})),
                    failure,
                    Some(json!({
                        "result": {"value": {"status": "pending"}},
                        "advanceAfterReplyMillis": (CODEX_CONTINUATION_ACK_TIMEOUT
                            + Duration::from_secs(1)).as_millis(),
                    })),
                ])
                .await;
            let authorization_stages = Mutex::new(Vec::new());
            let mut diagnostics = Vec::new();
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorization_stages.lock().unwrap().push(final_commit);
                    true
                },
                &mut diagnostics,
            )
            .await;
            let error = result.expect_err("a lost commit acknowledgement must stay uncertain");
            assert!(error.starts_with("target unready-renderer:"), "{error}");
            assert!(
                error.contains(if exception {
                    "CDP evaluation failed"
                } else {
                    "CDP websocket closed before Runtime.evaluate response"
                }),
                "{error}"
            );
            assert!(diagnostics.is_empty());
            assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap().clone();
            assert_eq!(expressions.len(), 7);
            assert!(expressions[4].contains("commitCodexContinuation"));
            for expression in &expressions[5..] {
                assert!(expression.contains("readCodexContinuationJob"));
                assert!(expression.contains("isolated-recovery"));
            }
            server.await.expect("reconciliation fixture must complete");
        }
    }

    #[tokio::test]
    async fn codex_continuation_reconciles_a_lost_postcommit_receipt_without_resubmitting() {
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                None,
                Some(json!({
                    "result": {"value": {
                        "status": "completed",
                        "submitted": true,
                        "mutationAttempted": true,
                        "turnId": "continued-turn"
                    }}
                })),
            ])
            .await;
        let authorization_stages = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorization_stages.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await
        .expect("a recovered post-commit receipt must not advance to another target")
        .expect("the same renderer must report its completed continuation");
        server
            .await
            .expect("the isolated CDP fixture must complete");
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("continued-turn"));
        assert!(diagnostics.is_empty());
        assert_eq!(*authorization_stages.lock().unwrap(), vec![false, true]);
        let recorded = expressions.lock().unwrap();
        assert_eq!(
            recorded
                .iter()
                .filter(|expression| expression.contains("commitCodexContinuation"))
                .count(),
            1,
            "a recovered receipt must never invoke commit twice"
        );
        let commit_index = recorded
            .iter()
            .position(|expression| expression.contains("commitCodexContinuation"))
            .unwrap();
        let status_reads = |expressions: &[String]| {
            expressions
                .iter()
                .filter(|expression| expression.contains("readCodexContinuationJob"))
                .count()
        };
        assert_eq!(
            status_reads(&recorded[..commit_index]),
            2,
            "the renderer must report preparation and confirmation before commit"
        );
        assert_eq!(
            status_reads(&recorded[commit_index + 1..]),
            2,
            "the disconnected status read must be followed by one same-job reconciliation read"
        );
    }

    #[tokio::test]
    async fn codex_continuation_reconciles_abandoned_jobs_with_cancellation_evidence() {
        for job in [
            Value::Null,
            json!({"status": "unexpected"}),
            json!({"status": "unavailable"}),
        ] {
            for cancellation in [
                None,
                Some(json!({"cancelled": true, "mutationAttempted": false})),
                Some(json!({"cancelled": true, "notFound": true, "mutationAttempted": false})),
                Some(json!({"cancelled": false, "mutationAttempted": true, "submitted": false})),
                Some(json!({"cancelled": false, "mutationAttempted": true, "submitted": true})),
            ] {
                let attempted = cancellation
                    .as_ref()
                    .and_then(|value| value["mutationAttempted"].as_bool())
                    == Some(true);
                let already_submitted = cancellation
                    .as_ref()
                    .and_then(|value| value["submitted"].as_bool())
                    == Some(true);
                let mut evaluations = vec![
                    Some(json!({"result": {"value": {"started": true}}})),
                    Some(json!({"result": {"value": job}})),
                    cancellation.map(|value| json!({"result": {"value": value}})),
                ];
                if !attempted {
                    evaluations.extend([
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "prepared"}}})),
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "confirmed"}}})),
                        Some(json!({"result": {"value": {"started": true}}})),
                        Some(json!({"result": {"value": {"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}}})),
                    ]);
                }
                let (targets, port, expressions, server) =
                    codex_continuation_test_targets_with_evaluations(evaluations).await;
                let authorizations = Mutex::new(Vec::new());
                let mut diagnostics = Vec::new();
                let result = submit_codex_continuation_to_targets(
                    targets,
                    port,
                    "start-exact-continuation",
                    "\"isolated-recovery\"",
                    &|final_commit| {
                        authorizations.lock().unwrap().push(final_commit);
                        true
                    },
                    &mut diagnostics,
                )
                .await;
                server.abort();
                let result = result.unwrap().unwrap();
                assert!(result.mutation_attempted);
                assert_eq!(result.submitted, !attempted || already_submitted);
                assert_eq!(
                    result.target_id.as_deref(),
                    Some(if attempted {
                        "unready-renderer"
                    } else {
                        "ready-renderer"
                    })
                );
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(
                    *authorizations.lock().unwrap(),
                    if attempted { vec![] } else { vec![false, true] }
                );
                assert_eq!(
                    expressions
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|script| script.contains("cancelCodexContinuation"))
                        .count(),
                    1
                );
            }
        }
    }

    #[tokio::test]
    async fn codex_continuation_reused_submitting_job_stops_but_own_commit_waits_for_confirmation()
    {
        for inherited in [
            json!({"status": "submitting"}),
            json!({"status": "pending", "mutationAttempted": true}),
        ] {
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(vec![json!({"started": true}), inherited]).await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| panic!("an inherited submission must not be authorized again"),
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let result = result.unwrap().unwrap();
            assert!(result.mutation_attempted);
            assert!(!result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 2);
        }
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": true}),
            json!({"status": "submitting", "mutationAttempted": true}),
            json!({"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}),
        ])
        .await;
        let authorizations = Mutex::new(Vec::new());
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorizations.lock().unwrap().push(final_commit);
                true
            },
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let result = result.unwrap().unwrap();
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        assert_eq!(expressions.lock().unwrap().len(), 7);
    }

    async fn codex_continuation_test_pending_deadline(after_commit: bool) {
        let mut evaluations = vec![Some(json!({"result": {"value": {"started": true}}}))];
        if after_commit {
            evaluations.extend([
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
            ]);
        }
        let timeout = if after_commit {
            CODEX_CONTINUATION_ACK_TIMEOUT
        } else {
            CODEX_CONTINUATION_PREPARATION_TIMEOUT
        };
        evaluations.push(Some(json!({
            "result": {"value": {"status": "pending"}},
            "advanceAfterReplyMillis": (timeout + Duration::from_secs(1)).as_millis(),
        })));
        if !after_commit {
            evaluations.extend([
                Some(json!({"result": {"value": {"cancelled": true, "mutationAttempted": false}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "prepared"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "confirmed"}}})),
                Some(json!({"result": {"value": {"started": true}}})),
                Some(json!({"result": {"value": {"status": "completed", "submitted": true, "mutationAttempted": true, "turnId": "continued-turn"}}})),
            ]);
        }
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(evaluations).await;
        let authorizations = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorizations.lock().unwrap().push(final_commit);
                    true
                },
                &mut diagnostics,
            ),
        )
        .await;
        let result = result.expect("preparation deadline must remain bounded");
        if after_commit {
            assert!(result
                .unwrap_err()
                .contains("no second submission was attempted"));
            assert!(diagnostics.is_empty());
        } else {
            let result = result
                .unwrap()
                .expect("next renderer must be tried after timeout");
            assert!(result.submitted);
            assert_eq!(result.target_id.as_deref(), Some("ready-renderer"));
            assert_eq!(diagnostics.len(), 1);
        }
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        let expressions = expressions.lock().unwrap().clone();
        assert_eq!(expressions.len(), if after_commit { 6 } else { 9 });
        if after_commit {
            assert!(expressions[5].contains("readCodexContinuationJob"));
        } else {
            assert!(expressions[1].contains("readCodexContinuationJob"));
            assert!(expressions[2].contains("cancelCodexContinuation"));
            assert_eq!(expressions[3], "start-exact-continuation");
        }
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("cancelCodexContinuation"))
                .count(),
            usize::from(!after_commit)
        );
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("commitCodexContinuation"))
                .count(),
            1
        );
        assert_eq!(
            expressions
                .iter()
                .filter(|script| *script == "start-exact-continuation")
                .count(),
            if after_commit { 1 } else { 2 }
        );
        server
            .await
            .expect("pending deadline fixture must complete");
    }

    #[tokio::test]
    async fn codex_continuation_pending_preparation_is_cancelled_before_next_renderer() {
        codex_continuation_test_pending_deadline(false).await;
    }

    #[tokio::test]
    async fn codex_continuation_pending_commit_never_advances_after_deadline() {
        codex_continuation_test_pending_deadline(true).await;
    }

    #[tokio::test]
    async fn codex_continuation_waits_for_acknowledgement_after_slow_preparation() {
        let evaluation = |value, advance_time_millis| {
            Some(json!({
                "result": {"value": value},
                "advanceTimeMillis": advance_time_millis,
            }))
        };
        let (targets, port, expressions, server) =
            codex_continuation_test_targets_with_evaluations(vec![
                evaluation(json!({"started": true}), 0),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "pending"}), 3000),
                evaluation(json!({"status": "prepared"}), 3000),
                evaluation(json!({"started": true}), 1000),
                evaluation(json!({"status": "confirmed"}), 1000),
                evaluation(json!({"started": true}), 0),
                evaluation(
                    json!({"status": "submitting", "mutationAttempted": true}),
                    3250,
                ),
                evaluation(
                    json!({
                        "status": "completed",
                        "submitted": true,
                        "mutationAttempted": true,
                        "turnId": "exact-continued-turn",
                    }),
                    0,
                ),
            ])
            .await;
        let authorizations = Mutex::new(Vec::new());
        let mut diagnostics = Vec::new();
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|final_commit| {
                authorizations.lock().unwrap().push(final_commit);
                true
            },
            &mut diagnostics,
        )
        .await;
        server.abort();
        let result = result
            .unwrap()
            .expect("acknowledgement after the preparation deadline");
        assert!(result.submitted);
        assert!(result.mutation_attempted);
        assert_eq!(result.turn_id.as_deref(), Some("exact-continued-turn"));
        assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
        assert!(diagnostics.is_empty());
        let expressions = expressions.lock().unwrap();
        assert_eq!(
            expressions
                .iter()
                .filter(|script| script.contains("commitCodexContinuation"))
                .count(),
            1
        );
        assert_eq!(expressions.len(), 11);
    }

    #[tokio::test]
    async fn codex_continuation_requires_positive_refusal_or_complete_commit_acknowledgement() {
        for (acknowledgement, completion, mutation_evidence) in [
            (Value::Null, false, false),
            (json!({}), false, false),
            (json!({"started": "true"}), false, false),
            (json!({"status": "completed"}), true, false),
            (
                json!({"status": "completed", "submitted": false}),
                true,
                false,
            ),
            (
                json!({
                    "status": "completed",
                    "submitted": true,
                    "mutationAttempted": false,
                    "turnId": "continued-turn",
                }),
                true,
                false,
            ),
            (
                json!({
                    "status": "completed",
                    "submitted": true,
                    "mutationAttempted": true,
                }),
                true,
                true,
            ),
        ] {
            let mut responses = vec![
                json!({"started": true}),
                json!({"status": "prepared"}),
                json!({"started": true}),
                json!({"status": "confirmed"}),
            ];
            if completion {
                responses.push(json!({"started": true}));
            }
            responses.push(acknowledgement);
            let (targets, port, expressions, server) =
                codex_continuation_test_targets(responses).await;
            let authorizations = Mutex::new(Vec::new());
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|final_commit| {
                    authorizations.lock().unwrap().push(final_commit);
                    true
                },
                &mut Vec::new(),
            )
            .await;
            server.abort();
            if mutation_evidence {
                let result = result
                    .unwrap()
                    .expect("explicit mutation evidence must be preserved");
                assert!(!result.submitted);
                assert!(result.mutation_attempted);
                assert!(result.turn_id.is_none());
                assert_eq!(result.target_id.as_deref(), Some("unready-renderer"));
                assert!(result.message.contains("result is uncertain"));
            } else {
                let error =
                    result.expect_err("an incomplete acknowledgement cannot prove non-mutation");
                assert!(error.contains("result is uncertain"), "{error}");
            }
            assert_eq!(*authorizations.lock().unwrap(), vec![false, true]);
            let expressions = expressions.lock().unwrap();
            assert_eq!(expressions.len(), if completion { 6 } else { 5 });
            assert_eq!(
                expressions
                    .iter()
                    .filter(|script| script.contains("commitCodexContinuation"))
                    .count(),
                1
            );
        }
        let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
            json!({"started": true}),
            json!({"status": "prepared"}),
            json!({"started": true}),
            json!({"status": "confirmed"}),
            json!({"started": false, "reason": "Continuation is not prepared"}),
        ])
        .await;
        let result = submit_codex_continuation_to_targets(
            targets,
            port,
            "start-exact-continuation",
            "\"isolated-recovery\"",
            &|_| true,
            &mut Vec::new(),
        )
        .await;
        server.abort();
        let refused = result.unwrap().unwrap();
        assert!(!refused.submitted);
        assert!(!refused.mutation_attempted);
        assert_eq!(refused.target_id.as_deref(), Some("unready-renderer"));
        assert_eq!(expressions.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn codex_ribbon_commit_defers_only_a_definitively_missing_preparation() {
        for (intent, status, mutation_attempted, expected_deferred) in [
            ("UsageLimitResume", "missingPreparation", Some(false), true),
            ("AutoRecovery", "missingPreparation", Some(false), false),
            ("UsageLimitResume", "missingPreparation", None, false),
            ("UsageLimitResume", "unavailable", None, false),
            ("UsageLimitResume", "refused", Some(false), false),
        ] {
            let mut acknowledgement = json!({"started": false, "status": status});
            if let Some(mutation_attempted) = mutation_attempted {
                acknowledgement["mutationAttempted"] = json!(mutation_attempted);
            }
            let (targets, port, expressions, server) = codex_continuation_test_targets(vec![
                json!({"started": true}),
                json!({"status": "prepared", "intent": intent}),
                json!({"started": true}),
                json!({"status": "confirmed", "intent": intent}),
                acknowledgement,
            ])
            .await;
            let result = submit_codex_continuation_to_targets(
                targets,
                port,
                "start-exact-continuation",
                "\"isolated-recovery\"",
                &|_| true,
                &mut Vec::new(),
            )
            .await;
            server.abort();
            let refusal = result.unwrap().unwrap();
            assert!(!refusal.submitted);
            assert!(!refusal.mutation_attempted);
            assert_eq!(
                refusal.usage_limit_deferred, expected_deferred,
                "{intent} {status}"
            );
            assert_eq!(refusal.target_id.as_deref(), Some("unready-renderer"));
            assert_eq!(expressions.lock().unwrap().len(), 5);
        }
    }

    #[test]
    fn codex_continuation_ignores_retained_rpc_stubs_before_the_real_client() {
        let result = run_codex_continuation_probe(
            r#"
let proxyPropertyReads = 0;
let starts = 0;
const proxy = new Proxy({}, { get() { proxyPropertyReads += 1; return () => { throw new Error("stale RPC stub must not be called"); }; } });
state.clients = [proxy, verifiedProbeClient({
  hostId: "local",
  getCompatibleThreadSortKey() {},
  supportsPaginatedThreadHistory() {},
  sendRequest: async (method, params) => {
    if (method === "turn/start") { starts += 1; return { turn: { id: "continue-turn" } }; }
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
    throw new Error("Unexpected recovery RPC");
  },
})];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, starts, proxyPropertyReads });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["proxyPropertyReads"], 0);
    }

    #[test]
    fn codex_continuation_skips_remote_clients_and_times_out_stale_local_reads() {
        let result = run_codex_continuation_probe(
            r#"
let remoteCalls = 0;
let starts = 0;
let firstTimer = null;
globalThis.__continuationTimer = (callback) => { if (!firstTimer) firstTimer = callback; return 1; };
state.appServerClients = [
  { hostId: "remote", sendRequest: async () => { remoteCalls += 1; throw new Error("remote thread must not be used"); } },
  { sendRequest: () => new Promise(() => {}) },
  { sendRequest: async (method, params) => {
    if (method === "turn/start") { starts += 1; return { turn: { id: "continue-turn" } }; }
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
    throw new Error("Unexpected recovery RPC");
  } },
];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, starts, remoteCalls });
});
void Promise.resolve().then(() => Promise.resolve()).then(() => { firstTimer(); });
"#,
        );
        assert_eq!(result["result"]["submitted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["remoteCalls"], 0);
    }

    #[test]
    fn codex_continuation_refuses_unverified_original_marker_and_replaced_hook() {
        for replacement_after_preparation in [false, true] {
            let result = run_codex_continuation_probe(&format!(
                r#"
const replacementAfterPreparation = {replacement_after_preparation};
let starts = 0;
let reads = 0;
const request = async (method, params) => {{
  if (method === "turn/start") {{ starts += 1; return {{turn: {{id: "continued"}}}}; }}
  if (method === "thread/read") {{
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return {{thread: {{id: "exact-thread", model: "request-model", status: {{type: "idle"}}, turns: []}}}};
  }}
  if (method === "thread/turns/list") return {{data: [{{id: "failed-turn", status: "failed", items: [], itemsView: "notLoaded"}}], nextCursor: null}};
  throw new Error("Unexpected recovery RPC");
}};
state.appServerClients = [{{sendRequest: request}}];
const client = state.appServerClients[0];
if (!replacementAfterPreparation) client.sendRequest = client.__ccSwitchOriginalSendRequest;
void (async () => {{
  state.startCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now() - 1000);
  for (let n = 0; n < 256; n += 1) {{
    const job = state.readCodexContinuationJob("recovery-1");
    if (job?.status === "prepared") {{
      client.sendRequest = client.__ccSwitchOriginalSendRequest;
      state.commitCodexContinuation("recovery-1");
    }}
    if (job?.status === "completed") {{
      globalThis.__codexContinuationResult = JSON.stringify({{job, starts, reads, hookVerified: state.isCodexContinuationRequestClient(client), markers: readCodexContinuationMarkers()}});
      return;
    }}
    await Promise.resolve();
  }}
  throw new Error("The replaced-hook continuation did not finish");
}})();
"#
            ));
            assert_eq!(result["job"]["submitted"], false);
            assert_eq!(result["job"]["mutationAttempted"], false);
            assert_eq!(result["starts"], 0);
            assert_eq!(
                result["reads"],
                if replacement_after_preparation { 2 } else { 0 }
            );
            assert_eq!(result["hookVerified"], false);
            assert_eq!(result["markers"], json!({}));
        }
    }

    #[test]
    fn codex_continuation_refuses_user_cancellation_completed_turns_and_changed_models() {
        let result = run_codex_continuation_probe(
            r#"
const thread = (turn, extra = {}) => ({ id: "exact-thread", model: "request-model", turns: [{ id: "older-failure", model: "request-model", status: "failed" }, { id: "latest-turn", model: "request-model", ...turn }], ...extra });
const cases = [
  thread({ status: "completed" }),
  thread({ status: "inProgress" }),
  thread({ status: "interrupted" }),
  thread({ status: "failed", error: { codexErrorInfo: "turnAborted" } }),
  thread({ status: "failed", error: { message: "User cancelled the turn" } }),
  thread({ status: "failed" }, { model: "new-user-model" }),
  thread({ status: "failed", error: { message: "Authentication failed" } }),
  thread({ status: "failed", error: { message: "server overloaded" } }),
  thread({ status: "interrupted", error: { message: "unexpected transport EOF" } }),
];
globalThis.__codexContinuationResult = JSON.stringify(cases.map((value) => classifyCodexContinuationThread(value, "exact-thread", "request-model").ready));
"#,
        );
        assert_eq!(
            result,
            json!([false, false, false, false, false, false, false, true, true])
        );
    }

    #[test]
    fn codex_continuation_rechecks_for_a_newer_turn_before_submitting() {
        let result = run_codex_continuation_probe(
            r#"
let reads = 0;
let starts = 0;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") { starts += 1; return { turn: { id: "continued" } }; }
  if (method === "thread/read") {
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
  }
  if (method === "thread/turns/list") return { data: [{ id: reads === 1 ? "failed-turn" : "new-user-turn", model: "request-model", status: reads === 1 ? "failed" : "inProgress", items: [], itemsView: "notLoaded" }], nextCursor: null };
  throw new Error("Unexpected recovery RPC");
} }];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now()).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, reads, starts });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(
            result["result"]["reason"],
            "The latest Codex turn is inprogress"
        );
        assert_eq!(result["reads"], 2);
        assert_eq!(result["starts"], 0);
    }

    #[test]
    fn codex_continuation_does_not_replay_an_ambiguous_submission_on_another_client_or_retry() {
        let result = run_codex_continuation_probe(
            r#"
let starts = 0;
let secondClientCalls = 0;
const failed = { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [{ id: "failed-turn", model: "request-model", status: "failed" }] };
state.appServerClients = [
  { sendRequest: async (method, params) => {
    if (method === "thread/read") {
      if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
      return { thread: { ...failed, turns: [] } };
    }
    if (method === "thread/turns/list") return { data: failed.turns.map((turn) => ({ ...turn, items: [], itemsView: "notLoaded" })), nextCursor: null };
    if (method === "turn/start") {
      starts += 1;
      throw new Error("connection closed after request was sent");
    }
    throw new Error("Unexpected recovery RPC");
  } },
  { sendRequest: async () => { secondClientCalls += 1; return { thread: failed }; } },
];
void (async () => {
  const first = await runCodexContinuation("exact-thread", "recovery-1", "request-model", Date.now());
  const retry = await runCodexContinuation("exact-thread", "recovery-2", "request-model", Date.now());
  globalThis.__codexContinuationResult = JSON.stringify({ first, retry, starts, secondClientCalls, markers: readCodexContinuationMarkers() });
})();
"#,
        );
        assert_eq!(result["first"]["submitted"], false);
        assert_eq!(result["first"]["mutationAttempted"], true);
        assert_eq!(result["retry"]["submitted"], false);
        assert_eq!(result["retry"]["mutationAttempted"], true);
        assert_eq!(result["starts"], 1);
        assert_eq!(result["secondClientCalls"], 0);
        assert_eq!(
            result["markers"]["exact-thread:failed-turn"]["status"],
            "attempted"
        );
    }

    #[test]
    fn codex_continuation_recovery_id_cannot_be_rebound_to_another_thread() {
        let result = run_codex_continuation_probe(
            r#"
state.codexContinuationJobs["recovery-1"] = { status: "pending", threadId: "exact-thread" };
globalThis.__codexContinuationResult = JSON.stringify(state.startCodexContinuation("other-thread", "recovery-1", "request-model", Date.now()));
"#,
        );
        assert_eq!(result["started"], false);
        assert_eq!(
            result["reason"],
            "The recovery id belongs to a different Codex thread"
        );
    }

    #[test]
    fn codex_continuation_recovery_id_cannot_be_rebound_to_another_request() {
        let result = run_codex_continuation_probe(
            r#"
state.codexContinuationJobs["recovery-1"] = { status: "pending", threadId: "exact-thread", expectedModel: "old-model", observedAtMs: 1000 };
globalThis.__codexContinuationResult = JSON.stringify(state.startCodexContinuation("exact-thread", "recovery-1", "new-model", 2000));
"#,
        );
        assert_eq!(result["started"], false);
        assert_eq!(
            result["reason"],
            "The recovery id belongs to a different interrupted request"
        );
    }

    #[test]
    fn codex_continuation_refuses_a_newer_user_turn_even_when_it_has_already_failed() {
        let result = run_codex_continuation_probe(
            r#"
const observedAtMs = Date.now() - 1000;
let calls = 0;
state.appServerClients = [{ sendRequest: async () => {
  calls += 1;
  return { thread: { id: "exact-thread", model: "request-model", turns: [{ id: "newer-failed-turn", model: "request-model", status: "failed" }] } };
} }];
rememberCodexUserTurnAction("send-cli-request-for-host", { method: "turn/start", params: { threadId: "exact-thread" } });
// The persisted action still protects recovery after compatibility reinjection.
state.codexUserTurnActions = {};
void runCodexContinuation("exact-thread", "recovery-1", "request-model", observedAtMs).then((result) => {
  globalThis.__codexContinuationResult = JSON.stringify({ result, calls });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(result["calls"], 0);
    }

    #[test]
    fn codex_continuation_refuses_a_user_stop_while_its_thread_read_is_pending() {
        let result = run_codex_continuation_probe(
            r#"
const observedAtMs = Date.now() - 1000;
let reads = 0;
let starts = 0;
state.appServerClients = [{ sendRequest: async (method, params) => {
  if (method === "turn/start") { starts += 1; return { turn: { id: "continued" } }; }
  if (method === "thread/read") {
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    if (reads === 2) rememberCodexUserTurnAction("turn/interrupt", { threadId: "exact-thread", turnId: "failed-turn" });
    return { thread: { id: "exact-thread", model: "request-model", status: { type: "idle" }, turns: [] } };
  }
  if (method === "thread/turns/list") return { data: [{ id: "failed-turn", model: "request-model", status: "failed", items: [], itemsView: "notLoaded" }], nextCursor: null };
  throw new Error("Unexpected recovery RPC");
} }];
void runCodexContinuation("exact-thread", "recovery-1", "request-model", observedAtMs).then((result) => {
  // Without Crypto action IDs, the observed stop cannot acquire durable confirmation.
  globalThis.__codexContinuationResult = JSON.stringify({
    result, reads, starts,
    localStopObserved: state.codexUserTurnActions?.["exact-thread"]?.method === "turn/interrupt",
    persistenceFailed: state.codexUserTurnActionPersistenceFailed === true,
  });
});
"#,
        );
        assert_eq!(result["result"]["submitted"], false);
        assert_eq!(
            result["result"]["reason"],
            "Codex user-action persistence is uncertain"
        );
        assert_eq!(result["localStopObserved"], true);
        assert_eq!(result["persistenceFailed"], true);
        assert_eq!(result["reads"], 2);
        assert_eq!(result["starts"], 0);
    }

    #[test]
    fn history_lineage_hydration_repairs_only_idle_conversations_with_a_changed_rollout_path() {
        let result = run_history_lineage_hydration_probe(
            r#"
const conversations = [
  {id: "idle-stale", rolloutPath: "root.jsonl", turns: []},
  {id: "running-stale", rolloutPath: "root.jsonl", turns: [{status: "inProgress"}]},
  {id: "current", rolloutPath: "active.jsonl", turns: []},
];
const manager = {
  getCachedConversations: () => conversations,
  isConversationStreaming: (id) => id === "running-stale",
  threadStore: {threadsById: new Map([
    ["idle-stale", {path: "branch.jsonl"}],
    ["running-stale", {path: "branch.jsonl"}],
    ["current", {path: "active.jsonl"}],
  ])},
};
JSON.stringify(planHistoryLineageRehydration(manager));
"#,
        );

        assert_eq!(result["repair"], json!(["idle-stale"]));
        assert_eq!(result["deferred"], json!(["running-stale"]));
    }

    #[test]
    fn history_lineage_hydration_repairs_fragmented_canonical_history_without_path_drift() {
        let result = run_history_lineage_hydration_probe(
            r#"
const fragmentedHistory = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [
      {id: "old", entries: []},
      {id: "tail", entries: []},
    ],
    entitiesByKey: {},
  },
};
const normalTail = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [{id: "tail", entries: []}],
    entitiesByKey: {},
  },
};
const activeFragmentedHistory = {
  kind: "canonical",
  history: {
    isComplete: false,
    islands: [{id: "old", entries: []}, {id: "tail", entries: []}],
    entitiesByKey: {running: {status: "inProgress"}},
  },
};
const conversations = [
  {id: "fragmented", rolloutPath: "active.jsonl", turns: [], turnHistory: fragmentedHistory},
  {id: "normal-tail", rolloutPath: "active.jsonl", turns: [], turnHistory: normalTail},
  {id: "active-fragmented", rolloutPath: "active.jsonl", turns: [], turnHistory: activeFragmentedHistory},
];
const manager = {
  getCachedConversations: () => conversations,
  isConversationStreaming: () => false,
  threadStore: {threadsById: new Map([
    ["fragmented", {path: "active.jsonl"}],
    ["normal-tail", {path: "active.jsonl"}],
    ["active-fragmented", {path: "active.jsonl"}],
  ])},
};
JSON.stringify(planHistoryLineageRehydration(manager));
"#,
        );

        assert_eq!(result["repair"], json!(["fragmented"]));
        assert_eq!(result["deferred"], json!(["active-fragmented"]));
    }

    #[test]
    fn history_lineage_hydration_discards_canonical_cache_and_loads_complete_history() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "fragmented",
  cwd: "C:/workspace",
  rolloutPath: "active.jsonl",
  turns: [{status: "completed", id: "legacy-overlay"}],
  turnHistory: {
    kind: "canonical",
    history: {
      isComplete: false,
      islands: [{id: "old", entries: []}, {id: "tail", entries: []}],
      entitiesByKey: {},
    },
  },
  resumeState: "resumed",
};
let turnHistoryPresentDuringResume = null;
let completeHistoryLoads = 0;
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async () => {
    turnHistoryPresentDuringResume = conversation.turnHistory != null;
    conversation.resumeState = "resumed";
    return {status: "ready"};
  },
  getCompleteConversationTurns: async () => { completeHistoryLoads += 1; return []; },
  threadStore: {threadsById: new Map([["fragmented", {path: "active.jsonl"}]])},
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({
    outcome,
    turnHistoryPresentDuringResume,
    completeHistoryLoads,
  });
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!(["fragmented"]));
        assert_eq!(result["turnHistoryPresentDuringResume"], false);
        assert_eq!(result["completeHistoryLoads"], 1);
    }

    #[test]
    fn history_lineage_hydration_uses_codex_resume_without_evicting_the_conversation() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "idle-stale",
  cwd: "C:/workspace",
  rolloutPath: "root.jsonl",
  turns: [{status: "completed"}],
  latestCollaborationMode: {mode: "default"},
  resumeState: "resumed",
};
let resumeParams = null;
let evictionCalled = false;
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async (params) => { resumeParams = params; },
  threadStore: {
    threadsById: new Map([["idle-stale", {path: "branch.jsonl"}]]),
    removeConversationFromCache: () => { evictionCalled = true; },
  },
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({
    outcome,
    conversation,
    resumeParams,
    evictionCalled,
  });
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!(["idle-stale"]));
        assert_eq!(result["conversation"]["rolloutPath"], "branch.jsonl");
        assert_eq!(result["conversation"]["turns"], json!([]));
        assert_eq!(result["conversation"]["resumeState"], "needs_resume");
        assert_eq!(
            result["resumeParams"]["workspaceRoots"],
            json!(["C:/workspace"])
        );
        assert_eq!(result["evictionCalled"], false);
    }

    #[test]
    fn history_lineage_hydration_restores_the_cached_transcript_when_resume_fails() {
        let result = run_async_history_lineage_hydration_probe(
            r#"
let conversation = {
  id: "idle-stale",
  cwd: "C:/workspace",
  rolloutPath: "root.jsonl",
  turns: [{status: "completed", id: "old-turn"}],
  latestCollaborationMode: {mode: "default"},
  resumeState: "resumed",
};
const manager = {
  getCachedConversations: () => [conversation],
  getConversation: () => conversation,
  isConversationStreaming: () => false,
  updateConversationState: (_id, update) => {
    const next = JSON.parse(JSON.stringify(conversation));
    update(next);
    conversation = next;
  },
  setConversation: (value) => { conversation = value; },
  resumeConversationForUnavailableOwner: async () => { throw new Error("resume failed"); },
  threadStore: {threadsById: new Map([["idle-stale", {path: "branch.jsonl"}]])},
};
rehydrateStaleHistoryLineages(manager).then((outcome) => {
  globalThis.__historyLineageResult = JSON.stringify({outcome, conversation});
});
"#,
        );

        assert_eq!(result["outcome"]["repaired"], json!([]));
        assert_eq!(result["outcome"]["failed"][0]["id"], "idle-stale");
        assert_eq!(result["conversation"]["rolloutPath"], "root.jsonl");
        assert_eq!(
            result["conversation"]["turns"],
            json!([{ "status": "completed", "id": "old-turn" }])
        );
        assert_eq!(result["conversation"]["resumeState"], "resumed");
    }

    #[test]
    fn codex_app_request_normalization_routes_resumed_threads_through_active_provider() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": "codex_model_router_v2" }),
            r#"
const directOriginal = { threadId: "thread-1", model: "gpt-5.6-sol", modelProvider: "openai" };
const wrappedOriginal = {
  method: "thread/resume",
  params: { threadId: "thread-2", model: "qwen3.8", modelProvider: "openai" },
  hostId: "local",
};
const unrelatedOriginal = { threadId: "thread-3", modelProvider: "openai" };
const direct = normalizeAppServerRequestParams("thread/resume", directOriginal);
const wrapped = normalizeAppServerRequestParams("send-cli-request-for-host", wrappedOriginal);
const unrelated = normalizeAppServerRequestParams("thread/read", unrelatedOriginal);
JSON.stringify({
  direct,
  wrapped,
  unrelated,
  directOriginal,
  wrappedOriginal,
  unrelatedIdentityPreserved: unrelated === unrelatedOriginal,
});
"#,
        );

        assert_eq!(
            result["direct"],
            json!({
                "threadId": "thread-1",
                "model": "gpt-5.6-sol",
                "modelProvider": "codex_model_router_v2"
            })
        );
        assert_eq!(
            result["wrapped"],
            json!({
                "method": "thread/resume",
                "params": {
                    "threadId": "thread-2",
                    "model": "qwen3.8",
                    "modelProvider": "codex_model_router_v2"
                },
                "hostId": "local"
            })
        );
        assert_eq!(
            result["unrelated"],
            json!({
                "threadId": "thread-3",
                "modelProvider": "openai"
            })
        );
        assert_eq!(result["directOriginal"]["modelProvider"], "openai");
        assert_eq!(
            result["wrappedOriginal"]["params"]["modelProvider"],
            "openai"
        );
        assert_eq!(result["unrelatedIdentityPreserved"], true);
    }

    #[test]
    fn codex_app_request_normalization_does_not_invent_a_resume_provider() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": null }),
            r#"
const directOriginal = { threadId: "thread-1", modelProvider: "openai" };
const direct = normalizeAppServerRequestParams("thread/resume", directOriginal);
const list = normalizeAppServerRequestParams("thread/list", { modelProviders: null, limit: 20 });
const wrappedList = normalizeAppServerRequestParams("send-cli-request-for-host", {
  method: "thread/list",
  params: { modelProviders: null, limit: 50 },
});
JSON.stringify({
  direct,
  directIdentityPreserved: direct === directOriginal,
  list,
  wrappedList,
});
"#,
        );

        assert_eq!(
            result["direct"],
            json!({
                "threadId": "thread-1",
                "modelProvider": "openai"
            })
        );
        assert_eq!(result["directIdentityPreserved"], true);
        assert_eq!(result["list"], json!({ "modelProviders": [], "limit": 20 }));
        assert_eq!(
            result["wrappedList"],
            json!({
                "method": "thread/list",
                "params": { "modelProviders": [], "limit": 50 }
            })
        );
    }

    #[test]
    fn codex_app_request_normalization_replaces_the_previous_request_wrapper() {
        let result = run_app_server_request_normalization_probe_with_payload(
            json!({ "modelProvider": "codex_model_router_v2" }),
            r#"
JSON.stringify({
  v5NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "5" }),
  v6NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "6" }),
  v7NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "7" }),
  v8NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "8" }),
  v12NeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "12" }),
  currentNeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "13" }),
  standaloneNeedsPatch: appServerRequestClientNeedsPatch({ __ccSwitchModelRequestPatch: "standalone" }),
  missingNeedsPatch: appServerRequestClientNeedsPatch({}),
  patchVersion: appServerRequestPatchVersion,
});
"#,
        );

        assert_eq!(result["v5NeedsPatch"], true);
        assert_eq!(result["v6NeedsPatch"], true);
        assert_eq!(result["v7NeedsPatch"], true);
        assert_eq!(result["v8NeedsPatch"], true);
        assert_eq!(result["v12NeedsPatch"], true);
        assert_eq!(result["currentNeedsPatch"], true);
        assert_eq!(result["standaloneNeedsPatch"], false);
        assert_eq!(result["missingNeedsPatch"], true);
        assert_eq!(result["patchVersion"], "standalone");
    }

    #[test]
    fn guardian_v2_compatibility_downgrades_only_the_rejected_request_override() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const direct = {
  threadId: "thread-1",
  config: {
    "features.guardianv2": { enabled: true, future_field: "unsupported" },
    "features.memories": true,
  },
};
const wrapped = {
  method: "thread/resume",
  params: {
    threadId: "thread-2",
    config: { features: { guardianv2: { enabled: false, future_field: 1 }, goals: true } },
  },
};
const directFallback = guardianV2FallbackRequestParams("thread/resume", direct);
const wrappedFallback = guardianV2FallbackRequestParams("send-cli-request-for-host", wrapped);
JSON.stringify({
  directValue: directFallback.config["features.guardianv2"],
  directMemories: directFallback.config["features.memories"],
  directOriginalStillObject: typeof direct.config["features.guardianv2"] === "object",
  wrappedValue: wrappedFallback.params.config.features.guardianv2,
  wrappedGoals: wrappedFallback.params.config.features.goals,
  wrappedOriginalStillObject: typeof wrapped.params.config.features.guardianv2 === "object",
  unrelatedIdentityPreserved: guardianV2FallbackRequestParams("thread/resume", {config: {"features.memories": true}}).config["features.memories"],
});
"#,
        );

        assert_eq!(result["directValue"], true);
        assert_eq!(result["directMemories"], true);
        assert_eq!(result["directOriginalStillObject"], true);
        assert_eq!(result["wrappedValue"], false);
        assert_eq!(result["wrappedGoals"], true);
        assert_eq!(result["wrappedOriginalStillObject"], true);
        assert_eq!(result["unrelatedIdentityPreserved"], true);
    }

    #[test]
    fn guardian_v2_compatibility_retries_only_the_exact_feature_schema_failure() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
JSON.stringify({
  exact: isGuardianV2FeatureTomlError({message: "failed to load configuration: data did not match any variant of untagged enum FeatureToml\nin `features.guardianv2`"}),
  otherFeature: isGuardianV2FeatureTomlError({message: "FeatureToml in `features.memories`"}),
  network: isGuardianV2FeatureTomlError({message: "connection reset"}),
});
"#,
        );

        assert_eq!(result["exact"], true);
        assert_eq!(result["otherFeature"], false);
        assert_eq!(result["network"], false);
    }

    #[test]
    fn guardian_v2_statsig_config_removes_only_the_legacy_model_whitelist_pollution() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const source = {value: {
  enabled: true,
  mode: "future",
  nested: {unknown: true},
  available_models: ["qwen3.8"],
  use_hidden_models: false,
  default_model: "qwen3.8",
}};
const patched = patchGuardianV2DynamicConfig("2553103476", source);
const unrelated = {value: {enabled: true, mode: "keep"}};
JSON.stringify({
  patchedValue: patched.value,
  sourceValue: source.value,
  unrelatedIdentity: patchGuardianV2DynamicConfig("other", unrelated) === unrelated,
});
"#,
        );

        assert_eq!(
            result["patchedValue"],
            json!({ "enabled": true, "mode": "future", "nested": { "unknown": true } })
        );
        assert_eq!(
            result["sourceValue"],
            json!({
                "enabled": true,
                "mode": "future",
                "nested": { "unknown": true },
                "available_models": ["qwen3.8"],
                "use_hidden_models": false,
                "default_model": "qwen3.8"
            })
        );
        assert_eq!(result["unrelatedIdentity"], true);
    }

    #[test]
    fn statsig_model_whitelist_fields_are_scoped_to_their_own_dynamic_config() {
        let result = run_guardian_v2_compatibility_probe(
            r#"
const model = {value: {available_models: []}};
const unrelated = {value: {enabled: true}};
const legacy = {value: {enabled: true, available_models: ["qwen3.8"], default_model: "qwen3.8", use_hidden_models: false}};
const modelPrepared = prepareStatsigDynamicConfig("107580212", model, false);
const unrelatedPrepared = prepareStatsigDynamicConfig("unrelated", unrelated, false);
const repairedPrepared = prepareStatsigDynamicConfig("unrelated", legacy, true);
JSON.stringify({
  modelPatch: modelPrepared.patchModelWhitelist,
  unrelatedPatch: unrelatedPrepared.patchModelWhitelist,
  unrelatedIdentity: unrelatedPrepared.config === unrelated,
  repairedPatch: repairedPrepared.patchModelWhitelist,
  repairedValue: repairedPrepared.config.value,
  legacyOriginalKeys: Object.keys(legacy.value).sort(),
});
"#,
        );
        assert_eq!(result["modelPatch"], true);
        assert_eq!(result["unrelatedPatch"], false);
        assert_eq!(result["unrelatedIdentity"], true);
        assert_eq!(result["repairedPatch"], false);
        assert_eq!(result["repairedValue"], json!({ "enabled": true }));
        assert_eq!(
            result["legacyOriginalKeys"],
            json!([
                "available_models",
                "default_model",
                "enabled",
                "use_hidden_models"
            ])
        );

        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("const prepared = prepareStatsigDynamicConfig"));
        assert!(
            script.contains("client.__ccSwitchStatsigPatchVersion !== rendererRuntimeFingerprint")
        );
        assert!(script.contains("client.__ccSwitchModelWhitelistPatched === true"));
    }

    #[test]
    fn model_picker_fallback_descriptor_does_not_invent_reasoning_capability() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "unknown-third-party",
                "modelNames": ["unknown-third-party"],
                "models": []
            }),
            r#"
const descriptor = descriptorFor("unknown-third-party");
JSON.stringify({
  hasDefault: Object.prototype.hasOwnProperty.call(descriptor, "defaultReasoningEffort"),
  hasEfforts: Object.prototype.hasOwnProperty.call(descriptor, "supportedReasoningEfforts"),
  efforts: descriptor.supportedReasoningEfforts,
});
"#,
        );

        assert_eq!(result["hasDefault"], false);
        // Codex's native model select reads supportedReasoningEfforts unguarded,
        // so managed rows must expose the canonical empty array. No effort level
        // is invented: the descriptor still advertises no reasoning capability.
        assert_eq!(result["hasEfforts"], true);
        assert_eq!(result["efforts"], json!([]));
    }

    #[test]
    fn model_picker_clears_stale_effort_defaults_when_provider_advertises_no_levels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "xiaomi/mimo-v2.6-flash",
                "modelNames": [
                    "xiaomi/mimo-v2.6-flash",
                    "xiaomi/mimo-v2.6-pro"
                ],
                "models": [
                    {
                        "model": "xiaomi/mimo-v2.6-flash",
                        "defaultReasoningEffort": "medium"
                    },
                    {"model": "xiaomi/mimo-v2.6-pro"}
                ]
            }),
            r#"
const models = [];
patchModelArray(models, true);
JSON.stringify(models.map((model) => ({
  model: model.model,
  hasDefault: Object.prototype.hasOwnProperty.call(model, "defaultReasoningEffort"),
  hasEfforts: Object.prototype.hasOwnProperty.call(model, "supportedReasoningEfforts"),
  efforts: model.supportedReasoningEfforts,
})));
"#,
        );

        assert_eq!(
            result,
            json!([
                {
                    "model": "xiaomi/mimo-v2.6-flash",
                    "hasDefault": false,
                    "hasEfforts": true,
                    "efforts": []
                },
                {
                    "model": "xiaomi/mimo-v2.6-pro",
                    "hasDefault": false,
                    "hasEfforts": true,
                    "efforts": []
                }
            ])
        );
    }

    #[test]
    fn model_picker_matches_renderer_rows_by_canonical_slug_and_alias() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "gpt-6.1-sol-relay",
                "modelNames": ["gpt-6.1-sol-relay"],
                "models": [{
                    "model": "gpt-6.1-sol-relay",
                    "id": "openai/gpt-6.1-sol",
                    "canonicalSlug": "openai/gpt-6.1-sol-20260929",
                    "aliases": ["gpt-6.1-sol-openrouter"],
                    "supportedReasoningEfforts": [{"reasoningEffort": "high"}],
                    "defaultReasoningEffort": "high"
                }]
            }),
            r#"
const models = [{id: "openai/gpt-6.1-sol-20260929", displayName: "GPT 6.1 Sol"}];
patchModelArray(models);
JSON.stringify({
  model: models[0].model,
  id: models[0].id,
  canonicalSlug: models[0].canonicalSlug,
  aliases: models[0].aliases,
  efforts: models[0].supportedReasoningEfforts.map((item) => item.reasoningEffort),
});
"#,
        );

        assert_eq!(result["model"], "gpt-6.1-sol-relay");
        assert_eq!(result["id"], "openai/gpt-6.1-sol");
        assert_eq!(result["canonicalSlug"], "openai/gpt-6.1-sol-20260929");
        assert_eq!(result["aliases"], json!(["gpt-6.1-sol-openrouter"]));
        assert_eq!(result["efforts"], json!(["high"]));
    }

    #[test]
    fn model_picker_normalizes_reasoning_aliases_and_deduplicates_levels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "mixed-reasoning-aliases",
                "modelNames": ["mixed-reasoning-aliases"],
                "models": [{
                    "model": "mixed-reasoning-aliases",
                    "default_reasoning_level": "unsupported",
                    "supportedReasoningLevels": [
                        {"effort": "low"},
                        {"effort": "low", "description": "duplicate"},
                        {"reasoning_effort": "high"}
                    ]
                }]
            }),
            r#"
const models = [];
patchModelArray(models, true);
JSON.stringify({
  defaultEffort: models[0].defaultReasoningEffort,
  efforts: models[0].supportedReasoningEfforts,
  levels: models[0].supportedReasoningLevels,
});
"#,
        );

        assert_eq!(result["defaultEffort"], "low");
        assert_eq!(
            result["efforts"],
            json!([
                {"reasoningEffort": "low", "description": "low"},
                {"reasoningEffort": "high", "description": "high"}
            ])
        );
        assert_eq!(
            result["levels"],
            json!([
                {"effort": "low", "description": "low"},
                {"effort": "high", "description": "high"}
            ])
        );
    }

    #[test]
    fn model_picker_restores_catalog_efforts_after_renderer_preference_filters() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["sol-relay", "luna-relay", "plain-relay"],
                "models": [
                    {
                        "model": "sol-relay",
                        "defaultReasoningEffort": "high",
                        "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"]
                    },
                    {
                        "model": "luna-relay",
                        "supportedReasoningEfforts": [
                            {"reasoningEffort": "low"}, {"reasoningEffort": "medium"},
                            {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"},
                            {"reasoningEffort": "max"}
                        ]
                    },
                    {"model": "plain-relay"}
                ]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2", "catalog.json"];
const levels = ["low", "medium", "high", "xhigh"];
const official = {model: "official", supportedReasoningEfforts: [{reasoningEffort: "high"}]};
const filtered = {
  models: [
    {model: "sol-relay", defaultReasoningEffort: "high", supportedReasoningEfforts: levels.map(reasoningEffort => ({reasoningEffort}))},
    {model: "luna-relay", supportedReasoningEfforts: levels.map(reasoningEffort => ({reasoningEffort}))},
    {model: "plain-relay", defaultReasoningEffort: "high", supportedReasoningEfforts: [{reasoningEffort: "high"}]},
    official,
  ],
  hasModelSupportingMaxReasoningEffort: false,
  hasModelSupportingUltraReasoningEffort: false,
};
filtered.defaultModel = filtered.models[0];
const before = JSON.stringify(filtered);
const restored = restoreCodexCatalogReasoningSelection(key, filtered);
JSON.stringify({
  efforts: restored.models.map(model => model.supportedReasoningEfforts.map(level => level.reasoningEffort)),
  officialUnchanged: restored.models.includes(official),
  sourceUnchanged: JSON.stringify(filtered) === before,
  defaultIdentity: restored.defaultModel === restored.models[0],
  unknownHasDefault: "defaultReasoningEffort" in restored.models[2],
  max: restored.hasModelSupportingMaxReasoningEffort,
  ultra: restored.hasModelSupportingUltraReasoningEffort,
});
"#,
        );
        assert_eq!(
            result["efforts"],
            json!([
                ["low", "medium", "high", "xhigh", "max", "ultra"],
                ["low", "medium", "high", "xhigh", "max"],
                []
            ])
        );
        assert_eq!(result["officialUnchanged"], false);
        assert_eq!(result["sourceUnchanged"], true);
        assert_eq!(result["defaultIdentity"], true);
        assert_eq!(result["unknownHasDefault"], false);
        assert_eq!(result["max"], true);
        assert_eq!(result["ultra"], true);
    }

    #[test]
    fn model_picker_post_filter_projection_is_scoped_and_never_adds_models() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay", "excluded"],
                "models": [
                    {"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]},
                    {"model": "excluded", "enabled": false, "supported_reasoning_levels": ["ultra"]}
                ]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const excluded = {model: "excluded", supportedReasoningEfforts: []};
const filtered = {models: [{model: "relay", supportedReasoningEfforts: []}, excluded]};
const remote = key.map((value) => value === "local" ? "remote" : value);
const otherProvider = key.map((value) => value === "codex_model_router_v2" ? "openai" : value);
const copilot = key.map((value) => value === "chatgpt" ? "copilot" : value);
const result = restoreCodexCatalogReasoningSelection(key, filtered);
JSON.stringify({
  remoteUnchanged: restoreCodexCatalogReasoningSelection(remote, filtered) === filtered,
  providerUnchanged: restoreCodexCatalogReasoningSelection(otherProvider, filtered) === filtered,
  authUnchanged: restoreCodexCatalogReasoningSelection(copilot, filtered) === filtered,
  otherQueryUnchanged: restoreCodexCatalogReasoningSelection(["threads", "list", ...key], filtered) === filtered,
  rawUnchanged: restoreCodexCatalogReasoningSelection(key, {data: filtered.models}).data === filtered.models,
  excludedAbsent: !result.models.includes(excluded),
  absentNotAdded: restoreCodexCatalogReasoningSelection(key, {models: []}).models.length,
  nullUnchanged: restoreCodexCatalogReasoningSelection(key, null) === null,
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "remoteUnchanged": true, "providerUnchanged": true, "authUnchanged": true,
                "otherQueryUnchanged": true,
                "rawUnchanged": true, "excludedAbsent": true, "absentNotAdded": 0,
                "nullUnchanged": true
            })
        );
    }

    #[test]
    fn model_list_projection_replaces_native_rows_with_enabled_catalog_models() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["included"],
                "models": [{"model": "included", "enabled": true}]
            }),
            r#"
const models = [
  {model: "provider-fetched-but-not-included"},
  {model: "included"},
];
patchModelArray(models, true, true);
JSON.stringify(models.map((model) => model.model));
"#,
        );
        assert_eq!(result, json!(["included"]));
    }

    #[test]
    fn model_picker_query_observers_reproject_cached_and_future_filtered_results() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]}]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const data = {data: [{model: "relay", supportedReasoningEfforts: ["high", "max", "ultra"].map(reasoningEffort => ({reasoningEffort}))}]};
const filter = (raw) => ({models: raw.data.map(model => ({
  ...model, supportedReasoningEfforts: model.supportedReasoningEfforts.filter(level => level.reasoningEffort === "high"),
}))});
let notify = () => {};
let subscriptions = 0;
let optionUpdates = 0;
const observer = {
  options: {queryKey: key, select: filter},
  setOptions(options) {
    optionUpdates += 1;
    this.options = options;
    this.result = options.select(data);
    notify({type: "observerOptionsUpdated", query, observer: this});
  },
};
const query = {queryKey: key, observers: [observer]};
const cache = {getAll: () => [query], subscribe(callback) {subscriptions += 1; notify = callback; return () => {};}};
const efforts = () => observer.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
patchCodexModelReasoningQueryCache(cache);
const cached = efforts();
const firstUpdates = optionUpdates;
patchCodexModelReasoningQueryCache(cache);
const idempotent = optionUpdates === firstUpdates;
observer.setOptions({queryKey: key, select: raw => filter(raw)});
const replacedSelector = efforts();
state.payload = {...state.payload, models: [{model: "relay", supported_reasoning_levels: ["high", "max"]}]};
patchCodexModelReasoningQueryCache(cache);
const changedCatalog = efforts();
const later = {...observer, options: {queryKey: key, select: filter}};
query.observers.push(later);
notify({type: "observerAdded", query, observer: later});
const addedObserver = later.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
observer.setOptions({queryKey: ["models", "list", "remote", "chatgpt", 100, "codex_model_router_v2"], select: filter});
const movedRemote = efforts();
state.payload = {...state.payload, modelNames: [], models: []};
patchCodexModelReasoningQueryCache(cache);
JSON.stringify({cached, idempotent, subscriptions, replacedSelector, changedCatalog, addedObserver, movedRemote});
"#,
        );
        assert_eq!(result["cached"], json!(["high", "max", "ultra"]));
        assert_eq!(result["idempotent"], true);
        assert_eq!(result["subscriptions"], 1);
        assert_eq!(result["replacedSelector"], json!(["high", "max", "ultra"]));
        assert_eq!(result["changedCatalog"], json!(["high", "max"]));
        assert_eq!(result["addedObserver"], json!(["high", "max"]));
        assert_eq!(result["movedRemote"], json!(["high"]));
    }

    #[test]
    fn model_picker_prototype_projects_first_unsubscribed_snapshots_only_for_registered_queries() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{
                    "model": "relay",
                    "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"]
                }]
            }),
            r#"
const key = ["models", "list", "local", "apikey", 100, "redacted-session-id", "codex_model_router_v2", "catalog.json"];
const allEfforts = ["low", "medium", "high", "xhigh", "max", "ultra"];
const data = {data: [{
  model: "relay",
  supportedReasoningEfforts: allEfforts.map(reasoningEffort => ({reasoningEffort})),
}]};
const before = JSON.stringify(data);
const select = (raw) => ({models: raw.data.map(model => ({
  ...model,
  supportedReasoningEfforts: model.supportedReasoningEfforts.filter(level =>
    ["low", "medium", "high", "xhigh"].includes(level.reasoningEffort)),
}))});
const query = {queryKey: key, queryHash: "same-query-hash", state: {data}};
const foreignQuery = {queryKey: [...key], queryHash: query.queryHash, state: {data}};
let cacheSubscriptions = 0;
let observerSubscriptions = 0;
const cache = {
  getAll: () => [query],
  get: hash => hash === query.queryHash ? query : undefined,
  subscribe() { cacheSubscriptions += 1; return () => {}; },
};
class Observer {
  constructor(query, options) {
    this.query = query;
    this.setOptions(options);
  }
  createResult(query, options) {
    return {data: options.select(query.state.data)};
  }
  getCurrentResult() { return this.result; }
  getCurrentQuery() { return this.query; }
  getOptimisticResult(options) {
    this.result = this.createResult(this.query, options);
    return this.result;
  }
  setOptions(options) {
    this.options = options;
    this.result = this.createResult(this.query, options);
  }
  subscribe() { observerSubscriptions += 1; return () => {}; }
}
const patched = patchCodexModelReasoningQueryObserverPrototype(Observer.prototype);
const cacheRegistered = patchCodexModelReasoningQueryCache(cache);
const options = {queryKey: key, select};
const observer = new Observer(query, options);
const current = observer.getCurrentResult();
const optimistic = observer.getOptimisticResult(options);
const foreign = new Observer(foreignQuery, options);
const foreignCurrent = foreign.getCurrentResult();
const foreignOptimistic = foreign.getOptimisticResult(options);
const efforts = result => result.data.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
JSON.stringify({
  patched,
  cacheRegistered,
  current: efforts(current),
  optimistic: efforts(optimistic),
  foreignCurrent: efforts(foreignCurrent),
  foreignOptimistic: efforts(foreignOptimistic),
  max: current.data.hasModelSupportingMaxReasoningEffort,
  ultra: current.data.hasModelSupportingUltraReasoningEffort,
  cacheSubscriptions,
  observerSubscriptions,
  noObserverArrays: !("observers" in query) && !("observers" in foreignQuery),
  rawUnchanged: JSON.stringify(data) === before,
  sameKeyAndHash: JSON.stringify(query.queryKey) === JSON.stringify(foreignQuery.queryKey) && query.queryHash === foreignQuery.queryHash,
});
"#,
        );
        assert_eq!(
            result,
            json!({
                "patched": true,
                "cacheRegistered": true,
                "current": ["low", "medium", "high", "xhigh", "max", "ultra"],
                "optimistic": ["low", "medium", "high", "xhigh", "max", "ultra"],
                "foreignCurrent": ["low", "medium", "high", "xhigh"],
                "foreignOptimistic": ["low", "medium", "high", "xhigh"],
                "max": true,
                "ultra": true,
                "cacheSubscriptions": 1,
                "observerSubscriptions": 0,
                "noObserverArrays": true,
                "rawUnchanged": true,
                "sameKeyAndHash": true
            })
        );
    }

    #[test]
    fn model_picker_query_cache_cleanup_restores_owned_observers_before_reinjection() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max"]}]
            }),
            r#"
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const select = () => ({models: [{model: "relay", supportedReasoningEfforts: []}]});
const setOptions = function(options) {this.options = options; this.result = options.select();};
const getOptimisticResult = function() {};
const fetchOptimistic = function() {};
const observer = {options: {queryKey: key, select}, setOptions, getOptimisticResult, fetchOptimistic};
const query = {queryKey: key, observers: [observer]};
let unsubscribeCount = 0;
let notify = () => {};
const cache = {getAll: () => [query], subscribe(callback) {notify = callback; return () => {unsubscribeCount += 1;};}};
patchCodexModelReasoningQueryCache(cache);
const firstWrapper = observer.setOptions;
const externalOptimisticResult = function() {};
observer.getOptimisticResult = externalOptimisticResult;
state.reasoningQueryCaches.get(cache).dispose();
const restored = observer.setOptions === setOptions && observer.fetchOptimistic === fetchOptimistic && observer.options.select === select;
const externalPreserved = observer.getOptimisticResult === externalOptimisticResult;
state.reasoningQueryCaches.clear();
patchCodexModelReasoningQueryCache(cache);
const reinjected = observer.setOptions !== setOptions && observer.setOptions !== firstWrapper;
query.observers = [];
notify({type: "observerRemoved", query, observer});
const removedRestored = observer.setOptions === setOptions && observer.options.select === select;
JSON.stringify({restored, externalPreserved, reinjected, removedRestored, unsubscribeCount});
"#,
        );
        assert_eq!(
            result,
            json!({
                "restored": true, "externalPreserved": true, "reinjected": true,
                "removedRestored": true, "unsubscribeCount": 1
            })
        );
    }

    #[test]
    fn model_picker_preserves_grouped_key_display_and_provider_labels() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "gpt-6-sol--ccg-7f3d2b1a",
                "modelNames": ["gpt-6-sol--ccg-7f3d2b1a"],
                "models": [{
                    "model": "gpt-6-sol--ccg-7f3d2b1a",
                    "upstreamModel": "gpt-6-sol",
                    "apiKeyGroupId": "7f3d2b1a",
                    "displayName": "GPT 6 Sol [Sublyx key]",
                    "providerName": "Sublyx"
                }]
            }),
            r#"
const models = [{model: "gpt-6-sol--ccg-7f3d2b1a", displayName: "gpt-6-sol--ccg-7f3d2b1a"}];
patchModelArray(models);
JSON.stringify({
  model: models[0].model,
  displayName: models[0].displayName,
  providerName: models[0].providerName,
});
"#,
        );

        assert_eq!(result["model"], "gpt-6-sol--ccg-7f3d2b1a");
        assert_eq!(result["displayName"], "GPT 6 Sol [Sublyx key]");
        assert_eq!(result["providerName"], "Sublyx");
    }

    /// 回归：模型解锁器不能再给 React Intl 的 formats/defaultFormats/formatters
    /// 写入 defaultModel/useHiddenModels，否则 MessageFormat 缓存会因循环引用失败并回退
    /// 为未插值的 ICU source。
    #[test]
    fn model_picker_patch_core_does_not_pollute_react_intl_objects() {
        let result = run_model_picker_patch_core_probe(
            r#"
const intl = {
  formats: {number: {compact: {notation: "compact"}}},
  defaultFormats: {date: {short: {year: "numeric"}}},
  formatters: {cache: {message: {}}},
};
const before = JSON.stringify(intl);
const changed = [intl, intl.formats, intl.defaultFormats, intl.formatters]
  .map((value) => patchModelContainer(value));
JSON.stringify({before, after: JSON.stringify(intl), changed});
"#,
        );

        assert_eq!(result["before"], result["after"]);
        assert_eq!(result["changed"], json!([false, false, false, false]));
    }

    /// 已验证的模型门仍应补齐目录、解除隐藏并设置已有的默认模型字段；同时不能
    /// 凭空向 camelCase 容器追加 snake_case 控制字段。
    #[test]
    fn model_picker_patch_core_still_unlocks_explicit_model_gate() {
        let result = run_model_picker_patch_core_probe(
            r#"
const gate = {availableModels: ["gpt-5.6-sol"], useHiddenModels: true, defaultModel: null};
const changed = patchModelContainer(gate);
JSON.stringify({
  changed,
  availableModels: gate.availableModels,
  useHiddenModels: gate.useHiddenModels,
  defaultModel: gate.defaultModel?.model,
  hasSnakeCaseFlag: Object.prototype.hasOwnProperty.call(gate, "use_hidden_models"),
});
"#,
        );

        assert_eq!(result["changed"], true);
        assert_eq!(
            result["availableModels"],
            json!(["gpt-5.6-sol", "qwen3.6", "deepseek-v4-flash"])
        );
        assert_eq!(result["useHiddenModels"], false);
        assert_eq!(result["defaultModel"], "qwen3.6");
        assert_eq!(result["hasSnakeCaseFlag"], false);
    }

    #[test]
    fn model_picker_patch_core_uses_latest_shared_catalog_payload() {
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "defaultModel": "qwen3.8",
                "modelNames": ["qwen3.8"],
                "models": [{ "model": "qwen3.8", "hidden": false }]
            }),
            r#"
const first = [];
patchModelArray(first, true);
state.payload = {
  defaultModel: "deepseek-v4-flash",
  modelNames: ["deepseek-v4-flash", "deepseek-v4-vision"],
  models: [
    {model: "deepseek-v4-flash", hidden: false},
    {model: "deepseek-v4-vision", inputModalities: ["text", "image"], hidden: false},
  ],
};
const second = [];
patchModelArray(second, true);
JSON.stringify({
  first: first.map((model) => model.model),
  second: second.map((model) => model.model),
  modalities: second.find((model) => model.model === "deepseek-v4-vision")?.inputModalities,
});
"#,
        );

        assert_eq!(result["first"], json!(["qwen3.8"]));
        assert_eq!(
            result["second"],
            json!(["deepseek-v4-flash", "deepseek-v4-vision"])
        );
        assert_eq!(result["modalities"], json!(["text", "image"]));
    }

    #[test]
    fn model_picker_unlock_script_patches_renderer_whitelists() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("qwen3.6".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["qwen3.6".to_string(), "deepseek-v4-flash".to_string()],
            models: vec![json!({ "model": "qwen3.6", "hidden": false })],
        };
        let script = build_model_picker_unlock_script(&catalog);
        assert!(script.contains("qwen3.6"));
        assert!(script.contains("deepseek-v4-flash"));
        assert!(script.contains("\"catalogAvailable\":true"));
        assert!(script.contains("available_models"));
        assert!(script.contains("use_hidden_models: false"));
        assert!(script.contains("107580212"));
        assert!(script.contains("list-models-for-host"));
        assert!(script.contains("model/list"));
        assert!(script.contains("seenArrays: new Set()"));
        assert!(script.contains("patchModelContainer(result, true, projection)"));
        assert!(script.contains("patchModelContainer(nested, true, projection)"));
        assert!(script.contains("isModelListMethod(method)"));
        assert!(script.contains("await installAppServerPatch()"));
        assert!(script.contains("state.requestIds.get(requestId)"));
        assert!(script.contains("__ccSwitchCodexAppCompatibilityV9"));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
        assert!(script.contains("typeof rendererRuntimeFingerprint === \"string\""));
        assert!(script.contains("rehydrateStaleHistoryLineages(manager)"));
        assert!(
            script.contains("state.reactRequestClientPatchVersion = appServerRequestPatchVersion")
        );
        assert!(
            !script.contains("if (state.appServerPatchVersion !== appServerRequestPatchVersion)")
        );
        assert!(!script.contains(
            "if (state.reactRequestClientPatchVersion === appServerRequestPatchVersion) return"
        ));
        assert!(!script
            .contains("if (state.appServerPatchVersion === appServerRequestPatchVersion) return"));
        assert!(script.contains("2553103476"));
        assert!(script.contains("isGuardianV2FeatureTomlError(error)"));
        assert!(script.contains("guardianV2FallbackRequestParams"));
        assert!(script.contains("auth.setAuthMethod(\"chatgpt\")"));
        assert!(script.contains("state.requestHealthWarningsSuppressed"));
        assert!(script.contains("state.requestHealthWarningsSuppressed = Boolean(suppressed)"));
        assert!(script.contains("if (!state.requestHealthWarningsSuppressed) {"));
    }

    /// 验证新版历史兼容层同时恢复官方目录同步，并把 Desktop 的全量历史查询
    /// 明确投影为 `modelProviders: []`，不再受活动 Provider 桶影响。
    #[test]
    fn codex_app_compatibility_script_repairs_native_history_catalog() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("localThreadCatalog"));
        assert!(script.contains("requestStartupSync"));
        assert!(script.contains("readStatus"));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(script.contains("state.historySyncPromise = job"));
        assert!(script.contains("params?.modelProviders == null"));
        assert!(script.contains("if (params == null) return { modelProviders: [] }"));
        assert!(script.contains("modelProviders: []"));
        assert!(script.contains("getCompatibleThreadSortKey"));
        assert!(script.contains("document.getElementById(\"root\")"));
        assert!(!script.contains("document.querySelectorAll(\"*\")"));
        assert!(script.contains("module?.appServices?.localThreadCatalog"));
        assert!(script.contains(".filter((script) => script.type === \"module\")"));
        assert!(script.contains(".map(sameOriginJavascriptAssetUrl)"));
        assert!(script.contains("const url = await assetUrl(namePart)"));
        assert!(script.contains("return await import(url)"));
        assert!(!script.contains("fetch(url)"));
        assert!(!script.contains("source.matchAll("));
        assert!(!script.contains("document.querySelectorAll(\"link[href]\")"));
        assert!(!script.contains("await state.historyQueryRefreshPromise"));
        assert!(!script.contains("await state.historyLineageHydrationPromise"));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(script.contains("state.historyQueryRefreshCompleted = true"));
    }

    #[test]
    fn codex_app_compatibility_does_not_block_model_picker_on_history_refresh() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains("state.historyQueryRefreshPromise = Promise.resolve()"));
        assert!(script.contains("state.historyQueryRefreshCompleted = true"));
        assert!(!script.contains("await state.historyQueryRefreshPromise"));
        assert!(!script.contains("await state.historyLineageHydrationPromise"));
        assert!(!script.contains("await state.historySyncPromise"));
        assert!(!script.contains("await triggerLocalThreadCatalogSync("));
        assert!(script.contains("void triggerLocalThreadCatalogSync()"));
        assert!(script.contains(
            "if (state.runtimeGeneration === installationGeneration && !state.interval)"
        ));
    }

    fn renderer_lifecycle_test_setup() -> &'static str {
        r#"
globalThis.__historyAttempts = 0;
globalThis.__delayedDiscovery = [];
const client = {
  hostId: "local",
  sendRequest: async () => ({data: []}),
  getCompatibleThreadSortKey() {},
  supportsPaginatedThreadHistory() {},
};
const manager = {
  requestClient: client,
  threadStore: {
    refreshRecentConversations: async () => {
      if (++globalThis.__historyAttempts === 1) throw new Error("temporary history failure");
    },
  },
};
const root = {
  childNodes: [],
  __reactContainerTest: {memoizedProps: {manager}},
};
const document = {
  scripts: [],
  body: root,
  documentElement: root,
  getElementById: id => id === "root" ? root : null,
  querySelectorAll: () => [],
};
const window = {
  dispatchEvent() {},
  addEventListener() {},
  removeEventListener() {},
};
const localStorage = {getItem: () => null, setItem() {}, removeItem() {}};
const performance = {now: () => 0, getEntriesByType: () => []};
const setInterval = callback => { globalThis.__heartbeat = callback; return 1; };
const clearInterval = () => {};
const setTimeout = callback => {
  if (globalThis.__deferDiscovery) __delayedDiscovery.push(callback);
  else callback();
  return 1;
};
const clearTimeout = () => {};
"#
    }

    #[test]
    fn stalled_native_history_rpc_does_not_block_renderer_installation() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let fingerprint = "stalled-native-history-test";
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script =
            assemble_codex_renderer_runtime_script(payload, false, true, false, fingerprint);
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
let nativeSyncCalls = 0;
const localThreadCatalog = {{
  readStatus: async () => ({{ hosts: [{{ hostId: "local", isComplete: false }}] }}),
  requestStartupSync: () => {{
    nativeSyncCalls += 1;
    return new Promise(() => {{}});
  }},
}};
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: {fingerprint:?},
  modulePromises: new Map([
    ["rpc-", Promise.resolve({{ appServices: {{ localThreadCatalog }} }})],
  ]),
}};
const installation = {script};
void installation.then(
  (result) => {{ globalThis.__installationStatus = result.status; }},
  (error) => {{ globalThis.__installationStatus = String(error); }},
);
"#
            ))
            .expect("start renderer with a stalled history RPC");
        });
        while runtime
            .execute_pending_job()
            .expect("run renderer and native history jobs")
        {}
        context.with(|ctx| {
            let installed: Option<String> = ctx.eval("globalThis.__installationStatus").unwrap();
            assert_eq!(installed.as_deref(), Some("ok"));
            assert_eq!(ctx.eval::<u32, _>("nativeSyncCalls").unwrap(), 1);
            assert!(ctx
                .eval::<bool, _>(format!(
                    "Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].historySyncPromise) && typeof globalThis.__heartbeat === 'function'"
                ))
                .unwrap());
        });
    }

    #[test]
    fn reaudit_renderer_continuation_requires_verified_request_hook() {
        for mode in ["frozen", "nonwritable", "mutable_inherited", "legacy_hook"] {
            let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
            let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
            let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
            let script = assemble_codex_renderer_runtime_script(
                payload,
                false,
                true,
                false,
                "verified-request-hook-test",
            );
            let setup = renderer_lifecycle_test_setup();
            context.with(|ctx| {
                ctx.eval::<(), _>(format!(
                    r#"
{setup}
const mode = {mode:?};
let reads = 0;
let starts = 0;
let legacyCalls = 0;
const request = async (method, params) => {{
  if (method === "turn/start") {{
    starts += 1;
    return {{ turn: {{ id: "continued-turn" }} }};
  }}
  if (method === "thread/read") {{
    reads += 1;
    if (params.includeTurns !== false) throw new Error("Recovery must request metadata only");
    return {{ thread: {{ id: "exact-thread", model: "worker", status: {{ type: "idle" }}, turns: [] }} }};
  }}
  if (method === "thread/turns/list") return {{data: [{{id: "newer-failed-turn", status: "failed", error: {{message: "Our servers are currently overloaded"}}, items: [], itemsView: "notLoaded"}}], nextCursor: null}};
  throw new Error("Unexpected recovery RPC");
}};
if (mode === "mutable_inherited") {{
  delete client.sendRequest;
  delete client.getCompatibleThreadSortKey;
  delete client.supportsPaginatedThreadHistory;
  Object.setPrototypeOf(client, {{sendRequest: request, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}}}});
}} else if (mode === "legacy_hook") {{
  // Pre-metadata releases installed a named wrapper with this transport shape.
  const original = request;
  const rememberCodexUserTurnAction = () => {{legacyCalls += 1; throw new Error("The legacy wrapper must not be stacked");}};
  const normalizeAppServerRequestParams = (_method, params) => params;
  const appServerMethod = (method) => method;
  const patchAppServerResult = (_method, result) => result;
  client.__ccSwitchOriginalSendRequest = original;
  client.__ccSwitchModelRequestPatch = "13";
  client.sendRequest = async function ccSwitchPatchedSendRequest(method, params, options) {{
    rememberCodexUserTurnAction(method, params);
    const normalizedParams = normalizeAppServerRequestParams(method, params);
    const result = await original(method, normalizedParams, options);
    return patchAppServerResult(appServerMethod(method, params), result);
  }};
}} else {{
  client.sendRequest = request;
  if (mode === "frozen") Object.freeze(client);
  else Object.defineProperty(client, "sendRequest", {{value: request, writable: false, configurable: false}});
}}
const installation = {script};
void installation.then(async () => {{
  const state = window[{MODEL_PICKER_PATCH_KEY:?}];
  const retainedBeforeProbe = state.appServerClients.includes(client);
  // A retained legacy/unpatchable client must be rejected at the mutation
  // boundary too, not only omitted by a successful discovery pass.
  if (mode === "frozen" || mode === "nonwritable") {{
    state.appServerClients.push(client);
    await client.sendRequest("turn/start", {{threadId: "exact-thread", input: [{{type:"text", text:"a newer user question"}}]}});
  }}
  globalThis.__deferDiscovery = true;
  state.startCodexContinuation("exact-thread", "old-request-recovery", "worker", Date.now() - 1000);
  for (let n = 0; n < 256; n += 1) {{
    const job = state.readCodexContinuationJob("old-request-recovery");
    if (job?.status === "prepared") state.commitCodexContinuation("old-request-recovery");
    if (job?.status === "completed") {{
      globalThis.__verifiedHookProbe = JSON.stringify({{retainedBeforeProbe, reads, starts, legacyCalls, submitted: job.submitted, mutationAttempted: job.mutationAttempted}});
      return;
    }}
    await Promise.resolve();
  }}
  throw new Error("The hook-ownership probe did not finish");
}}, error => {{globalThis.__verifiedHookProbeError = String(error);}});
"#
                ))
                .expect("start real renderer hook-ownership probe");
            });
            while runtime
                .execute_pending_job()
                .expect("run hook-ownership jobs")
            {}
            context.with(|ctx| {
                let result: Value = serde_json::from_str(
                    &ctx.eval::<String, _>("globalThis.__verifiedHookProbe || globalThis.__verifiedHookProbeError")
                        .expect("read hook-ownership probe"),
                )
                .expect("parse hook-ownership probe");
                assert_eq!(
                    result,
                    if mode == "mutable_inherited" || mode == "legacy_hook" {
                        json!({"retainedBeforeProbe": true, "reads": 3, "starts": 1, "legacyCalls": 0, "submitted": true, "mutationAttempted": true})
                    } else {
                        json!({"retainedBeforeProbe": false, "reads": 0, "starts": 1, "legacyCalls": 0, "submitted": false, "mutationAttempted": false})
                    },
                    "request-hook ownership must be authoritative for {mode} clients"
                );
            });
        }
    }

    #[test]
    fn reaudit_background_history_failure_is_handled_and_retried_without_stopping_picker() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let unhandled = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
        let rejection_count = unhandled.clone();
        runtime.set_host_promise_rejection_tracker(Some(Box::new(move |_, _, _, handled| {
            rejection_count.fetch_add(if handled { -1 } else { 1 }, Ordering::SeqCst);
        })));
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = assemble_codex_renderer_runtime_script(
            r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#,
            false,
            true,
            false,
            "reaudit-runtime",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                "{setup}\nconst installation = {script}\ninstallation.then(value => {{globalThis.__installation = value;}}, error => {{globalThis.__installationError = String(error);}});"
            ))
            .expect("start actual renderer runtime");
        });
        while runtime.execute_pending_job().expect("run renderer jobs") {}
        context.with(|ctx| {
            let status: String = ctx.eval("globalThis.__installation?.status || globalThis.__installationError").unwrap();
            assert_eq!(status, "ok");
            let first: Value = serde_json::from_str(
                &ctx.eval::<String, _>(format!(
                    "JSON.stringify({{attempts: __historyAttempts, running: Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval), failures: window[{MODEL_PICKER_PATCH_KEY:?}].failures}})"
                )).unwrap()
            ).unwrap();
            assert_eq!(first["attempts"], 1);
            assert_eq!(first["running"], true);
            assert!(first["failures"].as_array().unwrap().contains(&json!("temporary history failure")));
        });
        assert_eq!(
            unhandled.load(Ordering::SeqCst),
            0,
            "optional history work must not leave an unhandled rejection"
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].lastReactFullScanAt = 0; __heartbeat();"
            ))
            .unwrap();
        });
        while runtime.execute_pending_job().expect("run retry jobs") {}
        context.with(|ctx| {
            let retried: bool = ctx.eval(format!(
                "__historyAttempts === 2 && window[{MODEL_PICKER_PATCH_KEY:?}].historyQueryRefreshCompleted === true && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap();
            assert!(retried, "the next discovery pass must retry failed optional history work");
        });
        assert_eq!(unhandled.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn picker_scope_discovery_does_not_block_installation_or_heartbeat() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker","supported_reasoning_levels":["high","max","ultra"]}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "scoped-discovery-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
let fiber = root.__reactContainerTest;
for (let depth = 0; depth < 150; depth += 1) {{
  fiber.child = {{}};
  fiber = fiber.child;
}}
globalThis.__deferDiscovery = true;
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  modulePromises: new Map([["app-shared-", Promise.resolve({{}})]]),
}};
const installation = {script}
installation.then(() => {{ globalThis.__installationCompleted = true; }});
"#
            ))
            .expect("start renderer with paused scope discovery");
        });
        while runtime.execute_pending_job().expect("run renderer jobs") {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>("__delayedDiscovery.length > 0").unwrap());
            assert!(ctx.eval::<bool, _>(format!(
                "globalThis.__installationCompleted === true && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap(), "scope discovery must not hold installation or its heartbeat open");
            ctx.eval::<(), _>(
                "globalThis.__deferDiscovery = false; for (const resume of __delayedDiscovery.splice(0)) resume();"
            ).unwrap();
        });
        while runtime
            .execute_pending_job()
            .expect("finish scope discovery")
        {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].scopedAppServerDiscoveryPromise === null && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap());
        });
    }

    #[test]
    fn reaudit_superseded_renderer_discovery_cannot_replace_newer_request_hooks() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let old =
            assemble_codex_renderer_runtime_script(payload, false, true, false, "old-runtime");
        let new =
            assemble_codex_renderer_runtime_script(payload, false, true, false, "new-runtime");
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"{setup}
root.__reactContainerTest.memoizedProps = {{
  entries: [...Array.from({{length: 1200}}, () => ({{}})), manager],
}};
globalThis.__deferDiscovery = true;
const oldInstallation = {old}
oldInstallation.then(() => {{ globalThis.__oldCompleted = true; }});
"#
            ))
            .expect("start old runtime with paused discovery");
        });
        while runtime.execute_pending_job().expect("run old runtime jobs") {}
        context.with(|ctx| {
            assert!(ctx
                .eval::<bool, _>("__delayedDiscovery.length > 0 && !globalThis.__oldCompleted")
                .unwrap());
            ctx.eval::<(), _>(format!(
                "globalThis.__deferDiscovery = false;\nconst newInstallation = {new}\nnewInstallation.then(() => {{ globalThis.__newCompleted = true; }});"
            ))
            .expect("install replacement runtime");
        });
        while runtime.execute_pending_job().expect("run new runtime jobs") {}
        context.with(|ctx| {
            assert!(ctx
                .eval::<bool, _>(
                    "globalThis.__newCompleted === true && client.__ccSwitchModelRequestPatch === 'new-runtime'"
                )
                .unwrap());
            ctx.eval::<(), _>("for (const resume of __delayedDiscovery.splice(0)) resume();")
                .unwrap();
        });
        while runtime
            .execute_pending_job()
            .expect("resume old runtime jobs")
        {}
        context.with(|ctx| {
            assert!(ctx.eval::<bool, _>("globalThis.__oldCompleted === true").unwrap());
            let fingerprint: String = ctx.eval("client.__ccSwitchModelRequestPatch").unwrap();
            assert_eq!(
                fingerprint, "new-runtime",
                "a superseded async discovery must not reinstall its captured request hooks"
            );
            let running: bool = ctx.eval(format!(
                "window[{MODEL_PICKER_PATCH_KEY:?}].rendererRuntimeFingerprint === 'new-runtime' && Boolean(window[{MODEL_PICKER_PATCH_KEY:?}].interval)"
            )).unwrap();
            assert!(running);
            ctx.eval::<(), _>(format!(
                "const duplicateInstallation = {new}\nduplicateInstallation.then(() => client.sendRequest('model/list', {{}})).then(result => {{ globalThis.__duplicateModels = result.data.map(model => model.model); }});"
            )).expect("repeat the current runtime installation");
        });
        while runtime
            .execute_pending_job()
            .expect("run duplicate runtime jobs")
        {}
        context.with(|ctx| {
            let models: String = ctx
                .eval("JSON.stringify(globalThis.__duplicateModels)")
                .unwrap();
            assert_eq!(
                models, r#"["worker"]"#,
                "same-fingerprint reinjection must retain working request hooks"
            );
        });
    }

    /// The renderer heartbeat must not synchronously walk every DOM node and the
    /// complete React object graph. New app-server clients are discovered from
    /// the cached module on every heartbeat; React traversal is an incremental,
    /// idle-time fallback with one in-flight job and an observer-backed dirty set.
    #[test]
    fn codex_app_compatibility_heartbeat_does_not_repeat_full_react_scan() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
        assert!(script.contains("refreshCodexScopedAppServerClients("));
        assert!(script.contains("const patchedCaches = new Set()"));
        assert!(script.contains("patchCodexModelReasoningQueryCacheOnce(cache, patchedCaches)"));
        assert!(script.contains("clearInterval(state.interval)"));
        assert!(script.contains("const patchAppServerModuleClients"));
        assert!(script.contains("state.reactDiscoveryPromise"));
        assert!(script.contains("requestIdleCallback"));
        assert!(script.contains("const sliceDeadline = monotonicNow() + 4"));
        assert!(script.contains("sliceCount < 800"));
        assert!(script.contains("state.lastReactFullScanAt || 0) >= 30000"));
        assert!(script.contains("state.lastReactIncrementalScanAt || 0) >= 5000"));
        assert!(script.contains("new MutationObserver"));
        assert!(
            script.contains("modulePatched = patchAppServerModuleClients(module, patchedCaches)")
        );
        assert!(script.contains("patchCodexModelReasoningQueryClient(value, patchedCaches)"));
        assert!(script.contains("state.scopedAppServerScopeCandidates = new Set()"));
        assert!(script.contains("state.scopedAppServerRegistryClasses = []"));
        assert!(script.contains("state.scopedAppServerRegistryInstances = new Set()"));
        assert!(script.contains("for (const cache of state.reasoningQueryCaches?.keys() || [])"));
        assert!(script.contains("state.reactInitialDiscoveryCompleted = false"));
        assert!(script.contains("for (const cache of reasoningQueryCachesToRebind)"));
        assert!(script.contains("if (typeof entry?.dispose !== \"function\") continue"));
        assert!(!script.contains("document.querySelectorAll(\"*\")"));
        assert!(
            !script.contains("if (state.appServerPatchVersion !== appServerRequestPatchVersion)")
        );
        assert!(!script.contains("patched += patchReactAppServerClients();"));
        assert!(!script.contains(
            "if (state.historyQueryRefreshCompleted) patched += patchReactAppServerClients()"
        ));
    }

    #[test]
    fn fallback_query_client_discovery_reprojects_retained_caches_without_rpc_getters() {
        let discovery_core = app_server_module_client_discovery_core_script();
        let result = run_model_picker_patch_core_probe_with_payload(
            json!({
                "modelProvider": "codex_model_router_v2",
                "modelNames": ["relay"],
                "models": [{"model": "relay", "supported_reasoning_levels": ["high", "max", "ultra"]}]
            }),
            &format!(
                r#"
const patchRequestClient = () => false;
const recordFailure = (error) => {{ throw error; }};
{discovery_core}
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const observer = {{
  options: {{queryKey: key, select: () => ({{models: [{{model: "relay", supportedReasoningEfforts: []}}]}})}},
  setOptions(options) {{ this.options = options; this.result = options.select(); }},
}};
const cache = {{getAll: () => [{{queryKey: key, observers: [observer]}}], subscribe: () => () => {{}}}};
class QueryClient {{ getQueryCache() {{ return cache; }} getQueryData() {{}} setQueryData() {{}} }}
let propertyReads = 0;
const rpc = new Proxy({{}}, {{get() {{ propertyReads += 1; return () => {{}}; }}}});
const getter = {{get getQueryCache() {{ propertyReads += 1; throw new Error("must not read getter"); }}}};
patchAppServerModuleClients({{queryClient: new QueryClient(), rpc, getter}});
const efforts = () => observer.result.models[0].supportedReasoningEfforts.map(level => level.reasoningEffort);
const first = efforts();
state.payload = {{...state.payload, models: [{{model: "relay", supported_reasoning_levels: ["high", "max"]}}]}};
for (const retained of state.reasoningQueryCaches.keys()) patchCodexModelReasoningQueryCache(retained);
JSON.stringify({{first, refreshed: efforts(), caches: state.reasoningQueryCaches.size, propertyReads}});
"#
            ),
        );
        assert_eq!(
            result,
            json!({
                "first": ["high", "max", "ultra"],
                "refreshed": ["high", "max"],
                "caches": 1,
                "propertyReads": 0
            })
        );
    }

    #[test]
    fn app_server_module_discovery_patches_a_replaced_signal_client() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
const patchRequestClient = (client) => {{
  if (!client || typeof client.sendRequest !== "function") return false;
  patched.push(client.id);
  return true;
}};
{}
let current = {{ id: "first", sendRequest() {{}}, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}} }};
const module = {{ signal: {{ get: () => current }} }};
const firstCount = patchAppServerModuleClients(module);
const firstClient = current;
const firstOwnerBeforeReplacement = codexAppServerClientHasCurrentOwner(firstClient);
current = {{ id: "second", sendRequest() {{}}, getCompatibleThreadSortKey() {{}}, supportsPaginatedThreadHistory() {{}} }};
const firstOwnerAfterReplacement = codexAppServerClientHasCurrentOwner(firstClient);
const secondCount = patchAppServerModuleClients(module);
JSON.stringify({{ firstCount, secondCount, patched, firstOwnerBeforeReplacement, firstOwnerAfterReplacement, retained: state.appServerClients.map(client => client.id) }});
"#,
            app_server_module_client_discovery_core_script()
        );

        context.with(|ctx| {
            let json_text: String = ctx.eval(script).expect("execute module discovery core");
            let result: Value =
                serde_json::from_str(&json_text).expect("parse module discovery result");
            assert_eq!(result["firstCount"], 1);
            assert_eq!(result["secondCount"], 1);
            assert_eq!(result["patched"], json!(["first", "second"]));
            assert_eq!(result["firstOwnerBeforeReplacement"], true);
            assert_eq!(result["firstOwnerAfterReplacement"], false);
            assert_eq!(result["retained"], json!(["second"]));
        });
    }

    #[test]
    fn app_server_module_discovery_does_not_invoke_rpc_proxy_properties() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
let propertyReads = 0;
let patched = 0;
const patchRequestClient = () => {{ patched += 1; return true; }};
{}
const rpc = new Proxy({{}}, {{ get() {{ propertyReads += 1; return () => {{ throw new Error("an arbitrary RPC must not be called"); }}; }} }});
const count = patchAppServerModuleClients({{ rpc, map: new Map() }});
JSON.stringify({{ count, patched, propertyReads, client: looksLikeAppServerRequestClient(rpc) }});
"#,
            app_server_module_client_discovery_core_script()
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute RPC exclusion probe");
            let result: Value = serde_json::from_str(&result).expect("parse RPC exclusion result");
            assert_eq!(
                result,
                json!({ "count": 0, "patched": 0, "propertyReads": 0, "client": false })
            );
        });
    }

    #[test]
    fn webpack_discovery_retains_initialized_app_server_registry_candidates() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const recordFailure = () => {{}};
const patchCodexModelReasoningQueryObserverPrototype = () => {{}};
{}
{}
class AppServerRegistry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
const runtime = () => {{}};
runtime.c = {{
  registry: {{ exports: {{ AppServerRegistry }} }}
}};
const result = codexInitializedWebpackPickerCandidates([{{ __webpack_require__: runtime }}]);
JSON.stringify({{ registryCount: result.registries.length, registry: result.registries[0] === AppServerRegistry }});
"#,
            app_server_module_client_discovery_core_script(),
            include_str!("resources/codex_desktop/webpack_discovery.js")
        );
        context.with(|ctx| {
            let json_text: String = ctx
                .eval(script)
                .expect("execute webpack registry discovery probe");
            let result: Value =
                serde_json::from_str(&json_text).expect("parse webpack registry result");
            assert_eq!(result, json!({ "registryCount": 1, "registry": true }));
        });
    }

    #[test]
    fn app_server_module_discovery_finds_deep_scoped_local_clients_and_observes_replacement() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
let registryMutations = 0;
let queryClientReads = 0;
let scopeScans = 0;
let rootIdentityReads = 0;
const patchRequestClient = (client) => {{ patched.push(client.id); return true; }};
const monotonicNow = () => 1;
const yieldReactDiscovery = async () => {{ scopeScans += 1; }};
const recordFailure = (error) => {{ throw error; }};
const document = {{ getElementById(id) {{ rootIdentityReads += 1; return id === "root" ? root : null; }} }};
class Client {{
  constructor(id) {{ this.id = id; this.hostId = "local"; }}
  sendRequest() {{}}
  getCompatibleThreadSortKey() {{}}
  supportsPaginatedThreadHistory() {{}}
}}
let manager = {{ requestClient: new Client("first") }};
const scope = {{ chain: {{}}, node: {{}}, get queryClient() {{ queryClientReads += 1; return {{}}; }}, get: () => manager, set() {{}}, watch() {{}} }};
const current = {{}};
let leaf = current;
for (let index = 0; index < 150; index += 1) {{ leaf.child = {{}}; leaf = leaf.child; }}
// Current Fiber bindings are own-data fields, never arbitrary accessors.
// One yielded deep traversal distinguishes discovery from cheap exact-root
// and retained-provenance checks on the subsequent stable-root fast paths.
leaf.memoizedState = {{ memoizedState: {{ current: scope }} }};
const root = {{ childNodes: [], __reactContainerTest: {{ stateNode: {{ current }} }} }};
const window = {{ __codexRoot: {{ _internalRoot: {{ current }} }} }};
class Registry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getDefault() {{}}
  getImplForHostId() {{}}
}}
class UntrustedRegistry {{
  constructor(scope) {{ registryMutations += 1; this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getDefault() {{}}
  getImplForHostId() {{}}
}}
{}
void (async () => {{
  const module = {{ minifiedExport: Registry, unrelatedFactory: UntrustedRegistry }};
  const firstCount = await patchCodexScopedAppServerClients(module);
  manager = {{ requestClient: new Client("second") }};
  const secondCount = await patchCodexScopedAppServerClients(module);
  manager = {{ requestClient: {{ ...new Client("remote"), hostId: "remote" }} }};
  const remoteCount = await patchCodexScopedAppServerClients(module);
  globalThis.__scopedClientDiscoveryResult = JSON.stringify({{ firstCount, secondCount, remoteCount, patched, registryMutations, scopeScans, rootIdentityReads, queryClientReads }});
}})();
"#,
            app_server_module_client_discovery_core_script()
        );
        context.with(|ctx| {
            ctx.eval::<(), _>(script)
                .expect("start scoped discovery probe")
        });
        while runtime
            .execute_pending_job()
            .expect("execute scoped discovery job")
        {}
        context.with(|ctx| {
            let result: String = ctx.eval("globalThis.__scopedClientDiscoveryResult").expect("read scoped discovery result");
            let result: Value = serde_json::from_str(&result).expect("parse scoped discovery result");
            // The initial traversal revalidates its exact root at publication.
            // Subsequent legacy passes reuse that inventory without another walk.
            assert_eq!(result, json!({ "firstCount": 1, "secondCount": 1, "remoteCount": 0, "patched": ["first", "second"], "registryMutations": 0, "scopeScans": 1, "rootIdentityReads": 4, "queryClientReads": 3 }));
        });
    }

    #[test]
    fn app_server_scoped_discovery_uses_runtime_registry_instances_without_optional_methods() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = format!(
            r#"
const state = {{}};
const patched = [];
let queryClientReads = 0;
const patchRequestClient = (client) => {{ patched.push(client.id); return true; }};
const monotonicNow = () => 1;
const yieldReactDiscovery = async () => {{}};
const recordFailure = (error) => {{ throw error; }};
const document = {{ getElementById() {{ return null; }} }};
class Client {{
  constructor(id) {{ this.id = id; this.hostId = "local"; }}
  sendRequest() {{}}
  getCompatibleThreadSortKey() {{}}
  supportsPaginatedThreadHistory() {{}}
}}
const manager = {{ requestClient: new Client("runtime-instance") }};
const scope = {{ chain: {{}}, node: {{}}, get queryClient() {{ queryClientReads += 1; return {{}}; }}, get: () => manager, set() {{}}, watch() {{}} }};
class RuntimeRegistry {{
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{}}
  getImplForHostId(host) {{ return this.scope.get(host); }}
}}
const current = {{ memoizedProps: {{ appServerRegistry: new RuntimeRegistry(scope) }} }};
const window = {{ __codexRoot: {{ _internalRoot: {{ current }} }} }};
const module = {{}};
{}
void (async () => {{
  const count = await patchCodexScopedAppServerClients(module);
  globalThis.__runtimeRegistryResult = JSON.stringify({{ count, patched, queryClientReads }});
}})();
"#,
            app_server_module_client_discovery_core_script()
        );
        context
            .with(|ctx| ctx.eval::<(), _>(script))
            .expect("start runtime registry discovery probe");
        while runtime
            .execute_pending_job()
            .expect("execute runtime registry discovery job")
        {}
        context.with(|ctx| {
            let result: String = ctx
                .eval("globalThis.__runtimeRegistryResult")
                .expect("read runtime registry discovery result");
            let result: Value =
                serde_json::from_str(&result).expect("parse runtime registry result");
            assert_eq!(
                result,
                json!({ "count": 1, "patched": ["runtime-instance"], "queryClientReads": 1 })
            );
        });
    }

    #[test]
    fn renderer_discovery_uses_app_server_manager_hooks_chunk() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "app-server-manager-hooks-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"
{setup}
const scope = {{
  chain: {{}}, node: {{}}, queryClient: {{
    getQueryCache() {{ return {{ getAll: () => [] }}; }},
    getQueryData() {{}}, setQueryData() {{}},
  }},
  get(key) {{ return key === "local" ? manager : []; }},
  set() {{}}, watch() {{}},
}};
root.__reactContainerTest.memoizedProps.scope = scope;
class AppServerRegistry {{
  scope;
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
// Model initialized imports owned by this exact current runtime. A mismatched
// fingerprint must still invalidate them (covered by reinjection tests).
document.baseURI = "https://codex.test/index.html";
document.scripts = [
  {{src: "https://codex.test/assets/app-shared-fixture.js", type: "module"}},
  {{src: "https://codex.test/assets/app-server-manager-hooks-fixture.js", type: "module"}},
];
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: "app-server-manager-hooks-test",
  modulePromises: new Map([
    ["app-shared-", Promise.resolve({{}})],
    ["app-server-manager-hooks-", Promise.resolve({{AppServerRegistry}})],
  ]),
}};
const installation = {script};
installation.then(value => {{ globalThis.__fallbackInstallation = value; }}, error => {{ globalThis.__fallbackInstallationError = String(error); }});
"#
            ))
            .expect("start app-server-manager-hooks probe");
        });
        while runtime
            .execute_pending_job()
            .expect("run app-server-manager-hooks jobs")
        {}
        context.with(|ctx| {
            let result: Value = serde_json::from_str(
                &ctx
                    .eval::<String, _>(format!(
                        r#"JSON.stringify({{
                          status: globalThis.__fallbackInstallation?.status || null,
                          error: globalThis.__fallbackInstallationError || null,
                          appServerPatchInstalled: window[{MODEL_PICKER_PATCH_KEY:?}]?.appServerPatchInstalled || false,
                          clientCount: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerDiscovery?.clientCount || 0,
                          initializedRegistry: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerRegistryClasses?.includes(AppServerRegistry) || false,
                        }})"#
                    ))
                    .expect("read app-server-manager-hooks result"),
            )
            .expect("parse app-initial fallback result");
            assert_eq!(result["status"], "ok");
            assert_eq!(result["error"], Value::Null);
            assert_eq!(result["appServerPatchInstalled"], true);
            assert_eq!(result["clientCount"], 1);
            assert_eq!(result["initializedRegistry"], true);
        });
    }

    #[test]
    fn renderer_discovery_falls_back_to_app_initial_registry_chunk() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = r#"{"modelProvider":"codex_model_router_v2","catalogAvailable":true,"modelNames":["worker"],"models":[{"model":"worker"}]}"#;
        let script = assemble_codex_renderer_runtime_script(
            payload,
            false,
            true,
            false,
            "app-initial-fallback-test",
        );
        let setup = renderer_lifecycle_test_setup();
        context.with(|ctx| {
            ctx.eval::<(), _>(format!(
                r#"
{setup}
const scope = {{
  chain: {{}}, node: {{}}, queryClient: {{
    getQueryCache() {{ return {{ getAll: () => [] }}; }},
    getQueryData() {{}}, setQueryData() {{}},
  }},
  get(key) {{ return key === "local" ? manager : []; }},
  set() {{}}, watch() {{}},
}};
root.__reactContainerTest.memoizedProps.scope = scope;
class AppServerRegistry {{
  scope;
  constructor(scope) {{ this.scope = scope; }}
  getForHostId(host) {{ return this.scope.get(host); }}
  getImplForHostId(host) {{ return this.scope.get(host); }}
  getAll() {{ return []; }}
}}
// Model initialized imports owned by this exact current runtime. A mismatched
// fingerprint must still invalidate them (covered by reinjection tests).
document.baseURI = "https://codex.test/index.html";
document.scripts = [
  {{src: "https://codex.test/assets/app-shared-fixture.js", type: "module"}},
  {{src: "https://codex.test/assets/app-initial-fixture.js", type: "module"}},
];
window[{MODEL_PICKER_PATCH_KEY:?}] = {{
  rendererRuntimeFingerprint: "app-initial-fallback-test",
  modulePromises: new Map([
    ["app-shared-", Promise.resolve({{}})],
    ["app-initial-", Promise.resolve({{AppServerRegistry}})],
  ]),
}};
const installation = {script};
installation.then(value => {{ globalThis.__fallbackInstallation = value; }}, error => {{ globalThis.__fallbackInstallationError = String(error); }});
"#
            ))
            .expect("start app-initial fallback probe");
        });
        while runtime
            .execute_pending_job()
            .expect("run app-initial fallback jobs")
        {}
        context.with(|ctx| {
            let result: Value = serde_json::from_str(
                &ctx
                    .eval::<String, _>(format!(
                        r#"JSON.stringify({{
                          status: globalThis.__fallbackInstallation?.status || null,
                          error: globalThis.__fallbackInstallationError || null,
                          appServerPatchInstalled: window[{MODEL_PICKER_PATCH_KEY:?}]?.appServerPatchInstalled || false,
                          clientCount: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerDiscovery?.clientCount || 0,
                          initializedRegistry: window[{MODEL_PICKER_PATCH_KEY:?}]?.scopedAppServerRegistryClasses?.includes(AppServerRegistry) || false,
                        }})"#
                    ))
                    .expect("read app-initial fallback result"),
            )
            .expect("parse app-initial fallback result");
            assert_eq!(result["status"], "ok");
            assert_eq!(result["error"], Value::Null);
            assert_eq!(result["appServerPatchInstalled"], true);
            assert_eq!(result["clientCount"], 1);
            assert_eq!(result["initializedRegistry"], true);
        });
    }

    #[test]
    fn codex_app_renderer_resources_are_valid_javascript_fragments() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let fragments = [
            catalog_payload_selection_core_script(),
            app_server_model_list_scope_core_script(),
            model_picker_patch_core_script(),
            include_str!("resources/codex_desktop/native_boolean_reasoning.js"),
            include_str!("resources/codex_desktop/model_picker_cache_lifecycle.js"),
            include_str!("resources/codex_desktop/model_picker_release.js"),
            guardian_v2_compatibility_patch_core_script(),
            app_server_request_normalization_core_script(),
            history_lineage_hydration_core_script(),
            app_server_module_client_discovery_core_script(),
            include_str!("resources/codex_desktop/request_health_warning.js"),
            include_str!("resources/codex_desktop/summary_handoff.js"),
            codex_continuation_core_script(),
            include_str!("resources/codex_desktop/owner_remote_view.js"),
            include_str!("resources/codex_desktop/native_usage_limit_observer.js"),
            include_str!("resources/codex_desktop/renderer_runtime.js"),
        ];

        context.with(|ctx| {
            for (index, fragment) in fragments.iter().enumerate() {
                let encoded = serde_json::to_string(fragment).expect("encode renderer fragment");
                let parsed: bool = ctx
                    .eval(format!("new Function({encoded}); true"))
                    .unwrap_or_else(|error| panic!("parse renderer fragment {index}: {error}"));
                assert!(parsed);
            }
        });
    }

    #[test]
    fn codex_app_runtime_template_resolves_every_slot() {
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());

        assert!(!script.contains("__CCSWITCH_"));
        assert!(script.contains("const incomingPayload = {"));
        assert!(script.contains("else cancelCodexModelPickerReleaseRefresh();"));
        assert!(script.contains("pickerDiagnostics: codexModelPickerDiagnostics()"));
        assert!(script.contains("state.requestHealthWarningsSuppressed = "));
        assert!(script.contains("state.readCodexOwnerRemoteView = "));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            codex_renderer_runtime_fingerprint()
        )));
    }

    #[test]
    fn codex_renderer_identity_is_a_content_fingerprint_of_the_assembled_runtime() {
        let fingerprint = codex_renderer_runtime_fingerprint();
        assert!(fingerprint.starts_with("sha256-"));
        assert_eq!(fingerprint.len(), "sha256-".len() + 64);

        let template = codex_renderer_runtime_template_for_fingerprint();
        assert!(!template.contains("__CCSWITCH_"));
        assert!(template.contains("const rendererRuntimeFingerprint ="));
        assert!(template.contains("__ccswitch_runtime_fingerprint_slot__"));
        assert!(
            template.contains(include_str!("resources/codex_desktop/webpack_discovery.js").trim())
        );
        assert!(template.contains(
            include_str!("resources/codex_desktop/native_reasoning_visibility.js").trim()
        ));
        assert!(template
            .contains(include_str!("resources/codex_desktop/native_boolean_reasoning.js").trim()));

        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());
        assert!(!script.contains("rendererSchedulerVersion"));
        assert!(script.contains(&format!(
            "const rendererRuntimeFingerprint = {:?}",
            fingerprint
        )));
    }

    #[test]
    fn codex_app_runtime_template_preserves_literal_provider_metadata() {
        let literal_metadata = [
            "{{braces}} ${template} \"quotes\" \\backslash",
            "__CCSWITCH_CATALOG_PAYLOAD__",
            "__CCSWITCH_CATALOG_RELEASED__",
            "__CCSWITCH_PATCH_KEY__",
            "__CCSWITCH_RENDERER_RUNTIME_FINGERPRINT__",
            "/*__CCSWITCH_CATALOG_PAYLOAD_SELECTION_CORE__*/",
            "/*__CCSWITCH_MODEL_PICKER_RELEASE_CORE__*/",
            "/*__CCSWITCH_QUERY_CACHE_LIFECYCLE_CORE__*/",
            "/*__CCSWITCH_MODEL_PATCH_CORE__*/",
            "/*__CCSWITCH_NATIVE_BOOLEAN_REASONING_CORE__*/",
            "/*__CCSWITCH_GUARDIAN_V2_PATCH_CORE__*/",
            "/*__CCSWITCH_REQUEST_NORMALIZATION_CORE__*/",
            "/*__CCSWITCH_HISTORY_LINEAGE_HYDRATION_CORE__*/",
            "/*__CCSWITCH_MODULE_CLIENT_DISCOVERY_CORE__*/",
            "/*__CCSWITCH_WEBPACK_DISCOVERY_CORE__*/",
            "/*__CCSWITCH_NATIVE_REASONING_VISIBILITY_CORE__*/",
            "/*__CCSWITCH_MODEL_PICKER_DIAGNOSTICS_CORE__*/",
            "/*__CCSWITCH_REQUEST_HEALTH_WARNING_CORE__*/",
            "/*__CCSWITCH_SUMMARY_HANDOFF_CORE__*/",
            "/*__CCSWITCH_CODEX_CONTINUATION_CORE__*/",
            "/*__CCSWITCH_OWNER_REMOTE_VIEW_CORE__*/",
            "/*__CCSWITCH_APP_SERVER_MODEL_LIST_SCOPE_CORE__*/",
            "__CCSWITCH_REQUEST_HEALTH_SUPPRESSED__",
            "__CCSWITCH_MANUAL_SUMMARY_PROMPT__",
        ]
        .join("\n");
        let catalog = CodexModelCatalogProjection {
            default_model: Some("literal-model".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["literal-model".to_string()],
            models: vec![json!({"model": "literal-model", "description": literal_metadata})],
        };
        let script = build_model_picker_unlock_script(&catalog);
        let payload_literal = script
            .lines()
            .find_map(|line| line.trim().strip_prefix("const incomingPayload = "))
            .and_then(|line| line.strip_suffix(';'))
            .expect("find serialized renderer payload");
        let actual: Value = serde_json::from_str(payload_literal).expect("parse literal payload");
        assert_eq!(
            actual,
            serde_json::to_value(&catalog).expect("encode catalog")
        );

        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let encoded = serde_json::to_string(&script).expect("encode renderer script");
        context.with(|ctx| {
            let parsed: bool = ctx
                .eval(format!("new Function({encoded}); true"))
                .expect("parse renderer script containing literal metadata");
            assert!(parsed);
        });
    }

    #[test]
    fn codex_app_compatibility_script_is_valid_javascript() {
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let script = build_model_picker_unlock_script(&CodexModelCatalogProjection::empty());
        let encoded = serde_json::to_string(&script).expect("encode renderer script");

        context.with(|ctx| {
            let parsed: bool = ctx
                .eval(format!("new Function({encoded}); true"))
                .expect("parse renderer compatibility script");
            assert!(parsed);
        });
    }

    #[test]
    fn renderer_compatibility_observation_accepts_cache_only_picker_proof() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({
                "model": "relay",
                "supported_reasoning_levels": ["high", "max", "ultra"]
            })],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let picker_core = model_picker_patch_core_script();
        let discovery_core = app_server_module_client_discovery_core_script();
        let diagnostics_core = include_str!("resources/codex_desktop/model_picker_diagnostics.js");
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
{picker_core}
{discovery_core}
{diagnostics_core}
const key = ["models", "list", "local", "chatgpt", 100, "codex_model_router_v2"];
const selected = {{models: [{{model: "relay", supportedReasoningEfforts: ["high", "max", "ultra"].map(reasoningEffort => ({{reasoningEffort}}))}}], hasModelSupportingMaxReasoningEffort: true, hasModelSupportingUltraReasoningEffort: true}};
const observer = {{options: {{queryKey: key}}, getCurrentResult() {{ return {{status: "success", data: selected}}; }} }};
const cache = {{getAll() {{ return [{{queryKey: key, observers: [observer]}}]; }} }};
state.reasoningQueryCaches = new Map([[cache, {{}}]]);
state.readCodexModelPickerDiagnostics = codexModelPickerDiagnostics;
const diagnostic = state.readCodexModelPickerDiagnostics();
const ready = {probe};
selected.models[0].supportedReasoningEfforts = selected.models[0].supportedReasoningEfforts.filter(level => level.reasoningEffort !== "max");
const mismatch = {probe};
const requestHookInvented = state.appServerPatchInstalled === true;
JSON.stringify({{diagnostic, ready, mismatch, requestHookInvented}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute cache-only observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse cache-only observation");
            assert_eq!(result["diagnostic"]["status"], "ready");
            assert_eq!(result["diagnostic"]["successObserverCount"], 1);
            assert_eq!(result["diagnostic"]["selectedMaxModelCount"], 1);
            assert_eq!(result["diagnostic"]["selectedUltraModelCount"], 1);
            assert_eq!(
                result["ready"],
                json!({
                    "current": true,
                    "pickerStatus": "ready",
                    "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        selected_max_model_count: 1,
                        selected_ultra_model_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(result["mismatch"]["pickerStatus"], "mismatch");
            assert_eq!(result["mismatch"]["appServerReady"], false);
            assert_eq!(result["requestHookInvented"], false);
        });
    }

    #[tokio::test]
    async fn renderer_compatibility_observation_preserves_cache_only_proof_at_rpc_boundary() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind simulated compatibility listener");
        let address = listener.local_addr().expect("read compatibility address");
        let responses = vec![
            json!({"current": true, "pickerStatus": "ready", "appServerReady": false}),
            json!({"current": false, "pickerStatus": "ready", "appServerReady": false}),
            json!({"current": true, "pickerStatus": "future_status", "appServerReady": false}),
            json!({"current": true, "pickerStatus": "ready"}),
        ];
        let server = tokio::spawn(async move {
            for value in responses {
                let (socket, _) = listener
                    .accept()
                    .await
                    .expect("accept compatibility connection");
                let mut socket = tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("accept compatibility websocket");
                loop {
                    let message = socket
                        .next()
                        .await
                        .expect("read compatibility command")
                        .expect("valid compatibility command");
                    let command: Value = serde_json::from_str(message.to_text().unwrap())
                        .expect("parse compatibility command");
                    let evaluating = command["method"] == "Runtime.evaluate";
                    let result = if evaluating {
                        json!({"result": {"value": value}})
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .expect("reply to compatibility command");
                    if evaluating {
                        break;
                    }
                }
            }
        });
        let url = format!("ws://{address}");
        let catalog = CodexModelCatalogProjection::empty();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let ready = inspect_codex_renderer_compatibility(&url, &probe)
            .await
            .expect("read cache-only picker proof");
        let stale = inspect_codex_renderer_compatibility(&url, &probe)
            .await
            .expect("read stale picker proof");
        let unknown = inspect_codex_renderer_compatibility(&url, &probe).await;
        let incomplete = inspect_codex_renderer_compatibility(&url, &probe).await;
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("compatibility fixture must complete")
            .expect("finish compatibility fixture");
        assert!(ready.current);
        assert_eq!(ready.picker_status, CodexModelPickerReadiness::Ready);
        assert!(!ready.app_server_ready);
        assert_eq!(stale, CodexRendererCompatibilityObservation::default());
        assert!(unknown.is_err(), "unknown readiness must stay fail-closed");
        assert!(
            incomplete.is_err(),
            "missing telemetry must stay fail-closed"
        );
    }

    #[test]
    fn renderer_compatibility_observation_separates_bootstrap_from_picker_readiness() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay"})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
const diagnosticsUnavailable = probe();
const diagnostics = (status) => ({{status, pickerObserverCount: 1, successObserverCount: 1, nativeVisibilityUnverifiedObserverCount: 0}});
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("pending"), successObserverCount: 0, pendingObserverCount: 1}});
const pending = probe();
state.readCodexModelPickerDiagnostics = () => diagnostics("pending");
const nativeDiscoveryPending = probe();
state.readCodexModelPickerDiagnostics = () => diagnostics("ready");
const cacheOnlyReady = probe();
state.appServerPatchInstalled = true;
const ready = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("unverified"), pickerObserverCount: 3, successObserverCount: 3, nativeVisibilityUnverifiedObserverCount: 3, privateDetail: "unserialized_diagnostic_detail"}});
const nativeUnverified = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("unverified"), pickerObserverCount: 3, successObserverCount: 3, booleanControlUnverifiedModelCount: 2, booleanControlReadyModelCount: 1, privateDetail: "unserialized_boolean_detail"}});
const booleanUnverified = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: 1, booleanControlReadyModelCount: 0}});
const inconsistentBooleanReady = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: -1, booleanControlReadyModelCount: 1}});
const malformedBooleanCounts = probe();
state.readCodexModelPickerDiagnostics = () => ({{...diagnostics("ready"), booleanControlUnverifiedModelCount: 0, booleanControlReadyModelCount: 2}});
const booleanReady = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "ready"}});
const legacyDiagnostics = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "mismatch"}});
const mismatch = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "error"}});
const error = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "unrecognized"}});
const unknown = probe();
state.readCodexModelPickerDiagnostics = () => ({{}});
const missingStatus = probe();
state.readCodexModelPickerDiagnostics = () => ({{status: "not_required"}});
const noncanonical = probe();
state.readCodexModelPickerDiagnostics = () => {{ throw new Error("redacted diagnostic failure"); }};
const unreadable = probe();
state.interval = null;
const stopped = probe();
JSON.stringify({{diagnosticsUnavailable, pending, nativeDiscoveryPending, cacheOnlyReady, ready, nativeUnverified, booleanUnverified, inconsistentBooleanReady, malformedBooleanCounts, booleanReady, legacyDiagnostics, mismatch, error, unknown, missingStatus, noncanonical, unreadable, stopped}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute renderer observation");
            let result: Value = serde_json::from_str(&result).expect("parse renderer observation");
            assert_eq!(
                result["pending"],
                json!({
                    "current": true, "pickerStatus": "pending", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        pending_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["observer_pending"]
                })
            );
            assert_eq!(
                result["nativeDiscoveryPending"],
                json!({
                    "current": true, "pickerStatus": "pending", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(
                result["cacheOnlyReady"],
                json!({
                    "current": true, "pickerStatus": "ready", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(
                result["ready"],
                json!({
                    "current": true, "pickerStatus": "ready", "appServerReady": true,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts {
                        picker_observer_count: 1,
                        success_observer_count: 1,
                        ..Default::default()
                    },
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(result["nativeUnverified"]["pickerStatus"], "unverified");
            assert_eq!(
                result["nativeUnverified"]["pickerDiagnostics"]["successObserverCount"],
                3
            );
            assert_eq!(
                result["nativeUnverified"]["pickerDiagnostics"]
                    ["nativeVisibilityUnverifiedObserverCount"],
                3
            );
            assert_eq!(
                result["nativeUnverified"]["pickerVerificationIssues"],
                json!(["native_visibility_unverified"])
            );
            assert!(result["nativeUnverified"]["pickerDiagnostics"]
                .get("status")
                .is_none());
            assert!(!result
                .to_string()
                .contains("unserialized_diagnostic_detail"));
            assert_eq!(result["booleanUnverified"]["pickerStatus"], "unverified");
            assert_eq!(
                result["booleanUnverified"]["pickerDiagnostics"]
                    ["booleanControlUnverifiedModelCount"],
                2
            );
            assert_eq!(
                result["booleanUnverified"]["pickerDiagnostics"]["booleanControlReadyModelCount"],
                1
            );
            assert_eq!(
                result["booleanUnverified"]["pickerVerificationIssues"],
                json!(["boolean_control_unverified"])
            );
            assert!(!result.to_string().contains("unserialized_boolean_detail"));
            assert_eq!(
                result["inconsistentBooleanReady"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["inconsistentBooleanReady"]["pickerVerificationIssues"],
                json!(["boolean_control_unverified"])
            );
            assert_eq!(
                result["malformedBooleanCounts"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["malformedBooleanCounts"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable"])
            );
            assert_eq!(result["booleanReady"]["pickerStatus"], "ready");
            assert_eq!(
                result["booleanReady"]["pickerDiagnostics"]["booleanControlReadyModelCount"],
                2
            );
            assert_eq!(
                result["booleanReady"]["pickerVerificationIssues"],
                json!([])
            );
            assert_eq!(result["legacyDiagnostics"]["pickerStatus"], "unverified");
            assert!(result["legacyDiagnostics"]["pickerVerificationIssues"]
                .as_array()
                .unwrap()
                .contains(&json!("diagnostics_unavailable")));
            assert_eq!(
                result["diagnosticsUnavailable"]["pickerStatus"],
                "unverified"
            );
            assert_eq!(
                result["diagnosticsUnavailable"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable"])
            );
            assert_eq!(result["mismatch"]["pickerStatus"], "mismatch");
            assert_eq!(result["error"]["pickerStatus"], "error");
            for label in ["unknown", "missingStatus", "noncanonical", "unreadable"] {
                assert_eq!(result[label]["current"], true);
                assert_eq!(result[label]["pickerStatus"], "unverified");
            }
            assert_eq!(
                result["stopped"],
                json!({
                    "current": false, "pickerStatus": "unverified", "appServerReady": false,
                    "pickerDiagnostics": null,
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["runtime_not_current"]
                })
            );
        });
    }

    #[test]
    fn renderer_compatibility_probe_reports_composer_options_independently_of_query_readiness() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay", "supported_reasoning_levels": ["high", "max"]})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
state.readCodexModelPickerDiagnostics = () => ({{status: "ready", pickerObserverCount: 1, successObserverCount: 1, selectedMaxModelCount: 1, nativeVisibilityUnverifiedObserverCount: 0}});
const withoutReader = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: ["high"], catalogDeclaresMax: true, privateDetail: "unsent"}});
const composerMissingMax = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: [null], catalogDeclaresMax: true}});
const malformed = probe();
state.readCodexComposerEffortOptions = () => {{ throw new Error("unreadable composer"); }};
const unreadable = probe();
state.readCodexComposerEffortOptions = () => ({{model: "relay", efforts: ["high", "max"], catalogDeclaresMax: true}});
state.rendererRuntimeFingerprint = "stale";
const stale = probe();
JSON.stringify({{withoutReader, composerMissingMax, malformed, unreadable, stale}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute composer options probe");
            let result: Value =
                serde_json::from_str(&result).expect("parse composer options probe");
            let observation: CodexRendererCompatibilityObservation =
                serde_json::from_value(result["composerMissingMax"].clone())
                    .expect("decode live composer evidence");
            assert_eq!(observation.picker_status, CodexModelPickerReadiness::Ready);
            assert_eq!(
                result["composerMissingMax"]["composerEffortOptions"],
                json!({"model": "relay", "efforts": ["high"], "catalogDeclaresMax": true})
            );
            assert_eq!(
                observation.composer_effort_options,
                Some(CodexComposerEffortOptions {
                    model: "relay".into(),
                    efforts: vec!["high".into()],
                    catalog_declares_max: true,
                })
            );
            for label in ["withoutReader", "malformed", "unreadable"] {
                assert_eq!(result[label]["pickerStatus"], "ready");
                assert_eq!(result[label]["composerEffortOptions"], Value::Null);
            }
            assert_eq!(result["stale"]["current"], false);
            assert_eq!(result["stale"]["composerEffortOptions"], Value::Null);
        });
    }

    #[test]
    fn renderer_compatibility_probe_rejects_malformed_diagnostic_counts() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay"})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
const window = {{[{MODEL_PICKER_PATCH_KEY:?}]: state}};
const probe = () => {probe};
const baseDiagnostics = {{status: "ready", pickerObserverCount: 1, successObserverCount: 1, nativeVisibilityUnverifiedObserverCount: 0}};
const malformedCountKeys = [
  "pickerObserverCount",
  "successObserverCount",
  "errorObserverCount",
  "pendingObserverCount",
  "unsupportedObserverCount",
  "unreadableObserverCount",
  "nativeVisibilityUnverifiedObserverCount",
  "booleanControlUnverifiedModelCount",
  "booleanControlReadyModelCount",
  "booleanControlNotObservedModelCount",
  "effortMismatchCount",
  "flagMismatchCount",
  "missingMaxModelCount",
  "missingUltraModelCount",
  "selectedMaxModelCount",
  "selectedUltraModelCount",
];
const malformed = {{}};
for (const key of malformedCountKeys) {{
  state.readCodexModelPickerDiagnostics = () => ({{...baseDiagnostics, [key]: -1}});
  malformed[key] = probe();
}}
state.readCodexModelPickerDiagnostics = () => ({{...baseDiagnostics, status: "error", errorObserverCount: -1}});
const malformedError = probe();
JSON.stringify({{malformed, malformedError}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx
                .eval(script)
                .expect("execute malformed diagnostics observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse malformed diagnostics observation");
            for key in [
                "pickerObserverCount",
                "successObserverCount",
                "errorObserverCount",
                "pendingObserverCount",
                "unsupportedObserverCount",
                "unreadableObserverCount",
                "nativeVisibilityUnverifiedObserverCount",
                "booleanControlUnverifiedModelCount",
                "booleanControlReadyModelCount",
                "booleanControlNotObservedModelCount",
                "effortMismatchCount",
                "flagMismatchCount",
                "missingMaxModelCount",
                "missingUltraModelCount",
                "selectedMaxModelCount",
                "selectedUltraModelCount",
            ] {
                assert_eq!(result["malformed"][key]["pickerStatus"], "unverified");
                assert!(result["malformed"][key]["pickerVerificationIssues"]
                    .as_array()
                    .is_some_and(|issues| issues.contains(&json!("diagnostics_unavailable"))));
            }
            assert_eq!(result["malformedError"]["pickerStatus"], "error");
            assert_eq!(
                result["malformedError"]["pickerVerificationIssues"],
                json!(["diagnostics_unavailable", "observer_error"])
            );
        });
    }

    #[test]
    fn renderer_compatibility_observation_distinguishes_empty_from_unavailable_catalog() {
        let empty = CodexModelCatalogProjection {
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_available: true,
            ..CodexModelCatalogProjection::empty()
        };
        let unavailable = CodexModelCatalogProjection {
            catalog_available: false,
            ..empty.clone()
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let empty_payload = serde_json::to_string(&empty).expect("serialize empty catalog");
        let unavailable_payload =
            serde_json::to_string(&unavailable).expect("serialize unavailable catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let empty_probe = codex_renderer_compatibility_probe_script(&empty);
        let unavailable_probe = codex_renderer_compatibility_probe_script(&unavailable);
        let script = format!(
            r#"
const window = {{}};
const state = {{payload: {empty_payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true,
  readCodexModelPickerDiagnostics: () => ({{status: "not_required"}})}};
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const empty = {empty_probe};
state.payload = {unavailable_payload};
const unavailable = {unavailable_probe};
state.payload = {{...{empty_payload}, modelNames: ["stale"], models: [{{model: "stale"}}]}};
const staleAfterEmpty = {empty_probe};
JSON.stringify({{empty, unavailable, staleAfterEmpty}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx
                .eval(script)
                .expect("execute empty/unavailable observation");
            let result: Value =
                serde_json::from_str(&result).expect("parse empty/unavailable observation");
            assert_eq!(
                result["empty"],
                json!({
                    "current": true, "pickerStatus": "not_required", "appServerReady": false,
                    "pickerDiagnostics": CodexModelPickerDiagnosticsCounts::default(),
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": []
                })
            );
            assert_eq!(
                result["unavailable"],
                json!({
                    "current": true, "pickerStatus": "unverified", "appServerReady": false,
                    "pickerDiagnostics": null,
                    "composerEffortOptions": null,
                    "pickerVerificationIssues": ["catalog_unavailable"]
                })
            );
            assert_eq!(result["staleAfterEmpty"]["current"], false);
        });
    }

    #[test]
    fn renderer_compatibility_probe_rejects_reloads_stale_versions_and_changed_metadata() {
        let catalog = CodexModelCatalogProjection {
            default_model: Some("relay".to_string()),
            model_provider: Some("codex_model_router_v2".to_string()),
            catalog_revision: None,
            catalog_available: true,
            model_names: vec!["relay".to_string()],
            models: vec![json!({"model": "relay", "inputModalities": ["text", "image"]})],
        };
        let runtime = rquickjs::Runtime::new().expect("create JavaScript runtime");
        let context = rquickjs::Context::full(&runtime).expect("create JavaScript context");
        let payload = serde_json::to_string(&catalog).expect("serialize catalog");
        let runtime_fingerprint = codex_renderer_runtime_fingerprint();
        let probe = codex_renderer_compatibility_probe_script(&catalog);
        let script = format!(
            r#"
const window = {{}};
const probe = () => ({probe}).current;
const reloaded = probe();
const state = {{payload: {payload}, rendererRuntimeFingerprint: {runtime_fingerprint:?}, interval: 1, messagePatchInstalled: true}};
window[{MODEL_PICKER_PATCH_KEY:?}] = state;
const current = probe();
state.payload.models[0].inputModalities = ["text"];
const changedMetadata = probe();
state.payload = {payload};
state.rendererRuntimeFingerprint = "old";
const staleVersion = probe();
state.rendererRuntimeFingerprint = {runtime_fingerprint:?};
state.interval = null;
const stopped = probe();
JSON.stringify({{reloaded, current, changedMetadata, staleVersion, stopped}});
"#
        );
        context.with(|ctx| {
            let result: String = ctx.eval(script).expect("execute renderer probe");
            assert_eq!(
                serde_json::from_str::<Value>(&result).unwrap(),
                json!({
                    "reloaded": false, "current": true, "changedMetadata": false,
                    "staleVersion": false, "stopped": false
                })
            );
        });
    }

    #[tokio::test]
    async fn compatibility_install_evaluates_each_document_without_session_scoped_registration() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind CDP test listener");
        let address = listener.local_addr().expect("read CDP test address");
        let server = tokio::spawn(async move {
            let mut methods = Vec::new();
            for _ in 0..2 {
                let (socket, _) = listener.accept().await.expect("accept CDP connection");
                let mut socket = tokio_tungstenite::accept_async(socket)
                    .await
                    .expect("accept CDP websocket");
                for _ in 0..2 {
                    let message = socket
                        .next()
                        .await
                        .expect("read command")
                        .expect("valid command");
                    let command: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    let method = command["method"].as_str().unwrap();
                    methods.push(method.to_string());
                    let result = if method == "Runtime.evaluate" {
                        json!({"result": {"value": {
                            "status": "ok", "patchKey": MODEL_PICKER_PATCH_KEY,
                            "modelCount": 0, "appServerPatchInstalled": true
                        }}})
                    } else {
                        json!({})
                    };
                    socket
                        .send(Message::Text(
                            json!({"id": command["id"], "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await
                        .expect("reply to command");
                }
            }
            methods
        });
        for _ in 0..2 {
            let evidence = install_script(&format!("ws://{address}"), "true", None)
                .await
                .expect("install current document script");
            assert!(evidence.app_server_patch_installed);
        }
        assert_eq!(
            server.await.unwrap(),
            vec![
                "Runtime.enable",
                "Runtime.evaluate",
                "Runtime.enable",
                "Runtime.evaluate"
            ]
        );
    }

    /// 验证 CDP 返回值能准确区分“脚本已安装”和“原生历史同步已请求”。
    #[test]
    fn compatibility_evidence_reads_native_history_sync_result() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "historySync": {
                            "requested": true,
                            "complete": false,
                            "afterCount": 17
                        },
                        "historyQueryPatch": {
                            "patched": true,
                            "refreshRequested": true
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("compatibility evidence");
        assert!(evidence.history_sync_requested);
        assert_eq!(evidence.history_catalog_complete, Some(false));
        assert_eq!(evidence.history_catalog_count, Some(17));
        assert!(evidence.all_provider_history_patched);
        assert!(evidence.history_refresh_requested);
    }

    #[test]
    fn compatibility_evidence_distinguishes_catalog_delivery_from_hook_readiness() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "modelCount": 36,
                        "catalogDiagnostics": {
                            "reasoningModelCount": 25,
                            "maxEffortModelCount": 16,
                            "ultraEffortModelCount": 9
                        },
                        "reasoningQueryCacheCount": 0,
                        "catalogPayloadPreserved": true,
                        "appServerPatchInstalled": false,
                        "pickerDiagnostics": {
                            "status": "mismatch",
                            "pickerObserverCount": 1,
                            "effortMismatchCount": 1,
                            "missingMaxModelCount": 1
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("catalog delivery evidence");
        assert_eq!(evidence.model_count, 36);
        assert_eq!(
            evidence.catalog_diagnostics,
            Some(CodexModelCatalogDiagnostics {
                reasoning_model_count: 25,
                max_effort_model_count: 16,
                ultra_effort_model_count: 9,
            })
        );
        assert_eq!(evidence.reasoning_query_cache_count, Some(0));
        assert!(evidence.catalog_payload_preserved);
        assert!(!evidence.app_server_patch_installed);
        assert_eq!(
            evidence.picker_diagnostics,
            Some(CodexModelPickerDiagnostics {
                status: CodexModelPickerReadiness::Mismatch,
                picker_observer_count: 1,
                effort_mismatch_count: 1,
                missing_max_model_count: 1,
                ..Default::default()
            })
        );
    }

    #[test]
    fn compatibility_evidence_does_not_invent_missing_or_invalid_catalog_diagnostics() {
        for diagnostics in [
            None,
            Some(Value::Null),
            Some(json!({"reasoningModelCount": 1})),
            Some(json!({
                "reasoningModelCount": -1,
                "maxEffortModelCount": 0,
                "ultraEffortModelCount": 0
            })),
        ] {
            let mut value = json!({
                "status": "ok",
                "patchKey": MODEL_PICKER_PATCH_KEY,
                "historySync": {"requested": true}
            });
            if let Some(diagnostics) = diagnostics {
                value["catalogDiagnostics"] = diagnostics;
            }
            let evaluation = json!({"result": {"result": {"value": value}}});

            let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
                .expect("history compatibility remains usable without catalog diagnostics");
            assert_eq!(evidence.catalog_diagnostics, None);
            assert_eq!(evidence.reasoning_query_cache_count, None);
            assert!(!evidence.catalog_payload_preserved);
            assert!(!evidence.app_server_patch_installed);
            assert!(evidence.history_sync_requested);
        }
    }

    #[test]
    fn compatibility_evidence_does_not_report_history_ready_after_hydration_failure() {
        let evaluation = json!({
            "result": {
                "result": {
                    "value": {
                        "status": "ok",
                        "patchKey": MODEL_PICKER_PATCH_KEY,
                        "historySync": {"requested": true, "complete": true},
                        "historyQueryPatch": {
                            "patched": true,
                            "refreshRequested": true,
                            "lineageHydration": {
                                "repaired": [],
                                "deferred": [],
                                "failed": [{"id": "thread-1", "error": "resume failed"}]
                            }
                        }
                    }
                }
            }
        });

        let evidence = codex_app_compatibility_evidence_from_evaluation(&evaluation)
            .expect("compatibility evidence");
        assert!(evidence.all_provider_history_patched);
        assert!(!evidence.history_refresh_requested);
    }

    /// 验证 Desktop 可执行文件缺失时，错误信息不会被误读成不支持 CLI/app-server。
    #[test]
    fn desktop_executable_missing_message_preserves_cli_support_boundary() {
        let message = codex_desktop_executable_not_found_message();
        assert!(message.contains("Desktop menu unlock flow"));
        assert!(message.contains("will not launch CLI/app-server codex as an Electron shell"));
        assert!(message.contains("Codex CLI/app-server is still supported"));
        assert!(message.contains("model_catalog_json"));
        assert!(message.contains("/v1/models"));
    }

    #[test]
    fn shared_cdp_port_requires_explicit_codex_target() {
        let targets = vec![CdpTarget {
            id: "chrome-page".to_string(),
            target_type: "page".to_string(),
            title: "Chrome".to_string(),
            url: "https://example.com".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, 9222).is_err());
    }

    #[test]
    fn cdp_port_rejects_spoofed_codex_url_without_codex_title() {
        let targets = vec![CdpTarget {
            id: "spoofed-codex".to_string(),
            target_type: "page".to_string(),
            title: "Other Electron App".to_string(),
            url: "app://codex/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
    }

    #[test]
    fn cdp_port_rejects_non_local_or_mismatched_websocket_target() {
        for websocket_url in [
            "ws://192.0.2.10:9229/devtools/page/1",
            "ws://127.0.0.1:9228/devtools/page/1",
            "wss://127.0.0.1:9229/devtools/page/1",
            "ws://localhost:9229/devtools/page/1",
            "ws://user:pass@127.0.0.1:9229/devtools/page/1",
            "ws://127.0.0.1:9229/devtools/page/1?token=unexpected",
            "ws://127.0.0.1:9229/devtools/page/1#fragment",
        ] {
            let targets = vec![CdpTarget {
                id: "codex-page".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/index.html".to_string(),
                web_socket_debugger_url: Some(websocket_url.to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            }];

            assert!(
                pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err(),
                "unexpectedly accepted websocket URL {websocket_url}"
            );
        }
    }

    #[test]
    fn cdp_endpoint_identity_accepts_numeric_ipv6_loopback_websockets() {
        assert!(cdp_websocket_url_is_local(
            "ws://[::1]:9229/devtools/page/1",
            DEFAULT_CODEX_DEBUG_PORT,
        ));
    }

    #[test]
    fn cdp_endpoint_identity_does_not_trust_an_unverified_codex_title() {
        let targets = vec![CdpTarget {
            id: "unverified-shell".to_string(),
            target_type: "page".to_string(),
            title: "Codex".to_string(),
            url: "app://codex/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            false,
        )
        .is_err());
    }
    fn cdp_endpoint_test_target(endpoint: IpAddr) -> CdpTarget {
        cdp_endpoint_test_target_on_port(DEFAULT_CODEX_DEBUG_PORT, endpoint)
    }

    fn cdp_endpoint_test_target_on_port(port: u16, endpoint: IpAddr) -> CdpTarget {
        CdpTarget {
            id: endpoint.to_string(),
            target_type: "page".to_string(),
            title: "Codex".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some(format!(
                "ws://{}/devtools/page/1",
                std::net::SocketAddr::new(endpoint, port)
            )),
            source_endpoint: Some(endpoint),
        }
    }

    fn cdp_endpoint_test_processes() -> Vec<crate::commands::CodexAppServerProcessDiagnostics> {
        vec![crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: Some(r"C:\WindowsApps\OpenAI.Codex_fixture\ChatGPT.exe".to_string()),
            command_line: Some("ChatGPT.exe".to_string()),
            started_at: Some("2026-08-01T12:00:00+08:00".to_string()),
            is_app_server: false,
        }]
    }

    #[test]
    fn unix_cdp_listener_distinguishes_no_matches_from_native_query_errors() {
        assert_eq!(parse_unix_cdp_listener_pids(Some(1), b"", b""), Ok(vec![]));
        assert_eq!(
            parse_unix_cdp_listener_pids(Some(0), b"p42\np41\np42\n", b""),
            Ok(vec![41, 42])
        );
        assert!(parse_unix_cdp_listener_pids(Some(1), b"", b"permission denied").is_err());
        assert!(parse_unix_cdp_listener_pids(Some(0), b"p41\ninvalid\n", b"").is_err());
        assert!(parse_unix_cdp_listener_pids(None, b"", b"").is_err());
    }

    #[tokio::test]
    async fn linux_cdp_fallback_confirms_only_ports_absent_from_both_tcp_tables() {
        let port = 9222;
        let header4 = "  sl  local_address rem_address   st tx_queue rx_queue\n";
        let header6 = "  sl  local_address  remote_address  st tx_queue rx_queue\n";
        let listener4 = "  0: 00000000:2406 00000000:0000 0A 00000000:00000000\n";
        let listener6 = "  0: 00000000000000000000000000000000:2406 00000000000000000000000000000000:0000 0A 00000000:00000000\n";
        let established4 = listener4.replace("0A", "01");
        let other_port6 = listener6.replace("2406", "2407");

        for (tcp4, tcp6, complete) in [
            (header4.to_string(), header6.to_string(), true),
            (
                format!("{header4}{established4}"),
                format!("{header6}{other_port6}"),
                true,
            ),
            (format!("{header4}{listener4}"), header6.to_string(), false),
            (header4.to_string(), format!("{header6}{listener6}"), false),
            (header4.to_string(), String::new(), false),
            (format!("{header4}invalid\n"), header6.to_string(), false),
            (
                format!("{header4}{}", established4.trim_end()),
                header6.to_string(),
                false,
            ),
        ] {
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |port| {
                    futures::future::ready(confirm_linux_cdp_listener_absence(
                        port,
                        tcp4.as_bytes(),
                        tcp6.as_bytes(),
                        Instant::now() + Duration::from_secs(1),
                    ))
                },
                |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                    panic!("kernel tables cannot verify listener ownership")
                },
            )
            .await;
            assert_eq!(discovery.complete, complete);
            assert!(discovery.pages_by_port.is_empty());
            assert_eq!(discovery.pending_port, None);
        }
        assert!(confirm_linux_cdp_listener_absence(
            port,
            header4.as_bytes(),
            header6.as_bytes(),
            Instant::now()
        )
        .is_err());
    }

    #[tokio::test]
    async fn unix_cdp_discovery_distinguishes_absent_unconfirmed_and_pending_listeners() {
        let port = DEFAULT_CODEX_DEBUG_PORT;
        for (listener, expected_complete) in [(Ok(None), true), (Err(()), false)] {
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |_| futures::future::ready(listener.clone()),
                |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                    panic!("HTTP requires verified listener ownership")
                },
            )
            .await;
            assert_eq!(discovery.complete, expected_complete);
            assert_eq!(discovery.pending_port, None);
            assert!(discovery.pages_by_port.is_empty());
        }

        for renderer_ready in [false, true] {
            let mut queries = 0;
            let discovery = discover_cdp_targets_on_unix_ports(
                &[port],
                |_| {
                    queries += 1;
                    futures::future::ready(Ok(Some(vec![41])))
                },
                |port, endpoint| {
                    futures::future::ready(if renderer_ready {
                        Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)])
                    } else {
                        Err("renderer unavailable".to_string())
                    })
                },
            )
            .await;
            assert_eq!(discovery.complete, renderer_ready);
            assert_eq!(discovery.pending_port, (!renderer_ready).then_some(port));
            assert_eq!(discovery.page_port(), renderer_ready.then_some(port));
            assert_eq!(queries, if renderer_ready { 2 } else { 1 });
        }
    }

    #[tokio::test]
    async fn unix_cdp_discovery_discards_targets_when_the_listener_changes() {
        let port = DEFAULT_CODEX_DEBUG_PORT;
        let mut snapshots = [41, 42].into_iter();
        let discovery = discover_cdp_targets_on_unix_ports(
            &[port],
            |_| futures::future::ready(Ok(Some(vec![snapshots.next().unwrap()]))),
            |port, endpoint| {
                futures::future::ready(Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)]))
            },
        )
        .await;
        assert!(!discovery.complete);
        assert_eq!(discovery.pending_port, None);
        assert!(discovery.pages_by_port.is_empty());
    }

    #[tokio::test]
    async fn cdp_discovery_reconnects_to_an_owned_nonstandard_port_after_renderer_loads() {
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let port = 41823;
        let processes = cdp_endpoint_test_processes();
        let rows = "41823|::1|41\n9229|127.0.0.1|90\n58436|fe80::1%11|41";
        for renderer_loaded in [false, true] {
            let mut snapshots = Vec::new();
            let discovery = discover_cdp_targets_with_snapshots(
                None,
                |requested_ports| {
                    let snapshot = WindowsCdpListenerSnapshot::parse(
                        requested_ports.as_deref(),
                        Some(if requested_ports.is_none() {
                            rows
                        } else {
                            "41823|::1|41"
                        }),
                        Some(&processes),
                    );
                    snapshots.push(requested_ports);
                    futures::future::ready(snapshot)
                },
                |candidate, endpoint| {
                    assert_eq!((candidate, endpoint), (port, ipv6));
                    let pages = renderer_loaded
                        .then(|| cdp_endpoint_test_target_on_port(port, endpoint))
                        .into_iter()
                        .collect();
                    futures::future::ready(Ok(pages))
                },
            )
            .await;
            assert_eq!(discovery.attempted_ports, [port]);
            assert_eq!(discovery.page_port(), renderer_loaded.then_some(port));
            assert_eq!(discovery.pending_port, (!renderer_loaded).then_some(port));
            assert_eq!(discovery.complete, renderer_loaded);
            assert_eq!(snapshots[0], None);
            assert_eq!(snapshots.len(), if renderer_loaded { 2 } else { 1 });
            if renderer_loaded {
                assert_eq!(snapshots[1], Some(vec![port]));
            }
        }
    }

    #[tokio::test]
    async fn cdp_discovery_does_not_authorize_a_reused_pid_or_ambiguous_listener() {
        let port = 41823;
        let old = cdp_endpoint_test_processes();
        let mut replacement = old.clone();
        replacement[0].started_at = Some("2026-08-01T12:00:02+08:00".to_string());
        let discovery = discover_cdp_targets_with_snapshots(
            None,
            |ports| {
                futures::future::ready(WindowsCdpListenerSnapshot::parse(
                    ports.as_deref(),
                    Some("41823|127.0.0.1|41"),
                    Some(if ports.is_none() { &old } else { &replacement }),
                ))
            },
            |port, endpoint| {
                futures::future::ready(Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)]))
            },
        )
        .await;
        assert_eq!(discovery.attempted_ports, [port]);
        assert!(discovery.pages_by_port.is_empty());
        assert!(!discovery.complete);
        assert_eq!(discovery.pending_port, None);

        let discovery = discover_cdp_targets_with_snapshots(
            None,
            |_| {
                futures::future::ready(WindowsCdpListenerSnapshot::parse(
                    None,
                    Some("41823|127.0.0.1|41\n41823|::|90"),
                    Some(&old),
                ))
            },
            |_, _| -> futures::future::Ready<Result<Vec<CdpTarget>, String>> {
                panic!("an ambiguous listener cannot authorize even an HTTP request")
            },
        )
        .await;
        assert!(discovery.attempted_ports.is_empty());
        assert!(discovery.pages_by_port.is_empty());
        assert!(!discovery.complete);
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_bounds_native_snapshots_and_rechecks_endpoint_ownership() {
        let ports = [9229, 9230, 9231, 9232, 9233, 9234];
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let mut processes = cdp_endpoint_test_processes();
        let mut other_shell = processes[0].clone();
        other_shell.pid = 42;
        processes.push(other_shell);
        let mut snapshots = Vec::new();
        let requests = std::cell::RefCell::new(Vec::new());
        let discovery = discover_cdp_targets_with_snapshots(
            Some(&ports),
            |requested_ports| {
                let rows = if snapshots.is_empty() {
                    "9229|127.0.0.1|41\n9230|::1|41\n9231|127.0.0.1|43\n9232|127.0.0.1|41"
                } else {
                    "9229|127.0.0.1|41\n9230|::1|42"
                };
                let snapshot = WindowsCdpListenerSnapshot::parse(
                    requested_ports.as_deref(),
                    Some(rows),
                    Some(&processes),
                );
                snapshots.push(requested_ports);
                futures::future::ready(snapshot)
            },
            |port, endpoint| {
                requests.borrow_mut().push((port, endpoint));
                futures::future::ready(if port == 9232 {
                    Err("fixture HTTP timeout".to_string())
                } else {
                    Ok(vec![cdp_endpoint_test_target_on_port(port, endpoint)])
                })
            },
        )
        .await;

        assert_eq!(snapshots, [Some(ports.to_vec()), Some(vec![9229, 9230])]);
        assert_eq!(
            requests.into_inner(),
            [(9229, ipv4), (9230, ipv6), (9232, ipv4)]
        );
        assert_eq!(
            discovery.pages_by_port,
            [(9229, vec![cdp_endpoint_test_target(ipv4)])]
        );
        assert!(!discovery.complete);
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_rejects_unavailable_or_malformed_native_snapshots() {
        let ports = [DEFAULT_CODEX_DEBUG_PORT];
        let valid = format!("{}|127.0.0.1|41", ports[0]);
        let foreign = format!("{}|127.0.0.1|41", ports[0] + 1);
        let processes = cdp_endpoint_test_processes();
        for (invalid_rows, invalid_processes) in [
            (None, Some(processes.as_slice())),
            (Some(valid.as_str()), None),
            (Some("malformed row"), Some(processes.as_slice())),
            (Some(foreign.as_str()), Some(processes.as_slice())),
        ] {
            for fail_on_snapshot in [1, 2] {
                let mut snapshots = 0;
                let requests = std::cell::Cell::new(0);
                let discovery = discover_cdp_targets_with_snapshots(
                    Some(&ports),
                    |requested_ports| {
                        snapshots += 1;
                        let (rows, shells) = if snapshots == fail_on_snapshot {
                            (invalid_rows, invalid_processes)
                        } else {
                            (Some(valid.as_str()), Some(processes.as_slice()))
                        };
                        futures::future::ready(WindowsCdpListenerSnapshot::parse(
                            requested_ports.as_deref(),
                            rows,
                            shells,
                        ))
                    },
                    |_, endpoint| {
                        requests.set(requests.get() + 1);
                        futures::future::ready(Ok(vec![cdp_endpoint_test_target(endpoint)]))
                    },
                )
                .await;
                assert!(discovery.pages_by_port.is_empty());
                assert!(!discovery.complete);
                assert_eq!(snapshots, fail_on_snapshot);
                assert_eq!(requests.get(), fail_on_snapshot - 1);
            }
        }
    }

    #[tokio::test]
    async fn guardian_cdp_discovery_distinguishes_empty_ports_from_a_failed_renderer_read() {
        let ports = [DEFAULT_CODEX_DEBUG_PORT];
        let listener = format!("{}|127.0.0.1|41", ports[0]);
        let processes = cdp_endpoint_test_processes();
        for (rows, complete) in [("", true), (listener.as_str(), false)] {
            let mut snapshots = 0;
            let requests = std::cell::Cell::new(0);
            let discovery = discover_cdp_targets_with_snapshots(
                Some(&ports),
                |requested_ports| {
                    snapshots += 1;
                    futures::future::ready(WindowsCdpListenerSnapshot::parse(
                        requested_ports.as_deref(),
                        Some(rows),
                        Some(&processes),
                    ))
                },
                |_, _| {
                    requests.set(requests.get() + 1);
                    futures::future::ready(Err("fixture HTTP timeout".to_string()))
                },
            )
            .await;
            assert!(discovery.pages_by_port.is_empty());
            assert_eq!(discovery.complete, complete);
            assert_eq!(snapshots, 1);
            assert_eq!(requests.get(), u32::from(!complete));
        }
    }

    #[test]
    fn cdp_endpoint_identity_rejects_serialized_origin_authority() {
        let target: CdpTarget = serde_json::from_value(json!({
            "id": "untrusted-json",
            "type": "page",
            "title": "Codex",
            "url": "app://-/index.html",
            "webSocketDebuggerUrl": "ws://[::1]:9229/devtools/page/1",
            "source_endpoint": "::1",
            "sourceEndpoint": "::1"
        }))
        .expect("parse a target with untrusted extra fields");
        assert_eq!(target.source_endpoint, None);
        assert!(pick_codex_page_targets_with_endpoint_identity(
            &[target],
            DEFAULT_CODEX_DEBUG_PORT,
            |_| panic!("unproven transport must not ask another endpoint for authority"),
        )
        .is_err());
    }

    #[test]
    fn cdp_endpoint_identity_binds_websocket_to_its_http_origin() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (origin, socket) in [(ipv4, ipv6), (ipv6, ipv4)] {
            let mut target = cdp_endpoint_test_target(socket);
            target.source_endpoint = Some(origin);
            assert!(pick_codex_page_targets_with_endpoint_identity(
                &[target],
                DEFAULT_CODEX_DEBUG_PORT,
                |_| panic!("a different WebSocket address cannot borrow origin authority"),
            )
            .is_err());
        }
        for endpoint in [ipv4, ipv6] {
            let targets = [cdp_endpoint_test_target(endpoint)];
            let accepted = pick_codex_page_targets_with_endpoint_identity(
                &targets,
                DEFAULT_CODEX_DEBUG_PORT,
                |actual| actual == endpoint,
            )
            .expect("exact verified loopback transport");
            assert_eq!(accepted, targets);
        }
    }

    #[test]
    fn cdp_endpoint_identity_never_borrows_other_loopback_family_ownership() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let targets = [
            cdp_endpoint_test_target(ipv4),
            cdp_endpoint_test_target(ipv6),
        ];
        for verified_endpoint in [ipv4, ipv6] {
            let accepted = pick_codex_page_targets_with_endpoint_identity(
                &targets,
                DEFAULT_CODEX_DEBUG_PORT,
                |actual| actual == verified_endpoint,
            )
            .expect("only the independently verified endpoint is eligible");
            assert_eq!(accepted.len(), 1);
            assert_eq!(accepted[0].source_endpoint, Some(verified_endpoint));
        }
        assert!(pick_codex_page_targets_with_endpoint_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            |_| false,
        )
        .is_err());
    }

    #[test]
    fn cdp_endpoint_identity_scopes_unknown_owners_to_their_covering_address() {
        let processes = cdp_endpoint_test_processes();
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (listeners, accepted, rejected) in [
            ("127.0.0.1|99\n::1|41", ipv6, ipv4),
            ("127.0.0.1|41\n::1|99", ipv4, ipv6),
        ] {
            assert!(cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                accepted,
            ));
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                rejected,
            ));
        }
    }

    #[test]
    fn cdp_endpoint_identity_listener_coverage_includes_wildcards_and_mapped_ipv4() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (listener, covers_ipv4, covers_ipv6) in [
            ("127.0.0.1", true, false),
            ("::1", false, true),
            ("0.0.0.0", true, false),
            ("::", true, true),
            ("::ffff:127.0.0.1", true, false),
            ("::ffff:0.0.0.0", true, false),
            ("127.0.0.2", false, false),
            ("192.0.2.1", false, false),
        ] {
            let listener = listener.parse().expect("test listener IP");
            assert_eq!(
                cdp_listener_address_covers_endpoint(listener, ipv4),
                covers_ipv4,
                "IPv4 listener coverage for {listener}",
            );
            assert_eq!(
                cdp_listener_address_covers_endpoint(listener, ipv6),
                covers_ipv6,
                "IPv6 listener coverage for {listener}",
            );
        }
    }

    #[test]
    fn cdp_endpoint_identity_rejects_any_unknown_covering_listener() {
        let processes = cdp_endpoint_test_processes();
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for (endpoint, listeners) in [
            (ipv4, "127.0.0.1|41\n127.0.0.1|99"),
            (ipv4, "127.0.0.1|41\n0.0.0.0|99"),
            (ipv4, "127.0.0.1|41\n::|99"),
            (ipv4, "127.0.0.1|41\n::ffff:127.0.0.1|99"),
            (ipv4, "127.0.0.1|41\n::ffff:0.0.0.0|99"),
            (ipv6, "::1|41\n::1|99"),
            (ipv6, "::1|41\n::|99"),
        ] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                endpoint,
            ));
        }
        for (endpoint, listeners) in [
            (ipv4, "127.0.0.1|41\n0.0.0.0|41\n::|41"),
            (ipv6, "::1|41\n::|41"),
        ] {
            assert!(cdp_endpoint_listener_queries_verify_codex_shell(
                Some(listeners),
                Some(&processes),
                endpoint,
            ));
        }
    }

    #[test]
    fn cdp_endpoint_identity_keeps_missing_and_malformed_queries_fail_closed() {
        let processes = cdp_endpoint_test_processes();
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        for listeners in [
            None,
            Some(""),
            Some("41"),
            Some("::1|0"),
            Some("::1|unknown"),
            Some("not-an-address|41"),
            Some("::1|41\nmalformed"),
            Some("127.0.0.1|41"),
        ] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                listeners,
                Some(&processes),
                ipv6,
            ));
        }
        for processes in [None, Some([].as_slice())] {
            assert!(!cdp_endpoint_listener_queries_verify_codex_shell(
                Some("::1|41"),
                processes,
                ipv6,
            ));
        }
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_discovery_falls_back_without_contacting_unknown_ipv4() {
        let processes = cdp_endpoint_test_processes();
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let requests = std::cell::RefCell::new(Vec::new());
        let selected = list_cdp_targets_with_endpoint_checks(
            DEFAULT_CODEX_DEBUG_PORT,
            |endpoint| {
                futures::future::ready(cdp_endpoint_listener_queries_verify_codex_shell(
                    Some("127.0.0.1|99\n::1|41"),
                    Some(&processes),
                    endpoint,
                ))
            },
            |endpoint| {
                requests.borrow_mut().push(endpoint);
                let mut target = cdp_endpoint_test_target(endpoint);
                target.source_endpoint = None;
                futures::future::ready(Ok(vec![target]))
            },
        )
        .await
        .expect("independently verified IPv6 is discoverable");
        assert_eq!(*requests.borrow(), vec![ipv6]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source_endpoint, Some(ipv6));
        assert_eq!(
            cdp_websocket_endpoint(
                selected[0].web_socket_debugger_url.as_deref().unwrap(),
                DEFAULT_CODEX_DEBUG_PORT,
            ),
            Some(ipv6),
        );
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_discovery_rejects_cross_address_websockets_before_fallback() {
        let ipv4 = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let ipv6 = IpAddr::V6(std::net::Ipv6Addr::LOCALHOST);
        let requests = std::cell::RefCell::new(Vec::new());
        let selected = list_cdp_targets_with_endpoint_checks(
            DEFAULT_CODEX_DEBUG_PORT,
            |_| futures::future::ready(true),
            |endpoint| {
                requests.borrow_mut().push(endpoint);
                // The IPv4 response cannot redirect authority to its IPv6 WebSocket.
                futures::future::ready(Ok(vec![cdp_endpoint_test_target(ipv6)]))
            },
        )
        .await
        .expect("only the independently queried matching IPv6 response is accepted");
        assert_eq!(*requests.borrow(), vec![ipv4, ipv6]);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source_endpoint, Some(ipv6));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn cdp_endpoint_identity_listener_query_rejects_partial_native_results() {
        use std::os::windows::process::CommandExt;
        let query = codex_cdp_listener_query_script(DEFAULT_CODEX_DEBUG_PORT);
        for (error_category, emit_row, successful) in [
            ("PermissionDenied", true, false),
            ("InvalidOperation", true, false),
            ("ObjectNotFound", true, false),
            ("ObjectNotFound", false, true),
        ] {
            // Shadow the command: this test never inspects the real host ports.
            let row = if emit_row {
                "[pscustomobject]@{ LocalAddress = '::1'; OwningProcess = 41 }"
            } else {
                ""
            };
            let mock = format!(
                r#"
function Get-NetTCPConnection {{
    [CmdletBinding()]
    param([string]$State, [int]$LocalPort)
    if ($State -ne 'Listen' -or $LocalPort -ne {DEFAULT_CODEX_DEBUG_PORT}) {{ throw 'unexpected_query_scope' }}
    {row}
    Write-Error -Message 'fixture_query_error' -Category {error_category}
}}
{query}
"#
            );
            let output = crate::powershell::command()
                .args(["-NoProfile", "-NonInteractive", "-Command", &mock])
                .creation_flags(0x08000000)
                .output()
                .expect("run mocked listener query");
            assert_eq!(output.status.success(), successful, "{error_category}");
            if !successful {
                assert!(
                    output.stdout.is_empty(),
                    "a partial native snapshot cannot emit authorization rows",
                );
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn guardian_cdp_discovery_filters_ports_after_checking_native_query_errors() {
        use std::os::windows::process::CommandExt;
        let query = codex_cdp_listener_snapshot_query_script(Some(&[9229, 9230]));
        for (rows, error, expected) in [
            ("$matching; $outside", "", Some("9229|::1|41")),
            (
                "$outside",
                "Write-Error -Message 'fixture_query_error' -Category ObjectNotFound",
                None,
            ),
        ] {
            let mock = format!(
                r#"
function Get-NetTCPConnection {{
    [CmdletBinding()]
    param([string]$State)
    if ($State -ne 'Listen') {{ throw 'unexpected_query_scope' }}
    $matching = [pscustomobject]@{{ LocalPort = 9229; LocalAddress = '::1'; OwningProcess = 41 }}
    $outside = [pscustomobject]@{{ LocalPort = 12345; LocalAddress = '127.0.0.1'; OwningProcess = 42 }}
    {rows}
    {error}
}}
{query}
"#
            );
            let output = crate::powershell::command()
                .args(["-NoProfile", "-NonInteractive", "-Command", &mock])
                .creation_flags(0x08000000)
                .output()
                .expect("run mocked batched listener query");
            assert_eq!(output.status.success(), expected.is_some());
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected.unwrap_or("")
            );
        }
    }

    #[tokio::test]
    async fn cdp_endpoint_identity_http_client_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind owned redirect fixture");
        let address = listener.local_addr().expect("redirect fixture address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept owned HTTP request");
            let mut request = [0; 2048];
            stream
                .read(&mut request)
                .await
                .expect("read HTTP fixture request");
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{address}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream
                .write_all(response.as_bytes())
                .await
                .expect("return redirect");
        });
        let response = codex_cdp_http_client()
            .expect("production CDP HTTP client")
            .get(format!("http://{address}/json"))
            .send()
            .await
            .expect("return the original response without following it");
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        server.await.expect("owned redirect fixture stopped");
    }

    #[test]
    fn renderer_failure_message_distinguishes_detected_cdp_target_from_missing_port() {
        let reachable = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            pages_by_port: vec![(
                9229,
                vec![cdp_endpoint_test_target(CDP_LOOPBACK_ENDPOINTS[0])],
            )],
            complete: true,
            ..Default::default()
        });
        assert!(reachable.contains("renderer target detected on a CDP port"));
        assert!(reachable.contains("Retry the renderer compatibility check"));
        assert!(!reachable.contains("Fully quit Codex"));

        let pending = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            pending_port: Some(41823),
            ..Default::default()
        });
        assert!(pending.contains("renderer is still connecting"));
        assert!(!pending.contains("Fully quit Codex"));

        let unknown = codex_renderer_injection_failure_message(&CodexCdpDiscovery::default());
        assert!(unknown.contains("could not verify"));
        assert!(!unknown.contains("Fully quit Codex"));

        let missing = codex_renderer_injection_failure_message(&CodexCdpDiscovery {
            complete: true,
            ..Default::default()
        });
        assert!(missing.contains("without an injectable CDP port"));
        assert!(missing.contains("Fully quit Codex"));
    }

    #[test]
    fn windows_codex_package_candidates_cover_known_desktop_layouts() {
        let root = PathBuf::from(r"C:\Program Files\WindowsApps\OpenAI.Codex_26.608.1.0_x64__id");
        let candidates = windows_codex_package_executable_candidates(&root);

        assert!(candidates.contains(&root.join("app").join("ChatGPT.exe")));
        assert!(candidates.contains(&root.join("app").join("Codex.exe")));
        assert!(candidates.contains(&root.join("app").join("resources").join("Codex.exe")));
        assert!(!candidates.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "codex.exe")
        }));
    }

    /// 验证 Appx manifest 里的新版 `ChatGPT.exe` 与旧版 `Codex.exe` 都会进入候选。
    #[test]
    fn appx_manifest_candidates_use_declared_desktop_executable() {
        let package_dir = tempfile::tempdir().expect("create appx package temp dir");
        std::fs::write(
            package_dir.path().join("AppxManifest.xml"),
            r#"
<Package>
  <Applications>
    <Application Id="UnifiedApp" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication" />
    <Application Id="App" Executable="app/bin/Codex.exe" EntryPoint="Windows.FullTrustApplication" />
    <Application Id="Cli" Executable="app/resources/codex.exe" EntryPoint="Windows.FullTrustApplication" />
  </Applications>
</Package>
"#,
        )
        .expect("write appx manifest");

        let candidates = windows_codex_package_executable_candidates(package_dir.path());

        assert_eq!(candidates[0], package_dir.path().join(r"app\ChatGPT.exe"));
        assert!(candidates.contains(&package_dir.path().join(r"app\bin\Codex.exe")));
        assert!(!candidates.iter().any(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "codex.exe")
        }));
    }

    /// 验证 MSIX/Appx 包名版本解析兼容稳定版和预览版包名。
    #[test]
    fn codex_desktop_version_sort_keys_parse_package_and_appx_versions() {
        assert_eq!(
            version_tuple_from_package_name("OpenAI.Codex_26.623.141536.0_x64__2p2nqsd0c76g0"),
            vec![26, 623, 141536, 0]
        );
        assert_eq!(
            version_tuple_from_package_name("OpenAI.Codex.Preview_27.1.2.3_x64__2p2nqsd0c76g0"),
            vec![27, 1, 2, 3]
        );
        assert_eq!(
            version_tuple_from_text("26.623.141536.0"),
            vec![26, 623, 141536, 0]
        );
        assert!(version_tuple_from_package_name("Other.Package.Without.Version").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn powershell_timeout_terminates_and_reaps_stalled_child() {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let mut command = crate::powershell::command();
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Start-Sleep -Seconds 30",
            ])
            .creation_flags(CREATE_NO_WINDOW);

        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, Duration::from_secs(1));

        assert!(output.is_none(), "stalled PowerShell should time out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timed-out PowerShell child must be terminated and reaped promptly"
        );
    }

    // These fixtures exercise child liveness without enumerating host processes,
    // opening a provider connection, or relying on PowerShell startup timing.
    const NATIVE_QUERY_TEST_CHILD_ENV: &str = "CC_SWITCH_NATIVE_QUERY_TEST_CHILD";

    fn native_query_test_child(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command
            .args([
                "--exact",
                "codex_desktop::tests::native_query_child_fixture",
                "--nocapture",
            ])
            .env(NATIVE_QUERY_TEST_CHILD_ENV, mode);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        command
    }

    #[test]
    fn native_query_child_fixture() {
        match std::env::var(NATIVE_QUERY_TEST_CHILD_ENV).as_deref() {
            Ok("stall") => std::thread::sleep(Duration::from_secs(30)),
            Ok("output") => {
                use std::io::Write;
                std::io::stdout()
                    .write_all(b"native-query-stdout")
                    .expect("fixture stdout");
                std::io::stderr()
                    .write_all(b"native-query-stderr")
                    .expect("fixture stderr");
            }
            _ => {}
        }
    }

    #[test]
    fn native_query_output_runner_bounds_a_stalled_test_child() {
        let mut command = native_query_test_child("stall");
        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, Duration::from_millis(200));
        assert!(output.is_none(), "a stalled native child must fail closed");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stalled child cleanup must not block subsequent guardian checks"
        );
    }

    #[test]
    fn native_query_output_runner_preserves_both_output_streams() {
        let mut command = native_query_test_child("output");
        let output = command_output_with_timeout(&mut command, CODEX_NATIVE_QUERY_TIMEOUT)
            .expect("fixture child should finish within the native query budget");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("native-query-stdout"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("native-query-stderr"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_query_wait_does_not_block_the_guardian_executor() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let query = tokio::spawn(run_codex_native_query(move || {
            let _ = started_tx.send(());
            // Even a regressed inline execution is bounded so this test cannot hang.
            release_rx.recv_timeout(Duration::from_secs(2)).is_ok()
        }));
        started_rx.await.expect("native query started");
        assert!(
            !query.is_finished(),
            "the current-thread executor must run while a native query is waiting"
        );
        release_tx.send(()).expect("native query is still waiting");
        assert_eq!(query.await.expect("native query task"), Some(true));
    }

    /// 验证只接受平台 Desktop shell，避免把 CLI/app-server `codex` 用于 renderer 解锁。
    #[test]
    fn codex_desktop_executable_validation_rejects_cli_launcher() {
        let desktop_dir = tempfile::tempdir().expect("create desktop temp dir");
        let desktop = write_desktop_test_executable(desktop_dir.path());
        let resolved = canonical_codex_desktop_executable_path(&desktop)
            .expect("platform Desktop executable should be accepted");
        assert!(resolved.ends_with(desktop_test_executable_name()));

        let cli_dir = tempfile::tempdir().expect("create cli temp dir");
        let cli = cli_dir.path().join(cli_test_executable_name());
        std::fs::write(&cli, "").expect("write cli exe");
        let error = canonical_codex_desktop_executable_path(&cli)
            .expect_err("lowercase CLI codex should be rejected");
        assert!(error.contains("not Codex Desktop"));
    }

    /// 验证新版通用壳只有位于 OpenAI.Codex 包目录时才会被接入 Codex 修复链路。
    #[cfg(target_os = "windows")]
    #[test]
    fn unified_chatgpt_shell_requires_codex_msix_ancestor() {
        let package_dir = tempfile::tempdir().expect("create windows apps temp dir");
        let package_root = package_dir
            .path()
            .join("OpenAI.Codex_26.707.3748.0_x64__2p2nqsd0c76g0");
        let shell = package_root.join("app").join("ChatGPT.exe");
        std::fs::create_dir_all(shell.parent().expect("unified shell parent"))
            .expect("create unified shell parent");
        std::fs::write(&shell, "").expect("write unified shell");

        let resolved = canonical_codex_desktop_executable_path(&shell)
            .expect("OpenAI.Codex unified shell should be accepted");
        assert!(resolved.ends_with(Path::new("app").join("ChatGPT.exe")));

        let unrelated = package_dir.path().join("ChatGPT.exe");
        std::fs::write(&unrelated, "").expect("write unrelated ChatGPT shell");
        assert!(canonical_codex_desktop_executable_path(&unrelated).is_err());
    }

    /// 验证运行中进程探测也按可执行文件名精确区分 Desktop 和小写 app-server。
    #[cfg(target_os = "windows")]
    #[test]
    fn codex_main_process_probe_filters_cli_launcher_name_case() {
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("$ErrorActionPreference = 'Stop'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("$legacyCodex = $leaf -ceq 'Codex.exe'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("Name = 'ChatGPT.exe'"));
        assert!(DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains("OpenAI\\.Codex"));
        assert!(!DETECT_CODEX_MAIN_PROCESS_SCRIPT.contains(" -ieq 'Codex.exe'"));
    }

    #[test]
    fn windows_codex_main_process_probe_distinguishes_absence_from_query_failure() {
        let executable = r"C:\Codex\Codex.exe";
        assert_eq!(
            parse_windows_codex_main_process_output(true, executable.as_bytes()),
            Ok(Some(PathBuf::from(executable)))
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"\r\n"),
            Ok(None)
        );
        assert_eq!(parse_windows_codex_main_process_output(false, b""), Err(()));
        assert_eq!(
            parse_windows_codex_main_process_output(false, executable.as_bytes()),
            Err(())
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"\xff"),
            Err(())
        );
        assert_eq!(
            parse_windows_codex_main_process_output(true, b"unexpected\r\nmultiple lines"),
            Err(())
        );
    }

    /// 验证已确认的 Desktop 路径能写入状态文件并再次读回。
    #[test]
    fn remembered_codex_desktop_executable_round_trips_confirmed_path() {
        let desktop_dir = tempfile::tempdir().expect("create confirmed desktop temp dir");
        let desktop = write_desktop_test_executable(desktop_dir.path());
        let state_dir = tempfile::tempdir().expect("create state temp dir");
        let state_path = state_dir
            .path()
            .join(REMEMBERED_CODEX_DESKTOP_EXECUTABLE_FILENAME);

        let remembered = remember_codex_desktop_executable_at(&state_path, &desktop)
            .expect("remember confirmed desktop path");
        let loaded = read_remembered_codex_desktop_executable_from(&state_path)
            .expect("read remembered desktop path");

        assert_eq!(loaded, remembered);
        assert!(loaded.ends_with(desktop_test_executable_name()));
    }

    /// 旧 Codex.app 和统一 ChatGPT.app 都必须按 bundle 元数据解析主程序，不能硬编码壳名称。
    #[test]
    fn macos_codex_bundle_metadata_accepts_legacy_and_unified_shells() {
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/Codex.app"),
                "com.openai.codex",
                "Codex",
            ),
            Some(PathBuf::from(
                "/Applications/Codex.app/Contents/MacOS/Codex"
            ))
        );
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.codex",
                "ChatGPT",
            ),
            Some(PathBuf::from(
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            ))
        );
    }

    /// 独立 ChatGPT 即使目录和主程序同名，也不能进入 Codex Desktop/CDP 链路。
    #[test]
    fn macos_chatgpt_bundle_rejects_non_codex_identity_and_unsafe_executable_names() {
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.chat",
                "ChatGPT",
            ),
            None
        );
        assert_eq!(
            macos_codex_bundle_executable_from_metadata(
                Path::new("/Applications/ChatGPT.app"),
                "com.openai.codex",
                "../Codex",
            ),
            None
        );
    }

    /// 反查 bundle 时兼容两代包装，但拒绝 Framework 内部 Service.app 和无关应用。
    #[test]
    fn macos_codex_bundle_ancestor_accepts_only_supported_top_level_shells() {
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new("/Applications/Codex.app/Contents/MacOS/Codex")),
            Some(PathBuf::from("/Applications/Codex.app"))
        );
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new(
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            )),
            Some(PathBuf::from("/Applications/ChatGPT.app"))
        );
        assert_eq!(
            macos_codex_bundle_ancestor(Path::new("/Applications/Other.app/Contents/MacOS/Other")),
            None
        );
    }

    /// Spotlight 不可用时也必须从系统和用户 Applications 目录发现统一壳。
    #[test]
    fn macos_common_candidates_include_legacy_and_unified_bundles() {
        let candidates = macos_codex_common_bundle_candidates();
        assert!(candidates.contains(&PathBuf::from("/Applications/Codex.app")));
        assert!(candidates.contains(&PathBuf::from("/Applications/ChatGPT.app")));
        if let Some(home) = std::env::var_os("HOME") {
            let applications = PathBuf::from(home).join("Applications");
            assert!(candidates.contains(&applications.join("Codex.app")));
            assert!(candidates.contains(&applications.join("ChatGPT.app")));
        }
    }

    /// 验证 Linux desktop entry 只提取绝对路径 Exec，忽略包装命令。
    #[test]
    fn linux_desktop_entry_exec_parser_keeps_absolute_exec_paths() {
        let values = linux_desktop_entry_exec_values(
            "Name=Codex\nExec=/opt/Codex/Codex --no-sandbox %U\nExec=flatpak run com.openai.Codex\n",
        );
        assert_eq!(values, vec!["/opt/Codex/Codex"]);
    }

    #[test]
    fn default_cdp_port_waits_for_positive_codex_page_identity() {
        let targets = vec![CdpTarget {
            id: "codex-page".to_string(),
            target_type: "page".to_string(),
            title: String::new(),
            url: String::new(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
    }

    #[test]
    fn default_cdp_port_rejects_non_codex_electron_pages() {
        let targets = vec![CdpTarget {
            id: "other-app".to_string(),
            target_type: "page".to_string(),
            title: "Other Electron App".to_string(),
            url: "app://other/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];
        assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
        assert!(pick_codex_page_targets(&targets, 9222).is_err());
    }

    #[test]
    fn packaged_codex_shell_url_is_accepted_even_when_task_title_has_no_codex_marker() {
        let targets = vec![CdpTarget {
            id: "codex-task".to_string(),
            target_type: "page".to_string(),
            title: "Fix production payment blockers".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        }];

        assert!(pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            false
        )
        .is_err());
        let picked = pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            true,
        )
        .expect("the packaged Codex renderer target should be recognized");
        assert_eq!(picked[0].id, "codex-task");
    }

    #[test]
    fn packaged_shell_url_needs_verified_listener_on_shared_cdp_ports() {
        for url in ["app://-/index.html", "app://-/"] {
            let target = CdpTarget {
                id: "generic-shell".to_string(),
                target_type: "page".to_string(),
                title: "Other Electron App".to_string(),
                url: url.to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9222/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            };
            assert!(!target_matches_codex_desktop(&target, false));
            assert!(target_matches_codex_desktop(&target, true));
        }
    }

    #[test]
    fn cdp_listener_identity_requires_matching_verified_shell_pid() {
        let shell = crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: None,
            command_line: None,
            started_at: None,
            is_app_server: false,
        };
        let app_server = crate::commands::CodexAppServerProcessDiagnostics {
            pid: 42,
            is_app_server: true,
            ..shell.clone()
        };
        let processes = [shell, app_server];
        assert!(cdp_listener_belongs_to_verified_codex_shell(
            &[41],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[42],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[99],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[41, 99],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(
            &[],
            &processes
        ));
        assert!(!cdp_listener_belongs_to_verified_codex_shell(&[41], &[]));
    }

    #[test]
    fn generic_shell_target_requires_successful_owner_queries_even_with_declared_port() {
        let target = CdpTarget {
            id: "generic-shell".to_string(),
            target_type: "page".to_string(),
            title: "Active task".to_string(),
            url: "app://-/index.html".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
            source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        };
        let processes = [crate::commands::CodexAppServerProcessDiagnostics {
            pid: 41,
            name: Some("ChatGPT.exe".to_string()),
            executable_path: None,
            command_line: Some(r#""ChatGPT.exe" --remote-debugging-port=9229"#.to_string()),
            started_at: None,
            is_app_server: false,
        }];

        for listener_output in [
            None,
            Some(""),
            Some("not-a-pid"),
            Some("99"),
            Some("41\n99"),
        ] {
            let verified = cdp_listener_queries_verify_codex_shell(
                listener_output,
                Some(processes.as_slice()),
            );
            assert!(
                !verified,
                "owner evidence must fail closed: {listener_output:?}"
            );
            assert!(pick_codex_page_targets_with_listener_identity(
                std::slice::from_ref(&target),
                DEFAULT_CODEX_DEBUG_PORT,
                verified,
            )
            .is_err());
        }
        assert!(!cdp_listener_queries_verify_codex_shell(Some("41"), None));

        let verified =
            cdp_listener_queries_verify_codex_shell(Some("41"), Some(processes.as_slice()));
        assert!(verified);
        assert!(pick_codex_page_targets_with_listener_identity(
            &[target],
            DEFAULT_CODEX_DEBUG_PORT,
            verified,
        )
        .is_ok());
    }

    #[test]
    fn cdp_listener_pid_parser_rejects_invalid_and_zero_process_ids() {
        assert_eq!(
            parse_cdp_listener_process_ids("41\np42\np42\np0\n-7\nnot-a-pid\n"),
            vec![41, 42]
        );
    }

    #[test]
    fn cdp_ports_never_treat_codex_web_pages_as_desktop_renderers() {
        for url in [
            "https://example.org/codex",
            "http://localhost:3000/codex",
            "chrome://newtab/",
        ] {
            let targets = vec![CdpTarget {
                id: "browser-page".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: url.to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            }];
            assert!(pick_codex_page_targets(&targets, DEFAULT_CODEX_DEBUG_PORT).is_err());
            assert!(pick_codex_page_targets(&targets, 9222).is_err());
        }
    }

    #[test]
    fn codex_cdp_port_injects_all_matching_pages() {
        let targets = vec![
            CdpTarget {
                id: "codex-main".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/index.html".to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/1".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            },
            CdpTarget {
                id: "codex-dialog".to_string(),
                target_type: "page".to_string(),
                title: "Codex".to_string(),
                url: "app://codex/dialog.html".to_string(),
                web_socket_debugger_url: Some("ws://127.0.0.1:9229/devtools/page/2".to_string()),
                source_endpoint: Some(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            },
        ];

        let picked = pick_codex_page_targets_with_listener_identity(
            &targets,
            DEFAULT_CODEX_DEBUG_PORT,
            true,
        )
        .expect("all Codex targets should be injectable");
        assert_eq!(
            picked
                .iter()
                .map(|target| target.id.as_str())
                .collect::<Vec<_>>(),
            vec!["codex-main", "codex-dialog"]
        );
    }
