    use super::*;

    #[test]
    fn official_owned_catalog_backfill_restores_source_context_preferences_only() {
        let source = "model_context_window = 272000\nmodel_auto_compact_token_limit = 244800\n";
        let mut provider = Provider::with_id(
            "managed-context".into(),
            "Managed OAuth".into(),
            json!({"config":source}),
            None,
        );
        provider.category = Some("custom".into());
        provider.meta = Some(crate::provider::ProviderMeta {
            provider_type: Some("codex_oauth".into()),
            ..Default::default()
        });
        let live = format!("model = \"normalized-live\"\nmodel_catalog_json = \"C:/test/{CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME}\"\n[features]\nmemories = true\n[mcp_servers.user]\ncommand = \"keep\"\n");
        let before = provider.settings_config.clone();
        let stored = codex_context_config_for_storage(&live, &provider).unwrap();
        let doc = stored.parse::<DocumentMut>().unwrap();
        assert_eq!(doc["model_context_window"].as_integer(), Some(272000));
        assert_eq!(
            doc["model_auto_compact_token_limit"].as_integer(),
            Some(244800)
        );
        assert_eq!(doc["model"].as_str(), Some("normalized-live"));
        assert_eq!(doc["features"]["memories"].as_bool(), Some(true));
        assert_eq!(doc["mcp_servers"]["user"]["command"].as_str(), Some("keep"));
        assert_eq!(provider.settings_config, before);

        provider.settings_config["config"] =
            json!("model = \"source-with-no-global-preference\"\n");
        let live_with_globals = format!(
            "model_context_window = 999000\nmodel_auto_compact_token_limit = 888000\n{live}"
        );
        let stored = codex_context_config_for_storage(&live_with_globals, &provider).unwrap();
        let doc = stored.parse::<DocumentMut>().unwrap();
        assert!(doc.get("model_context_window").is_none());
        assert!(doc.get("model_auto_compact_token_limit").is_none());
        assert_eq!(doc["features"]["memories"].as_bool(), Some(true));

        let external =
            live_with_globals.replace(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME, "user-catalog.json");
        assert_eq!(
            codex_context_config_for_storage(&external, &provider).unwrap(),
            external
        );
        provider.meta = None;
        assert_eq!(
            codex_context_config_for_storage(&live_with_globals, &provider).unwrap(),
            live_with_globals
        );
    }

    #[test]
    fn native_context_cache_keeps_default_maximum_and_token_budgets_independent() {
        let entries = vec![
            json!({"slug":"default-and-max", "context_window":272000, "max_context_window":1000000, "max_input_tokens":800000}),
            json!({"slug":"camel-default", "contextWindow":"128000", "max_context_window":2000000}),
            json!({"slug":"max-only", "max_context_window":1000000}),
            json!({"slug":"camel-max-only", "maxContextWindow":1000000}),
            json!({"slug":"input-only", "max_input_tokens":800000, "maxInputTokens":800000}),
            json!({"slug":"invalid-default", "context_window":0, "max_context_window":1000000}),
        ];
        let mut keyed_entries = serde_json::Map::new();
        for entry in &entries {
            let mut keyed_entry = entry.clone();
            let id = keyed_entry.as_object_mut().unwrap().remove("slug").unwrap();
            keyed_entries.insert(id.as_str().unwrap().to_string(), keyed_entry);
        }
        for cache in [json!({"models":entries}), json!({"models":keyed_entries})] {
            let windows = codex_model_context_windows_from_cache(&cache);
            assert_eq!(windows.len(), 2);
            assert_eq!(windows.get("default-and-max"), Some(&272000));
            assert_eq!(windows.get("camel-default"), Some(&128000));
            for id in [
                "max-only",
                "camel-max-only",
                "input-only",
                "invalid-default",
            ] {
                assert!(!windows.contains_key(id), "{id} has no default context");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn native_catalog_max_only_cache_metadata_does_not_enlarge_active_context() {
        let _guard = TestHomeGuard::new();
        write_json_file(
            &get_codex_models_cache_path(),
            &json!({"models":[
                {"slug":"context-max-only", "max_context_window":1000000, "max_input_tokens":800000},
                {"slug":"context-camel-max-only", "maxContextWindow":2000000}
            ]}),
        ).unwrap();
        let settings = json!({"modelCatalog":{"models":[
            {"model":"context-max-only"},
            {"model":"context-camel-max-only"}
        ]}});
        let specs = codex_catalog_model_specs(&settings, "model_context_window = 64000\n");
        assert_eq!(specs.len(), 2);
        for spec in specs {
            assert_eq!(
                spec.context_window, 64000,
                "maximum metadata cannot become a default"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn native_catalog_context_uses_provider_json_aliases_before_cache_and_toml() {
        let _guard = TestHomeGuard::new();
        write_json_file(
            &get_codex_models_cache_path(),
            &json!({"models":[
                {"slug":"context-alias", "context_window":600000},
                {"slug":"wire-model", "context_window":872000}
            ]}),
        )
        .unwrap();
        for key in [
            "contextWindow",
            "context_window",
            "modelContextWindow",
            "model_context_window",
        ] {
            for value in [json!(256000), json!("256000")] {
                let mut settings = json!({"modelCatalog":{"models":[
                    {"model":"context-alias", "upstreamModel":"wire-model"},
                    {"model":"explicit-alias", "upstreamModel":"wire-model", "contextWindow":"128000"},
                    {"model":"snake-alias", "upstreamModel":"wire-model", "contextWindow":null, "context_window":"64000"}
                ]}});
                settings[key] = value;
                let specs = codex_catalog_model_specs(&settings, "model_context_window = 32000\n");
                let alias = specs
                    .iter()
                    .find(|spec| spec.model == "context-alias")
                    .unwrap();
                assert_eq!(
                    alias.context_window, 256000,
                    "provider field {key} outranks cache and TOML"
                );
                assert_eq!(alias.upstream_model.as_deref(), Some("wire-model"));
                assert_eq!(
                    specs
                        .iter()
                        .find(|spec| spec.model == "explicit-alias")
                        .unwrap()
                        .context_window,
                    128000
                );
                assert_eq!(
                    specs
                        .iter()
                        .find(|spec| spec.model == "snake-alias")
                        .unwrap()
                        .context_window,
                    64000
                );
            }
        }
    }

    #[test]
    fn official_managed_catalog_windows_survive_source_and_live_global_overrides() {
        let live = "model_context_window = 128000\nmodel_auto_compact_token_limit = 96000\n[mcp_servers.user]\ncommand = \"keep\"\n";
        let provider = format!("model = \"context-long\"\nmodel_context_window = 272000\nmodel_auto_compact_token_limit = 244800\nmodel_catalog_json = \"C:/test/{}\"\n", CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
        let original_provider = provider.clone();
        let merged = merge_codex_provider_config_for_context(live, &provider, true).unwrap();
        let doc = merged.parse::<DocumentMut>().unwrap();
        assert!(doc.get("model_context_window").is_none());
        assert!(doc.get("model_auto_compact_token_limit").is_none());
        assert_eq!(doc["mcp_servers"]["user"]["command"].as_str(), Some("keep"));
        assert_eq!(
            provider, original_provider,
            "source preferences remain stored"
        );
        for (is_official, config) in [
            (false, provider.clone()),
            (
                true,
                provider.replace(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME, "user-catalog.json"),
            ),
            (
                true,
                "model = \"context-long\"\nmodel_context_window = 272000\n".into(),
            ),
        ] {
            let merged =
                merge_codex_provider_config_for_context(live, &config, is_official).unwrap();
            assert_eq!(
                merged.parse::<DocumentMut>().unwrap()["model_context_window"].as_integer(),
                Some(272000),
                "only a known official provider's owned catalog authorizes cleanup"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn official_owned_context_cleanup_covers_auth_no_auth_and_config_only_writers() {
        for writer in ["auth", "no-auth", "config-only"] {
            let _guard = TestHomeGuard::new();
            crate::settings::reload_settings().unwrap();
            let live_auth = json!({"auth_mode":"chatgpt", "tokens":{"account_id":"source-account", "access_token":"<redacted>"}});
            let selected_auth = json!({"auth_mode":"chatgpt", "tokens":{"account_id":"selected-account", "access_token":"<redacted>"}});
            let live = "model_context_window = 128000\nmodel_auto_compact_token_limit = 96000\n[mcp_servers.user]\ncommand = \"keep\"\n";
            write_codex_live_atomic(&live_auth, Some(live)).unwrap();
            let provider = "model = \"context-long\"\nmodel_context_window = 272000\nmodel_auto_compact_token_limit = 244800\n";
            let settings = json!({"modelCatalog":{"models":[
                {"model":"context-long", "contextWindow":872000},
                {"model":"context-small", "contextWindow":128000}
            ]}});
            let before = settings.clone();
            let profile = CodexCatalogToolProfile::NativeResponses;
            let context = ProviderClassificationContext::from_providers(std::iter::empty());
            if writer == "config-only" {
                let db = crate::database::Database::memory().unwrap();
                db.set_config_snippet("codex", Some("approval_policy = \"never\"\n".into()))
                    .unwrap();
                let mut record = Provider::with_id(
                    "official-context".into(),
                    "Official context".into(),
                    settings.clone(),
                    None,
                );
                record.category = Some("official".into());
                record.settings_config["config"] = json!(provider);
                record.meta = Some(crate::provider::ProviderMeta {
                    common_config_enabled: Some(true),
                    ..Default::default()
                });
                let preparations = CODEX_CONFIG_PREPARATIONS.with(std::cell::Cell::get);
                let publications = codex_catalog_publication_count();
                crate::services::provider::write_codex_config_only_with_common_config(&db, &record)
                    .unwrap();
                assert_eq!(
                    CODEX_CONFIG_PREPARATIONS.with(std::cell::Cell::get),
                    preparations + 1
                );
                assert_eq!(codex_catalog_publication_count(), publications + 1);
            } else {
                let empty_auth = json!({});
                let auth = if writer == "auth" {
                    &selected_auth
                } else {
                    &empty_auth
                };
                write_codex_provider_live_with_catalog_and_provider_context(
                    &settings,
                    Some("official"),
                    auth,
                    Some(provider),
                    profile,
                    &context,
                    None,
                )
                .unwrap();
            }
            let written = read_codex_config_text().unwrap();
            let doc = written.parse::<DocumentMut>().unwrap();
            if writer == "config-only" {
                assert_eq!(doc["approval_policy"].as_str(), Some("never"));
            }
            assert!(doc.get("model_context_window").is_none(), "{writer}");
            assert!(
                doc.get("model_auto_compact_token_limit").is_none(),
                "{writer}"
            );
            assert_eq!(doc["mcp_servers"]["user"]["command"].as_str(), Some("keep"));
            let after_auth: Value = read_json_file(&get_codex_auth_path()).unwrap();
            assert_eq!(
                after_auth,
                if writer == "auth" {
                    selected_auth
                } else {
                    live_auth
                }
            );
            assert_eq!(settings, before, "effective writes preserve source catalog");
        }
    }

    #[test]
    #[serial]
    fn provider_catalog_uses_migrated_native_provider_id() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let auth = json!({"OPENAI_API_KEY": "<redacted>"});
        let provider_config = r#"
model_provider = "openai"
model = "route-model"
[model_providers.openai]
name = "Route"
base_url = "https://provider.example/v1"
wire_api = "responses"
"#;
        let settings = json!({"modelCatalog": {"models": [{"model": "route-model"}]}});

        write_codex_provider_live_with_catalog_without_provider_context(
            &settings,
            Some("custom"),
            &auth,
            Some(provider_config),
            CodexCatalogToolProfile::NativeResponses,
            None,
        )
        .expect("write provider and its catalog");

        let config = read_codex_config_text().unwrap();
        assert_eq!(
            active_codex_model_provider_id(&config.parse::<DocumentMut>().unwrap()).as_deref(),
            Some(CODEX_MIGRATED_PROVIDER_ID)
        );
        let catalog = read_codex_model_catalog_snapshot(&config)
            .expect("catalog must match the final TOML provider and revision")
            .unwrap();
        let cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
        assert_eq!(catalog["ccSwitchModelProvider"], CODEX_MIGRATED_PROVIDER_ID);
        assert_eq!(
            cache["ccSwitchModelProvider"],
            catalog["ccSwitchModelProvider"]
        );
        assert_eq!(
            cache[CODEX_CATALOG_REVISION_FIELD],
            catalog[CODEX_CATALOG_REVISION_FIELD]
        );
        assert_eq!(catalog["models"][0]["slug"], "route-model");
    }

    #[test]
    #[serial_test::serial]
    fn managed_oauth_context_projection_uses_provider_identity_without_changing_auth_ownership() {
        for writer in ["classified", "unclassified", "config-only"] {
            let _guard = TestHomeGuard::new();
            crate::settings::reload_settings().unwrap();
            let account = format!("native-context-{}", uuid::Uuid::new_v4());
            crate::services::codex_oauth_models::record_authenticated_model_limits(
                &account,
                &[crate::services::model_fetch::FetchedModel {
                    id: "context-wire".into(),
                    context_window: Some(272000),
                    max_context_window: Some(450000),
                    ..Default::default()
                }],
            );
            let login = json!({"auth_mode":"chatgpt", "tokens":{"access_token":"<redacted>"}});
            write_codex_live_atomic(
                &login,
                Some("model_context_window = 64000\nmodel_auto_compact_token_limit = 48000\n"),
            )
            .unwrap();
            let mut provider = Provider::with_id(
                "managed-context".into(),
                "Managed OAuth".into(),
                json!({
                    "config":"model = \"context-alias\"\nmodel_context_window = 128000\nmodel_auto_compact_token_limit = 96000\n",
                    "modelCatalog":{"models":[
                        {"model":"context-alias", "upstreamModel":"context-wire"},
                        {"model":"context-explicit", "upstreamModel":"context-wire", "contextWindow":64000}
                    ]}
                }),
                None,
            );
            provider.category = Some("custom".into());
            provider.meta = Some(crate::provider::ProviderMeta {
                provider_type: Some("codex_oauth".into()),
                auth_binding: Some(crate::provider::AuthBinding {
                    source: crate::provider::AuthBindingSource::ManagedAccount,
                    auth_provider: Some("codex_oauth".into()),
                    account_id: Some(account),
                }),
                ..Default::default()
            });
            let before = provider.settings_config.clone();
            let settings = &provider.settings_config;
            let config = settings["config"].as_str();
            let context = ProviderClassificationContext::from_providers(std::iter::once(&provider));
            let category = provider.category.as_deref();
            let profile = CodexCatalogToolProfile::NativeResponses;
            let selected_auth = json!({"auth_mode":"chatgpt", "tokens":{"account_id":"different", "access_token":"<redacted>"}});
            match writer {
                "classified" => write_codex_provider_live_with_catalog_and_provider_context(
                    settings,
                    category,
                    &selected_auth,
                    config,
                    profile,
                    &context,
                    Some(&provider),
                ),
                "unclassified" => write_codex_provider_live_with_catalog_without_provider_context(
                    settings,
                    category,
                    &selected_auth,
                    config,
                    profile,
                    Some(&provider),
                ),
                _ => crate::services::provider::write_codex_config_only_with_common_config(
                    &crate::database::Database::memory().unwrap(),
                    &provider,
                ),
            }
            .unwrap();
            let written = read_codex_config_text().unwrap();
            let doc = written.parse::<DocumentMut>().unwrap();
            assert!(doc.get("model_context_window").is_none(), "{writer}");
            assert!(
                doc.get("model_auto_compact_token_limit").is_none(),
                "{writer}"
            );
            let catalog: Value =
                read_json_file(Path::new(doc["model_catalog_json"].as_str().unwrap())).unwrap();
            let rows = catalog["models"].as_array().unwrap();
            let default = rows
                .iter()
                .find(|entry| entry["slug"] == "context-alias")
                .unwrap();
            let explicit = rows
                .iter()
                .find(|entry| entry["slug"] == "context-explicit")
                .unwrap();
            assert_eq!(default["context_window"], 272000, "{writer}");
            assert_eq!(explicit["context_window"], 64000, "{writer}");
            let after_auth: Value = read_json_file(&get_codex_auth_path()).unwrap();
            assert_eq!(
                after_auth, login,
                "custom category keeps existing auth ownership"
            );
            assert_eq!(
                provider.settings_config, before,
                "defaults apply only to effective clones"
            );
        }
    }

    #[test]
    fn required_live_config_snapshot_distinguishes_missing_from_existing_empty_config() {
        let directory = tempfile::tempdir().expect("create snapshot directory");
        let path = directory.path().join("config.toml");
        assert!(read_existing_codex_config_text_at(&path).is_err());
        std::fs::write(&path, "").expect("write explicitly empty config");
        assert_eq!(read_existing_codex_config_text_at(&path).unwrap(), "");
    }

    #[test]
    fn deepseek_vendor_catalog_keeps_mcp_tools_directly_visible() {
        let models = load_codex_deepseek_official_catalog_models();
        assert!(
            !models.is_empty(),
            "bundled DeepSeek catalog must have models"
        );

        for model in models {
            assert_eq!(
                model.get("supports_search_tool"),
                Some(&json!(false)),
                "DeepSeek cannot consume Codex tool_search; MCP tools must remain inline"
            );
        }
    }

    #[test]
    fn deepseek_vision_catalog_preserves_official_modalities_and_reasoning() {
        let models = load_codex_deepseek_official_catalog_models();
        let vision = models
            .iter()
            .find(|model| {
                model.get("slug").and_then(Value::as_str) == Some("deepseek-v4-flash-vision-exp")
            })
            .expect("bundled DeepSeek catalog must include Flash Vision");

        assert_eq!(
            vision.get("input_modalities"),
            Some(&json!(["text", "image"]))
        );
        assert_eq!(
            vision.get("supports_image_detail_original"),
            Some(&json!(true))
        );
        assert_eq!(vision.get("context_window"), Some(&json!(1_048_576)));
        assert_eq!(vision.get("max_context_window"), Some(&json!(1_048_576)));
        assert_eq!(vision.get("default_reasoning_level"), Some(&json!("high")));
        assert_eq!(
            vision.get("supported_reasoning_levels"),
            Some(&json!([
                {"effort": "low", "description": "Fast responses with lighter reasoning"},
                {"effort": "high", "description": "Extra high reasoning depth for complex problems"},
                {"effort": "max", "description": "Maximum reasoning depth for the hardest problems"}
            ]))
        );
    }

    #[test]
    fn vendor_catalog_modalities_resolve_unknown_and_preserve_authoritative_declarations() {
        let config = r#"
model_provider = "deepseek"

[model_providers.deepseek]
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;
        let cases = [
            (
                "unknown-fails-open",
                json!({"modelCatalog": {"models": [{"model": "deepseek-future-vision"}]}}),
                vec!["text", "image"],
            ),
            (
                "explicit-text-only-wins",
                json!({"modelCatalog": {"models": [{
                    "model": "deepseek-future-vision",
                    "inputModalities": ["text"]
                }]}}),
                vec!["text"],
            ),
            (
                "matched-vendor-entry-wins",
                json!({"modelCatalog": {"models": [{"model": "deepseek-v4-flash"}]}}),
                vec!["text"],
            ),
        ];

        for (name, settings, expected) in cases {
            let catalog = codex_model_catalog_from_settings(
                &settings,
                config,
                CodexCatalogToolProfile::NativeResponses,
            )
            .expect("vendor catalog generation should not error")
            .expect("non-empty modelCatalog must yield a catalog");
            let actual: Vec<&str> = catalog["models"][0]["input_modalities"]
                .as_array()
                .expect("input_modalities array")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(actual, expected, "case={name}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn router_catalog_marks_deepseek_alias_as_raw_reasoning_across_picker_sources() {
        let _home = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let target = Provider::with_id(
            "deepseek".into(),
            "DeepSeek".into(),
            json!({
                "baseUrl": "https://api.deepseek.com/v1",
                "apiFormat": "openai_responses",
                "modelCatalog": {"models": [
                    {"model": "deepseek-flash"},
                    {"model": "deepseek-pro", "reasoning_summary_format": " concise ",
                     "defaultReasoningSummary": "auto"}
                ]}
            }),
            None,
        );
        let relay = Provider::with_id(
            "relay".into(),
            "Relay".into(),
            json!({"baseUrl": "https://relay.example/v1", "apiFormat": "openai_chat",
                "modelCatalog": {"models": [{"model": "deepseek-relay"}]}}),
            None,
        );
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2, "enabled": true, "defaultRouteId": "native",
                "routes": [
                    {"id": "native", "enabled": true, "targetProviderId": "deepseek",
                     "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"},
                     "aliases": {"native-raw": "deepseek-flash", "native-override": "deepseek-pro"}},
                    {"id": "relay", "enabled": true, "targetProviderId": "relay",
                     "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}}
                ]
            }}),
            None,
        );
        for provider in [&target, &relay, &router] {
            db.save_provider("codex", provider).expect("save provider");
        }
        let config = r#"
model_provider = "codex_model_router_v2"
wire_api = "responses"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;
        seed_codex_models_cache(json!([
            {"slug": "native-raw", "reasoning_summary_format": "disabled", "default_reasoning_summary": "auto"},
            {"slug": "native-override", "reasoningSummaryFormat": "experimental", "defaultReasoningSummary": "none"},
            {"slug": "deepseek-relay", "reasoningSummaryFormat": "experimental",
             "reasoning_summary_format": "experimental", "defaultReasoningSummary": "auto",
             "default_reasoning_summary": "auto"}
        ]));
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                .expect("compile provider aliases");
        let settings = &artifact.projection_settings;
        let reasoning = compiled_reasoning_for_projection(settings, &artifact)
            .expect("validate the compiled catalog evidence");
        let source_models = CatalogModelIndex::new(settings);
        let specs = codex_catalog_model_specs_with_compiled_reasoning(
            settings,
            &source_models,
            config,
            Some(&reasoning),
        );
        let ids = codex_catalog_reasoning_authoritative_ids(&specs, Some(&reasoning));
        let (catalog, _) = projected_codex_model_catalog(
            settings,
            &source_models,
            config,
            CodexCatalogToolProfile::NativeResponses,
            &specs,
            &ids,
            true,
        )
        .expect("publish compiled picker catalog");
        let cache = projected_codex_models_cache_entries(
            &catalog,
            &codex_official_models_snapshot().expect("seeded official metadata"),
            &ids,
        )
        .expect("project cache");
        let mut document = DocumentMut::new();
        document["models"] = codex_provider_models_toml_array(&specs, Some(&catalog));
        let inline: toml::Value = toml::from_str(&document.to_string()).expect("inline models");
        let entries = catalog["models"].as_array().expect("catalog models");
        for (model_id, expected_fields) in [
            ("native-raw", [Some("experimental"), Some("none")]),
            ("native-override", [Some("concise"), Some("auto")]),
            ("deepseek-relay", [None, Some("none")]),
        ] {
            let index = entries
                .iter()
                .position(|model| model["model"] == model_id)
                .expect("projected model exists");
            let inline_entry = &inline["models"][index];
            for (fields, expected) in REASONING_SUMMARY_PICKER_FIELDS
                .into_iter()
                .zip(expected_fields)
            {
                for field in fields {
                    assert_eq!(
                        entries[index][field].as_str(),
                        expected,
                        "catalog {model_id} {field}"
                    );
                    assert_eq!(
                        cache[index][field].as_str(),
                        expected,
                        "cache {model_id} {field}"
                    );
                    assert_eq!(
                        inline_entry.get(field).and_then(toml::Value::as_str),
                        expected,
                        "inline {model_id} {field}"
                    );
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn catalog_projection_resolves_specs_from_one_inventory_pass() {
        use crate::codex_multirouter::catalog::take_catalog_row_visits;

        let _home = TestHomeGuard::new();
        let config = "model = \"catalog-work-model-0\"\n";
        for row_count in [8, 256] {
            let rows = (0..row_count)
                .map(|index| json!({"model": format!("catalog-work-model-{index}")}))
                .collect::<Vec<_>>();
            let settings = json!({"modelCatalog": {"models": rows}});
            for _ in 0..2 {
                take_catalog_row_visits();
                let prepared = plan_codex_config_with_model_catalog_compiled(
                    &settings,
                    config,
                    CodexCatalogToolProfile::NativeResponses,
                    None,
                    None,
                    None,
                    CodexCatalogOwner::default(),
                )
                .expect("plan catalog projection")
                .catalog
                .expect("prepared catalog");
                assert_eq!(prepared.specs.len(), row_count);
                assert_eq!(
                    prepared.contents["models"].as_array().unwrap().len(),
                    row_count
                );
                assert_eq!(take_catalog_row_visits(), row_count);
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn catalog_modalities_follow_the_unique_enabled_public_model() {
        let _home = TestHomeGuard::new();
        let settings = json!({"modelCatalog": {"models": [
            {"model": "old", "slug": "new", "enabled": false, "supportsImage": false},
            {"model": "new", "capabilities": {"supportsImage": true}},
            {"model": "shared", "supportsImage": true},
            {"model": "Shared", "enabled": false, "supportsImage": false}
        ]}});
        let specs = codex_catalog_model_specs(&settings, "");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model, "new");
        assert!(!specs[0].text_only);
        assert_eq!(
            codex_catalog_capabilities_for_model(&settings, "new")
                .and_then(codex_catalog_capabilities_are_text_only),
            Some(false)
        );
        assert!(codex_catalog_capabilities_for_model(&settings, "old").is_none());
        assert!(codex_catalog_capabilities_for_model(&settings, "shared").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn standalone_catalog_preserves_official_summary_fallback() {
        let _home = TestHomeGuard::new();
        let model = "official-summary-fixture";
        seed_codex_models_cache(json!([{
            "slug": model,
            "reasoning_summary_format": "experimental",
            "default_reasoning_summary": "auto"
        }]));
        let settings = json!({"modelCatalog": {"models": [{"model": model}]}});
        let source_models = CatalogModelIndex::new(&settings);
        let specs =
            codex_catalog_model_specs_with_compiled_reasoning(&settings, &source_models, "", None);
        let (catalog, _) = projected_codex_model_catalog(
            &settings,
            &source_models,
            "",
            CodexCatalogToolProfile::NativeResponses,
            &specs,
            &HashSet::new(),
            false,
        )
        .expect("publish standalone picker catalog");
        let row = &catalog["models"][0];
        for (fields, expected) in REASONING_SUMMARY_PICKER_FIELDS
            .into_iter()
            .zip(["experimental", "auto"])
        {
            for field in fields {
                assert_eq!(row[field].as_str(), Some(expected), "{field}");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn deepseek_vendor_catalog_requires_exact_native_responses_transport() {
        let _home = TestHomeGuard::new();
        for (endpoint, profile, vendor_catalog_expected) in [
            (
                "https://api.deepseek.com/v1",
                CodexCatalogToolProfile::NativeResponses,
                true,
            ),
            (
                "https://api.deepseek.com/v1",
                CodexCatalogToolProfile::ProxyChat,
                false,
            ),
            (
                "https://api.deepseek.com.example/v1",
                CodexCatalogToolProfile::NativeResponses,
                false,
            ),
            (
                "https://relay.example/api.deepseek.com/v1",
                CodexCatalogToolProfile::NativeResponses,
                false,
            ),
        ] {
            let config = format!(
                "model_provider = \"deepseek\"\n[model_providers.deepseek]\nbase_url = \"{endpoint}\"\nwire_api = \"responses\"\n"
            );
            assert_eq!(
                codex_official_vendor_catalog_models(&config, profile).is_some(),
                vendor_catalog_expected,
                "{endpoint} {profile:?}"
            );
            if vendor_catalog_expected {
                let settings = json!({"modelCatalog": {"models": [
                    {"model": "deepseek-v4-flash", "reasoning_summary_format": "concise"},
                    {"model": "deepseek-v4-pro"}
                ]}});
                let source_models = CatalogModelIndex::new(&settings);
                let specs = codex_catalog_model_specs_with_compiled_reasoning(
                    &settings,
                    &source_models,
                    &config,
                    None,
                );
                let (catalog, _) = projected_codex_model_catalog(
                    &settings,
                    &source_models,
                    &config,
                    profile,
                    &specs,
                    &HashSet::new(),
                    false,
                )
                .expect("publish native vendor catalog");
                for field in REASONING_SUMMARY_PICKER_FIELDS[0] {
                    assert_eq!(catalog["models"][0][field], "concise");
                    assert_eq!(catalog["models"][1][field], "experimental");
                }
            }
        }
    }

    #[test]
    fn only_known_deepseek_v4_text_models_are_forced_to_text() {
        assert!(codex_catalog_model_name_is_text_only("deepseek-v4-flash"));
        assert!(codex_catalog_model_name_is_text_only("deepseek-v4-pro"));
        // 官方 API 现行别名 slug 走同一精确口径。
        assert!(codex_catalog_model_name_is_text_only("deepseek-flash"));
        assert!(codex_catalog_model_name_is_text_only("deepseek-pro"));
        assert!(!codex_catalog_model_name_is_text_only(
            "deepseek-v4-flash-vision-exp"
        ));
        assert!(!codex_catalog_model_name_is_text_only(
            "deepseek-flash-vision"
        ));
    }

    #[test]
    fn v1_role_helpers_recognize_official_alias_slugs() {
        assert_eq!(
            codex_agent_role_name_for_model("deepseek-flash"),
            "deepseek-flash"
        );
        assert_eq!(
            codex_agent_role_name_for_model("deepseek-pro"),
            "deepseek-pro"
        );
        assert!(codex_agent_description_for_model("deepseek-flash")
            .contains("DeepSeek V4 Flash worker"));
        assert_eq!(
            codex_agent_execution_guidance_for_model("deepseek-flash"),
            Some(DEEPSEEK_WINDOWS_EXECUTION_GUIDANCE)
        );
    }

    #[test]
    fn legacy_agent_effort_pin_comes_from_validated_catalog_capability() {
        let mut sol = review_codex_catalog_spec("gpt-6.1-sol-sublyx");
        sol.reasoning = Some(crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
            schema_version: Some(2),
            support_status: Some(
                crate::proxy::providers::codex_reasoning::ReasoningSupportStatus::ConfirmedSupported,
            ),
            control_kind: Some(
                crate::proxy::providers::codex_reasoning::ReasoningControlKind::Graded,
            ),
            supported: None,
            supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_effort: Some("xhigh".into()),
            disable_allowed: false,
            upstream: crate::proxy::providers::codex_reasoning::CodexModelReasoningUpstream {
                format: "string".into(),
                parameter: "reasoning_effort".into(),
                effort_map: Default::default(),
            },
            output_format: None,
            source: Some("user".into()),
            confidence: None,
            fetched_at: None,
            provider_key: None,
            evidence_scope: None,
            model_revision: None,
            codex_ultra_orchestration: None,
        });
        assert_eq!(
            codex_agent_reasoning_effort_for_spec(&sol),
            Some(SubagentReasoningEffort::XHigh),
            "legacy role pin must preserve the canonical Sol default"
        );

        let role: toml::Value = render_codex_managed_agent_toml("sol-worker", &sol)
            .parse()
            .expect("parse Sol managed role");
        assert_eq!(role["model"].as_str(), Some("gpt-6.1-sol-sublyx"));
        assert_eq!(role["model_reasoning_effort"].as_str(), Some("xhigh"));

        let mut spark = sol.clone();
        spark.model = "codex-spark".into();
        assert_eq!(
            codex_agent_reasoning_effort_for_spec(&spark),
            Some(SubagentReasoningEffort::XHigh),
            "a Spark slug must not override its declared effort with low"
        );
        let mut qwen_declared = sol.clone();
        qwen_declared.model = "qwen3.6".into();
        assert_eq!(
            codex_agent_reasoning_effort_for_spec(&qwen_declared),
            Some(SubagentReasoningEffort::XHigh),
            "provider defaults must not be discarded by a Qwen slug exception"
        );

        let mut unknown = review_codex_catalog_spec("vendor-pro");
        unknown.reasoning = None;
        assert_eq!(codex_agent_reasoning_effort_for_spec(&unknown), None);

        let mut qwen = review_codex_catalog_spec("qwen3.6");
        qwen.reasoning = None;
        assert_eq!(codex_agent_reasoning_effort_for_spec(&qwen), None);

        let mut malformed = review_codex_catalog_spec("gpt-6.1-sol-sublyx");
        malformed.reasoning = Some(crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
            schema_version: Some(2),
            support_status: Some(
                crate::proxy::providers::codex_reasoning::ReasoningSupportStatus::ConfirmedSupported,
            ),
            control_kind: Some(
                crate::proxy::providers::codex_reasoning::ReasoningControlKind::Graded,
            ),
            supported: None,
            supported_efforts: vec!["low".into()],
            default_effort: Some("xhigh".into()),
            disable_allowed: false,
            upstream: crate::proxy::providers::codex_reasoning::CodexModelReasoningUpstream {
                format: "string".into(),
                parameter: "reasoning_effort".into(),
                effort_map: Default::default(),
            },
            output_format: None,
            source: Some("user".into()),
            confidence: None,
            fetched_at: None,
            provider_key: None,
            evidence_scope: None,
            model_revision: None,
            codex_ultra_orchestration: None,
        });
        assert_eq!(
            codex_agent_reasoning_effort_for_spec(&malformed),
            None,
            "invalid defaults must not be pinned into a legacy role"
        );
    }

    #[test]
    fn catalog_profile_draft_uses_flash_preset_for_official_alias() {
        let draft =
            catalog_profile_draft("deepseek-flash", true, None, None).expect("flash alias draft");
        assert_eq!(draft["model"], "deepseek-flash");
        assert_eq!(draft["enabled"], true);
        let strengths = draft["questionnaire"]["taskStrengths"]
            .as_array()
            .expect("taskStrengths");
        assert!(strengths
            .iter()
            .any(|value| value == "long_context_reading"));
    }

    #[test]
    fn catalog_profile_draft_keeps_generic_stub_for_unknown_models() {
        let draft =
            catalog_profile_draft("some-model", false, None, None).expect("unknown model draft");
        assert_eq!(draft["model"], "some-model");
        assert_eq!(draft["enabled"], false);
        assert_eq!(draft["questionnaire"]["preference"], "eligible");
    }

    fn reasoning_inspect_provider() -> Provider {
        Provider::with_id(
            "provider-qwen".into(),
            "Qwen vLLM".into(),
            serde_json::json!({
                "base_url": "https://vllm.example/v1",
                "api_key": "sk-test-secret",
                "modelCatalog": {
                    "models": [{
                        "model": "qwen3.8",
                        "displayName": "Qwen 3.8",
                        "reasoning": {
                            "schemaVersion": 2,
                            "supportStatus": "confirmed_supported",
                            "controlKind": "graded",
                            "supportedEfforts": ["low", "high"],
                            "defaultEffort": "high",
                            "disableAllowed": false,
                            "upstream": {
                                "format": "string",
                                "parameter": "reasoning.effort",
                                "effortMap": {}
                            }
                        }
                    }]
                }
            }),
            None,
        )
    }

    #[test]
    fn reasoning_inspect_response_is_versioned_and_redacted() {
        let response = build_codex_reasoning_inspect(&reasoning_inspect_provider(), "qwen3.8");
        let value = serde_json::to_value(response).expect("serialize inspect response");

        assert_eq!(value["schemaVersion"], 1);
        assert!(value["requestId"].as_str().is_some_and(|id| !id.is_empty()));
        assert!(value["revision"]
            .as_str()
            .is_some_and(|revision| !revision.is_empty()));
        assert_eq!(value["persisted"]["model"]["model"], "qwen3.8");
        assert_eq!(value["resolved"]["source"], "user_config");
        assert_eq!(
            value["codexProjection"]["fingerprint"],
            value["resolved"]["fingerprint"]
        );
        assert_eq!(value["providerProjection"]["platform"], "vllm");
        assert!(!value.to_string().contains("sk-test-secret"));
    }

    #[test]
    fn reasoning_inspect_reports_model_missing_from_catalog() {
        let response =
            build_codex_reasoning_inspect(&reasoning_inspect_provider(), "missing-model");
        let value = serde_json::to_value(response).expect("serialize inspect response");
        assert_eq!(value["resolved"]["source"], "unknown");
        assert!(value["diagnostics"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["code"] == "model_not_in_catalog")
        }));
    }

    #[test]
    fn reasoning_cli_rejects_mutation_commands_before_opening_database() {
        let args = vec!["reasoning".into(), "detect".into()];
        assert_eq!(
            run_reasoning_cli(&args).expect_err("P4 must not execute detect"),
            "read_only_boundary: detect/plan/apply/reset are reserved for P5"
        );
    }

    #[test]
    fn official_reasoning_capability_reads_snake_case_levels() {
        let official = serde_json::json!([{
            "slug": "gpt-5.6-luna",
            "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max"],
            "default_reasoning_level": "medium"
        }]);
        let models = official.as_array().unwrap().clone();
        let capability =
            crate::proxy::providers::codex_reasoning::official_reasoning_capability_for_model(
                "gpt-5.6-luna",
                &models,
            )
            .expect("luna official capability");
        assert_eq!(
            capability.supported_efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(capability.default_effort.as_deref(), Some("medium"));
        assert_eq!(capability.source.as_deref(), Some("official"));
        // 官方档位含 ultra 的模型（sol/terra）将它保存为 Codex 编排能力，
        // 不再伪装为 Provider 原生 effort。
        let sol = serde_json::json!([{
            "slug": "gpt-5.6-sol",
            "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max", "ultra"],
            "default_reasoning_level": "low"
        }]);
        let sol_models = sol.as_array().unwrap().clone();
        let sol_capability =
            crate::proxy::providers::codex_reasoning::official_reasoning_capability_for_model(
                "gpt-5.6-sol",
                &sol_models,
            )
            .expect("sol official capability");
        assert!(!sol_capability
            .supported_efforts
            .contains(&"ultra".to_string()));
        assert!(sol_capability
            .codex_ultra_orchestration
            .as_ref()
            .is_some_and(|ultra| ultra.enabled));
        // 不匹配的 slug 返回 None
        assert!(
            crate::proxy::providers::codex_reasoning::official_reasoning_capability_for_model(
                "gpt-5.6-sol",
                &models
            )
            .is_none()
        );
    }

    #[test]
    fn provider_fallback_model_api_preserves_detection_cached_under_a_public_alias() {
        let settings = json!({
            "base_url": "https://public-alias-evidence.example/v1",
            "modelCatalog": {"models": [{
                "model": "provider-fallback-api-alias-public",
                "upstreamModel": "provider-fallback-api-alias-wire",
                "aliases": ["provider-fallback-api-alias"]
            }]}
        });
        crate::reasoning_capabilities::detection_cache()
            .lock()
            .unwrap()
            .insert(crate::reasoning_capabilities::ProviderCapabilitySnapshot {
                provider_key: "provider-fallback-api-alias-source".into(),
                model: "provider-fallback-api-alias".into(),
                evidence_scope:
                    crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
                        &settings,
                        "provider-fallback-api-alias",
                    ),
                reasoning: Some(crate::reasoning_capabilities::ReasoningCapabilitySnapshot {
                    supported_efforts: vec!["max".into()],
                    default_effort: Some("max".into()),
                    upstream_format: Some("string".into()),
                    upstream_parameter: Some("reasoning_effort".into()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let alias = resolve_codex_model_reasoning_capability_value(
            &settings,
            "provider-fallback-api-alias-source",
            "provider-fallback-api-alias",
        );
        assert_eq!(alias.source, "detection");
        assert_eq!(alias.capability.unwrap().supported_efforts, vec!["max"]);
        assert!(alias.has_detection_candidate);
        assert_eq!(
            alias.detection.unwrap().model,
            "provider-fallback-api-alias"
        );
        // Static catalog projection intentionally does not consume TTL data.
        assert!(codex_catalog_model_specs(&settings, "")[0]
            .reasoning
            .is_none());
    }

    #[test]
    fn model_api_exposes_detection_candidate_for_current_wire_model() {
        let settings = json!({
            "base_url": "https://wire-evidence.example/v1",
            "modelCatalog": {"models": [{
                "model": "wire-evidence-public",
                "upstreamModel": "wire-evidence-upstream"
            }]}
        });
        crate::reasoning_capabilities::detection_cache()
            .lock()
            .unwrap()
            .insert(crate::reasoning_capabilities::ProviderCapabilitySnapshot {
                provider_key: "wire-evidence-provider".into(),
                model: "wire-evidence-upstream".into(),
                evidence_scope:
                    crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
                        &settings,
                        "wire-evidence-upstream",
                    ),
                reasoning: Some(crate::reasoning_capabilities::ReasoningCapabilitySnapshot {
                    supported_efforts: vec!["high".into()],
                    default_effort: Some("high".into()),
                    upstream_format: Some("string".into()),
                    upstream_parameter: Some("reasoning_effort".into()),
                    ..Default::default()
                }),
                ..Default::default()
            });
        let resolution = resolve_codex_model_reasoning_capability_value(
            &settings,
            "wire-evidence-provider",
            "wire-evidence-public",
        );
        assert_eq!(resolution.source, "detection");
        assert!(resolution.has_detection_candidate);
        assert_eq!(
            resolution.detection.unwrap().model,
            "wire-evidence-upstream"
        );
    }

    #[test]
    fn fresh_preset_reasoning_evidence_is_bound_without_blessing_explicit_declarations() {
        let settings = json!({
            "config": "model_provider = \"preset\"\n[model_providers.preset]\nbase_url = \"https://preset-evidence.example/v1/\"\n",
            "modelCatalog": {"models": [
                {"model": "preset-public", "upstreamModel": "preset-wire", "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
                    "supportedEfforts": ["high"], "defaultEffort": "high", "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"},
                    "source": "builtin"
                }},
                {"model": "manual-public", "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_unsupported", "controlKind": "none",
                    "supportedEfforts": [], "disableAllowed": false,
                    "upstream": {"format": "none", "parameter": "none"}, "source": "user"
                }}
            ]}
        });
        let bound = bind_codex_preset_reasoning_evidence(settings.clone());
        let scope = crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
            &settings,
            "preset-public",
        )
        .unwrap();
        assert_eq!(
            bound["modelCatalog"]["models"][0]["reasoning"]["evidenceScope"],
            serde_json::to_value(scope).unwrap()
        );
        assert_eq!(
            bound["modelCatalog"]["models"][1],
            settings["modelCatalog"]["models"][1]
        );
        let resolved = resolve_codex_model_reasoning_capability_value(
            &bound,
            "preset-provider",
            "preset-public",
        );
        assert!(resolved.capability.is_some());
        let mut changed = bound;
        changed["base_url"] = json!("https://different-preset-evidence.example/v1");
        let stale = resolve_codex_model_reasoning_capability_value(
            &changed,
            "preset-provider",
            "preset-public",
        );
        assert!(stale.capability.is_none());
    }

    #[test]
    fn fresh_preset_reasoning_evidence_never_serializes_unsafe_transport() {
        let settings = json!({
            "base_url": "https://redacted:credential@preset-evidence.example/v1?credential=redacted",
            "modelCatalog": {"models": [{"model": "preset-wire", "reasoning": {
                "schemaVersion": 2, "supportStatus": "confirmed_unsupported", "controlKind": "none",
                "supportedEfforts": [], "disableAllowed": false,
                "upstream": {"format": "none", "parameter": "none"}, "source": "builtin",
                "evidenceScope": {"transportFingerprint": "untrusted", "model": "old-wire"}
            }}]}
        });
        let bound = bind_codex_preset_reasoning_evidence(settings);
        let declaration = &bound["modelCatalog"]["models"][0]["reasoning"];
        assert!(declaration.get("evidenceScope").is_none());
        assert!(!declaration.to_string().contains("credential"));
    }

    #[test]
    fn provider_fallback_matches_model_api_static_catalog_and_subagent_capabilities() {
        let settings = json!({
            "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["low", "high"],
                "defaultEffort": "high",
                "disableAllowed": false,
                "upstream": {"format": "string", "parameter": "reasoning_effort"},
                "source": "user"
            },
            "modelCatalog": {"models": [{
                "model": "provider-fallback-api",
                "codexUltra": {"enabled": true, "providerEffort": "high"}
            }]}
        });
        let resolution = resolve_codex_model_reasoning_capability_value(
            &settings,
            "provider-fallback-api-source",
            "provider-fallback-api",
        );
        let specs = codex_catalog_model_specs(&settings, "");
        let subagent = get_codex_subagent_reasoning_capabilities_from_settings(&settings);
        assert_eq!(resolution.source, "provider");
        assert_eq!(specs[0].reasoning, resolution.capability);
        assert_eq!(specs[0].reasoning_fingerprint, resolution.fingerprint);
        assert_eq!(specs[0].reasoning_source, resolution.source);
        assert_eq!(
            serde_json::to_value(&subagent["provider-fallback-api"]).unwrap(),
            serde_json::to_value(&resolution.resolved).unwrap()
        );
        assert!(resolution
            .resolved
            .codex_selectable_efforts
            .contains(&crate::proxy::providers::codex_reasoning::CodexReasoningEffort::Ultra,));
    }

    #[test]
    fn desktop_boolean_reasoning_control_projection_preserves_canonical_no_efforts() {
        for disable_allowed in [true, false] {
            let capability = serde_json::from_value(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "boolean",
                "supportedEfforts": [],
                "disableAllowed": disable_allowed,
                "upstream": {"format": "boolean", "parameter": "reasoning.enabled"},
                "source": "user"
            }))
            .expect("valid Boolean capability");
            let resolved =
                crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                    Some(&capability),
                );
            assert_eq!(resolved.support_kind, ReasoningSupportKind::BooleanOnly);
            let expected = json!({
                "kind": "boolean",
                "disableAllowed": disable_allowed,
                "fingerprint": resolved.fingerprint
            });
            let mut spec = review_codex_catalog_spec("boolean-gateway-model");
            spec.reasoning = Some(capability);
            let template = json!({
                "slug": "stale-template",
                "default_reasoning_level": "high",
                "supported_reasoning_levels": [{"effort": "high"}],
                "ccSwitchReasoningControl": {"kind": "boolean", "fingerprint": "stale"}
            });
            let mut entries = Vec::new();
            for profile in [
                CodexCatalogToolProfile::ProxyChat,
                CodexCatalogToolProfile::NativeResponses,
                CodexCatalogToolProfile::Anthropic,
            ] {
                let catalog = codex_model_catalog_from_specs(
                    std::slice::from_ref(&spec),
                    &template,
                    profile,
                    128_000,
                );
                entries.push(catalog["models"][0].clone());
                let mut inline_config = DocumentMut::new();
                inline_config["models"] =
                    codex_provider_models_toml_array(std::slice::from_ref(&spec), Some(&catalog));
                let inline: toml::Value = toml::from_str(&inline_config.to_string())
                    .expect("parse inline catalog projection");
                entries
                    .push(serde_json::to_value(&inline["models"][0]).expect("inline model JSON"));
            }
            entries.push(codex_vendor_catalog_model_entry(&[template], &spec, 0));
            for entry in entries {
                assert_eq!(entry["ccSwitchReasoningControl"], expected);
                assert!(entry.get("default_reasoning_level").is_none());
                assert!(entry.get("defaultReasoningEffort").is_none());
                assert_eq!(entry["supported_reasoning_levels"], json!([]));
                assert_eq!(entry["supportedReasoningEfforts"], json!([]));
            }
        }
    }

    #[test]
    fn desktop_boolean_reasoning_control_projection_removes_stale_markers() {
        let cases = [
            None,
            Some(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["high"],
                "defaultEffort": "high",
                "disableAllowed": false,
                "upstream": {"format": "string", "parameter": "reasoning_effort"}
            })),
            Some(json!({
                "schemaVersion": 2,
                "supportStatus": "unknown",
                "controlKind": "unknown",
                "supportedEfforts": [],
                "disableAllowed": false,
                "upstream": {"format": "none", "parameter": "none"}
            })),
            Some(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_unsupported",
                "controlKind": "none",
                "supportedEfforts": [],
                "disableAllowed": false,
                "upstream": {"format": "none", "parameter": "none"}
            })),
            Some(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "budget",
                "supportedEfforts": [],
                "disableAllowed": false,
                "upstream": {"format": "budget", "parameter": "reasoning.max_tokens"}
            })),
            Some(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "boolean",
                "supportedEfforts": ["high"],
                "disableAllowed": true,
                "upstream": {"format": "boolean", "parameter": "reasoning.enabled"}
            })),
        ];
        for value in cases {
            let capability = value
                .map(|value| serde_json::from_value(value).expect("deserializable capability"));
            let template = json!({
                "slug": "previous-boolean-model",
                "ccSwitchReasoningControl": {
                    "kind": "boolean", "disableAllowed": true, "fingerprint": "stale"
                }
            });
            let mut spec = review_codex_catalog_spec("not-a-current-boolean-model");
            spec.reasoning = capability;
            for profile in [
                CodexCatalogToolProfile::ProxyChat,
                CodexCatalogToolProfile::NativeResponses,
                CodexCatalogToolProfile::Anthropic,
            ] {
                let catalog = codex_model_catalog_from_specs(
                    std::slice::from_ref(&spec),
                    &template,
                    profile,
                    128_000,
                );
                assert!(catalog["models"][0]
                    .get("ccSwitchReasoningControl")
                    .is_none());
                let mut inline_config = DocumentMut::new();
                inline_config["models"] =
                    codex_provider_models_toml_array(std::slice::from_ref(&spec), Some(&catalog));
                let inline: toml::Value = toml::from_str(&inline_config.to_string())
                    .expect("parse inline catalog projection");
                assert!(inline["models"][0]
                    .get("ccSwitchReasoningControl")
                    .is_none());
            }
            let vendor_entry = codex_vendor_catalog_model_entry(&[template], &spec, 0);
            assert!(vendor_entry.get("ccSwitchReasoningControl").is_none());
        }
    }

    #[test]
    fn desktop_boolean_reasoning_control_ignores_official_cache_markers() {
        let mut spec = review_codex_catalog_spec("cached-control-model");
        let official = json!([{
            "slug": spec.model,
            "ccSwitchReasoningControl": {
                "kind": "boolean", "disableAllowed": true, "fingerprint": "stale"
            },
            "model_specialty": "official picker hint"
        }]);
        let boolean = serde_json::from_value(json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "boolean",
            "supportedEfforts": [],
            "disableAllowed": false,
            "upstream": {"format": "boolean", "parameter": "reasoning.enabled"},
            "source": "user"
        }))
        .expect("valid Boolean capability");
        for (reasoning, authoritative) in [(None, false), (None, true), (Some(boolean), true)] {
            spec.reasoning = reasoning;
            let specs = std::slice::from_ref(&spec);
            let generated = codex_model_catalog_from_specs(
                specs,
                &json!({}),
                CodexCatalogToolProfile::NativeResponses,
                128_000,
            );
            let expected = generated["models"][0].get("ccSwitchReasoningControl");
            assert_eq!(expected.is_some(), spec.reasoning.is_some());
            let compiled = CompiledReasoning::new();
            let authority = codex_catalog_reasoning_authoritative_ids(
                specs,
                authoritative.then_some(&compiled),
            );
            let merged = merge_codex_models_with_reasoning_authority(
                official.as_array().unwrap(),
                generated["models"].as_array().unwrap(),
                &authority,
                false,
            );
            assert_eq!(merged[0].get("ccSwitchReasoningControl"), expected);
            assert_eq!(merged[0]["model_specialty"], "official picker hint");

            let mut config = DocumentMut::new();
            config["models"] =
                codex_provider_models_toml_array(specs, Some(&json!({"models": merged})));
            let inline: toml::Value = toml::from_str(&config.to_string()).unwrap();
            let inline_model = serde_json::to_value(&inline["models"][0]).unwrap();
            assert_eq!(inline_model.get("ccSwitchReasoningControl"), expected);
        }
    }

    #[test]
    fn desktop_boolean_reasoning_control_projection_omits_malformed_inline_markers() {
        let spec = review_codex_catalog_spec("inline-control-model");
        for marker in [
            Value::Null,
            json!("boolean"),
            json!({}),
            json!({"kind": "graded", "disableAllowed": true, "fingerprint": "other"}),
            json!({"kind": "boolean", "disableAllowed": "false", "fingerprint": "invalid"}),
            json!({"kind": "boolean", "disableAllowed": true, "fingerprint": " "}),
            json!({"kind": "boolean", "disableAllowed": true}),
        ] {
            let catalog = json!({"models": [{
                "slug": spec.model,
                "ccSwitchReasoningControl": marker
            }]});
            let mut config = DocumentMut::new();
            config["models"] =
                codex_provider_models_toml_array(std::slice::from_ref(&spec), Some(&catalog));
            let inline: toml::Value =
                toml::from_str(&config.to_string()).expect("parse inline catalog projection");
            assert!(inline["models"][0]
                .get("ccSwitchReasoningControl")
                .is_none());
        }
    }

    #[test]
    fn ultra_orchestration_projects_ultra_into_codex_catalog_levels() {
        let mut entry = serde_json::Map::new();
        let capability = serde_json::from_value(json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high"],
            "defaultEffort": "high",
            "disableAllowed": false,
            "upstream": {
                "format": "string",
                "parameter": "reasoning_effort",
                "effortMap": {"low": "low", "high": "high", "max": "high"}
            },
            "codexUltraOrchestration": {"enabled": true},
            "source": "user"
        }))
        .expect("valid third-party Ultra capability");

        apply_codex_model_reasoning_capability(&mut entry, Some(&capability));

        let efforts = entry["supported_reasoning_levels"]
            .as_array()
            .expect("projected levels")
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(efforts, vec!["low", "high", "ultra"]);
    }

    #[test]
    fn subagent_v1_hides_ultra_because_it_cannot_enable_proactive_delegation() {
        let official = [
            json!({
                "slug": "with-max",
                "default_reasoning_level": " ultra ",
                "default_reasoning_effort": " ultra ",
                "defaultReasoningEffort": "ultra",
                "defaultReasoningLevel": "ultra",
                "supported_reasoning_levels": [{"effort": "max"}, {"effort": "ultra"}],
                "supported_reasoning_efforts": [{"reasoning_effort": "max"}, {"reasoning_effort": "ultra"}],
                "supportedReasoningEfforts": [{"reasoningEffort": "max"}, {"reasoningEffort": "ultra"}],
                "supportedReasoningLevels": [{"effort": "ultra"}]
            }),
            json!({
                "slug": "ultra-only",
                "default_reasoning_effort": " ultra ",
                "supported_reasoning_levels": [{"effort": " ultra "}]
            }),
        ];
        let mut catalog = json!({
            "ccSwitchModelProvider": "codex_model_router_v2",
            "models": official.clone()
        });
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v1",
                "routes": [{
                    "match": {"models": ["third-party-model"]},
                    "upstream": {"auth": {"source": "provider_config"}}
                }]
            }
        });

        apply_codex_multi_agent_transport_policy(&mut catalog, &settings);

        for (field, entry_field) in CODEX_PICKER_REASONING_LEVEL_FIELDS
            .into_iter()
            .zip(CODEX_PICKER_REASONING_ENTRY_FIELDS)
        {
            let values = catalog["models"][0][field]
                .as_array()
                .expect("levels")
                .iter()
                .map(|value| value[entry_field].as_str().expect("effort"))
                .collect::<Vec<_>>();
            assert_eq!(values, vec!["max"], "field {field}");
        }
        for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS {
            assert_eq!(
                catalog["models"][0][field].as_str(),
                Some("max"),
                "V1 default must remain selectable after hiding Ultra: {field}"
            );
            assert!(catalog["models"][1].get(field).is_none(), "{field}");
        }
        assert_eq!(
            catalog["models"][1]["supported_reasoning_levels"],
            json!([])
        );
        assert_eq!(catalog["models"][1]["supportedReasoningEfforts"], json!([]));

        let cache = projected_codex_models_cache_entries(&catalog, &official, &HashSet::new())
            .expect("cache models");
        for (index, cached) in cache.iter().enumerate() {
            for field in CODEX_PICKER_REASONING_LEVEL_FIELDS
                .into_iter()
                .chain(CODEX_PICKER_DEFAULT_REASONING_FIELDS)
            {
                assert_eq!(
                    cached.get(field),
                    catalog["models"][index].get(field),
                    "{field}"
                );
            }
        }
    }

    #[test]
    fn official_reasoning_capability_accepts_object_levels_from_backup() {
        // 官方 backup 文件（models_cache.cc-switch-backup.json）里
        // supported_reasoning_levels 是对象数组 {effort, description}，必须兼容。
        let official = serde_json::json!([{
            "slug": "gpt-5.6-luna",
            "supported_reasoning_levels": [
                {"effort": "low", "description": "Fast"},
                {"effort": "medium", "description": "Balanced"},
                {"effort": "high", "description": "Deep"},
                {"effort": "xhigh", "description": "Extra deep"},
                {"effort": "max", "description": "Maximum"}
            ],
            "default_reasoning_level": "medium"
        }]);
        let models = official.as_array().unwrap().clone();
        let capability =
            crate::proxy::providers::codex_reasoning::official_reasoning_capability_for_model(
                "gpt-5.6-luna",
                &models,
            )
            .expect("object levels must resolve");
        assert_eq!(
            capability.supported_efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(capability.default_effort.as_deref(), Some("medium"));
    }

    fn codex_subagent_profile_status_json(
        settings: &Value,
        provider_context: Option<&ProviderClassificationContext>,
    ) -> Result<Value, AppError> {
        let statuses =
            get_codex_subagent_profile_statuses_with_context(settings.clone(), provider_context)?;
        serde_json::to_value(statuses).map_err(|error| AppError::Config(error.to_string()))
    }

    fn codex_subagent_profile_status_settings(
        version: &str,
        profiles: Value,
        models: Value,
        routes: Value,
    ) -> Value {
        json!({
            "modelCatalog": { "models": models },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": version,
                "subagentV2": {
                    "schemaVersion": 2,
                    "selectionPolicy": "balanced",
                    "profiles": profiles
                },
                "routes": routes
            }
        })
    }

    fn codex_subagent_profile_status_profile(model: &str, enabled: bool) -> Value {
        json!({
            "model": model,
            "enabled": enabled,
            "questionnaire": {
                "taskStrengths": ["repository_exploration"],
                "optimization": "speed",
                "writeScope": "read_only",
                "preference": "eligible"
            },
            "reasoning": { "policy": "delegated" }
        })
    }

    #[test]
    fn codex_subagent_v2_save_rejects_unknown_reasoning_for_enabled_routable_profile() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({ "private-model": codex_subagent_profile_status_profile("private-model", true) }),
            json!([{ "model": "private-model", "contextWindow": 128000 }]),
            json!([{
                "id": "private-route",
                "match": { "models": ["private-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );

        let error = validate_codex_subagent_v2_candidate(&settings, None, true)
            .expect_err("unknown reasoning capability must block provider save");
        assert!(error
            .to_string()
            .contains("unknown_reasoning_capability_requires_declaration"));
    }

    #[test]
    fn codex_subagent_v2_save_lists_every_undeclared_reasoning_model() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "zeta-model": codex_subagent_profile_status_profile("zeta-model", true),
                "alpha-model": codex_subagent_profile_status_profile("alpha-model", true),
            }),
            json!([
                { "model": "zeta-model", "contextWindow": 128000 },
                { "model": "alpha-model", "contextWindow": 128000 }
            ]),
            json!([
                {
                    "id": "zeta-route",
                    "match": { "models": ["zeta-model"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                },
                {
                    "id": "alpha-route",
                    "match": { "models": ["alpha-model"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }
            ]),
        );

        let error = validate_codex_subagent_v2_candidate(&settings, None, true)
            .expect_err("every undeclared reasoning model must block provider save");
        let message = error.to_string();
        assert!(
            message.contains(
                "(unknown_reasoning_capability_requires_declaration): alpha-model, zeta-model"
            ),
            "{message}"
        );
    }

    #[test]
    fn codex_subagent_profile_default_prefers_high_without_inventing_other_efforts() {
        let declaration = serde_json::from_value(json!({
            "supported": true, "supportedEfforts": ["high", "xhigh"],
            "defaultEffort": "high", "disableAllowed": false,
            "upstream": {"format": "string", "parameter": "reasoning_effort",
                "effortMap": {"high": "high", "xhigh": "xhigh"}}
        }))
        .unwrap();
        let capability =
            crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(Some(
                &declaration,
            ));
        let draft = catalog_profile_draft("test-model", false, None, Some(&capability)).unwrap();
        assert_eq!(
            draft["reasoning"],
            json!({"policy": "fixed", "effort": "high"})
        );
    }

    #[test]
    fn codex_subagent_reasoning_override_uses_canonical_effort_vocabulary() {
        for effort in [
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ] {
            let settings = json!({"codexRouting": {"subagentReasoningEffort": effort}});
            assert_eq!(
                codex_subagent_reasoning_effort_override(&settings).map(|effort| effort.as_str()),
                Some(effort),
                "canonical effort must not be silently discarded"
            );
        }
        for effort in [
            json!("profile"),
            json!("HIGH"),
            json!("extra-high"),
            json!("invalid"),
            Value::Null,
            json!(true),
            json!(7),
            json!({"effort": "max"}),
            json!(["max"]),
        ] {
            let settings = json!({"codexRouting": {"subagentReasoningEffort": effort}});
            assert_eq!(codex_subagent_reasoning_effort_override(&settings), None);
        }
        assert_eq!(
            codex_subagent_reasoning_effort_override(&json!({"codexRouting": {}}))
                .map(|effort| effort.as_str()),
            Some("high"),
            "an active routing plan without an override defaults to High",
        );
        assert_eq!(
            codex_subagent_reasoning_effort_override(&json!({})),
            None,
            "non-router settings must not inherit the Sub-Agent default",
        );
    }

    #[test]
    fn codex_subagent_v2_save_does_not_block_unknown_reasoning_for_disabled_or_unroutable_profile()
    {
        let disabled = codex_subagent_profile_status_settings(
            "v2",
            json!({ "private-model": codex_subagent_profile_status_profile("private-model", false) }),
            json!([{ "model": "private-model", "contextWindow": 128000 }]),
            json!([{
                "id": "private-route",
                "match": { "models": ["private-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        validate_codex_subagent_v2_candidate(&disabled, None, true)
            .expect("disabled profiles do not generate roles");

        let unroutable = codex_subagent_profile_status_settings(
            "v2",
            json!({ "private-model": codex_subagent_profile_status_profile("private-model", true) }),
            json!([{ "model": "private-model", "contextWindow": 128000 }]),
            json!([{
                "id": "private-route",
                "enabled": false,
                "match": { "models": ["private-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        validate_codex_subagent_v2_candidate(&unroutable, None, true)
            .expect("unroutable profiles do not generate roles");
    }

    fn review_codex_catalog_spec(model: &str) -> CodexCatalogModelSpec {
        CodexCatalogModelSpec {
            model: model.to_string(),
            upstream_model: None,
            display_name: model.to_string(),
            context_window: 128_000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }
    }

    fn deepseek_reasoning_capability(
    ) -> crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
        crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
            schema_version: None,
            support_status: None,
            control_kind: None,
            supported: Some(true),
            supported_efforts: vec!["low".into(), "high".into(), "max".into()],
            default_effort: Some("high".into()),
            disable_allowed: true,
            upstream: crate::proxy::providers::codex_reasoning::CodexModelReasoningUpstream {
                format: "string".into(),
                parameter: "reasoning_effort".into(),
                effort_map: [
                    ("low".into(), "low".into()),
                    ("medium".into(), "high".into()),
                    ("high".into(), "high".into()),
                    ("xhigh".into(), "high".into()),
                    ("max".into(), "max".into()),
                ]
                .into_iter()
                .collect(),
            },
            output_format: Some("reasoning_content".into()),
            source: Some("builtin".into()),
            confidence: None,
            fetched_at: None,
            provider_key: None,
            model_revision: None,
            evidence_scope: None,
            codex_ultra_orchestration: None,
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_reasoning_override_is_reversible_across_roles_preview_and_status() {
        let _home = TestHomeGuard::new();
        let model = "deepseek-v4-flash";
        let mut profile = codex_subagent_profile_status_profile(model, true);
        profile["reasoning"] = json!({"policy": "fixed", "effort": "max"});
        let mut settings = codex_subagent_profile_status_settings(
            "v2",
            json!({model: profile.clone()}),
            json!([{"model": model, "reasoning": deepseek_reasoning_capability()}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        let original_profiles = settings["codexRouting"]["subagentV2"]["profiles"].clone();
        let original_catalog = settings["modelCatalog"].clone();
        let specs = codex_catalog_model_specs(&settings, "");
        for (selection, expected) in [
            (Some("high"), SubagentReasoningEffort::High),
            (Some("max"), SubagentReasoningEffort::Max),
            (Some("profile"), SubagentReasoningEffort::Max),
            (None, SubagentReasoningEffort::High),
        ] {
            if let Some(selection) = selection {
                settings["codexRouting"]["subagentReasoningEffort"] = json!(selection);
            } else {
                settings["codexRouting"]
                    .as_object_mut()
                    .unwrap()
                    .remove("subagentReasoningEffort");
            }
            let compiled = compile_configured_codex_subagent_roles(
                &settings,
                &specs,
                CodexSubagentVersion::V2,
                None,
            )
            .unwrap()
            .unwrap();
            let role = &compiled.output.generated_roles[0];
            assert_eq!(role.effort, Some(expected), "selection {selection:?}");
            let role_name = role.effective_role_name.clone();
            let (statuses, _) = configured_codex_subagent_profile_statuses(
                &settings,
                compiled,
                &get_codex_agents_dir(),
            )
            .unwrap();
            assert_eq!(statuses[0].model_reasoning_effort, Some(expected));
            assert_eq!(
                statuses[0].reasoning_policy,
                Some(SubagentReasoningRuntimePolicy::Fixed)
            );
            let preview = preview_codex_subagent_profile_with_context(
                settings.clone(),
                model.to_string(),
                serde_json::from_value(profile.clone()).unwrap(),
                None,
            )
            .unwrap();
            assert_eq!(preview.model_reasoning_effort, Some(expected));
            sync_codex_managed_agent_files_with_settings(
                &specs,
                CodexSubagentVersion::V2,
                &settings,
                None,
            )
            .unwrap();
            let role_text =
                fs::read_to_string(get_codex_agents_dir().join(format!("{role_name}.toml")))
                    .unwrap();
            let role_document: toml::Value = role_text.parse().unwrap();
            assert_eq!(
                role_document["model_reasoning_effort"].as_str(),
                Some(expected.as_str())
            );
            let projected = project_codex_subagent_v2_parent_instructions(
                &settings, "model_reasoning_effort = \"max\"\ndeveloper_instructions = \"Keep user guidance.\"\n",
                &specs, CodexSubagentVersion::V2, None,
            ).unwrap();
            let projected: toml::Value = projected.parse().unwrap();
            assert_eq!(projected["model_reasoning_effort"].as_str(), Some("max"));
            assert!(projected["developer_instructions"]
                .as_str()
                .unwrap()
                .contains("Keep user guidance."));
            assert_eq!(
                settings["codexRouting"]["subagentV2"]["profiles"],
                original_profiles
            );
            assert_eq!(settings["modelCatalog"], original_catalog);
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_reasoning_override_covers_legacy_roles_and_preserves_unknown_capability() {
        let _home = TestHomeGuard::new();
        let mut settings = json!({
            "modelCatalog": {"models": [
                {"model": "deepseek-v4-flash", "reasoning": deepseek_reasoning_capability()},
                {"model": "unknown-worker"}
            ]},
            "codexRouting": {"enabled": true, "subagentReasoningEffort": "max", "routes": [
                {"match": {"models": ["deepseek-v4-flash", "unknown-worker"]}, "upstream": {"auth": {"source": "provider_config"}}}
            ]}
        });
        let specs = codex_catalog_model_specs(&settings, "");
        for (selection, expected) in [("max", "max"), ("high", "high"), ("profile", "high")] {
            settings["codexRouting"]["subagentReasoningEffort"] = json!(selection);
            sync_codex_managed_agent_files_with_settings(
                &specs,
                CodexSubagentVersion::V2,
                &settings,
                None,
            )
            .unwrap();
            let (statuses, warnings) =
                legacy_codex_subagent_profile_statuses(&settings, &specs, None).unwrap();
            let flash = statuses
                .iter()
                .find(|status| status.model.as_deref() == Some("deepseek-v4-flash"))
                .unwrap();
            assert_eq!(
                flash.model_reasoning_effort.map(|effort| effort.as_str()),
                Some(expected)
            );
            let flash_document: toml::Value =
                fs::read_to_string(flash.role_file_path.as_ref().unwrap())
                    .unwrap()
                    .parse()
                    .unwrap();
            assert_eq!(
                flash_document["model_reasoning_effort"].as_str(),
                Some(expected)
            );
            let unknown = statuses
                .iter()
                .find(|status| status.model.as_deref() == Some("unknown-worker"))
                .unwrap();
            assert_eq!(unknown.model_reasoning_effort, None);
            assert_eq!(
                warnings
                    .iter()
                    .any(|warning| warning.contains("subagent_reasoning_override_unsupported")),
                selection != "profile"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_reasoning_override_preserves_unsupported_profile_policy_and_reports_why() {
        let _home = TestHomeGuard::new();
        let model = "bounded-worker";
        let mut profile = codex_subagent_profile_status_profile(model, true);
        profile["reasoning"] = json!({"policy": "fixed", "effort": "low"});
        let capability = json!({
            "schemaVersion": 2, "supportStatus": "confirmed_supported",
            "controlKind": "graded", "supportedEfforts": ["low", "high"],
            "defaultEffort": "high", "disableAllowed": false,
            "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort"},
            "source": "user"
        });
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({model: profile}),
            json!([{"model": model, "reasoning": capability}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        let mut settings = settings;
        settings["codexRouting"]["subagentReasoningEffort"] = json!("max");
        let specs = codex_catalog_model_specs(&settings, "");
        let compiled = compile_configured_codex_subagent_roles(
            &settings,
            &specs,
            CodexSubagentVersion::V2,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            compiled.output.generated_roles[0].effort,
            Some(SubagentReasoningEffort::Low)
        );
        assert!(compiled.output.generated_roles[0]
            .warnings
            .iter()
            .any(|warning| warning.contains("subagent_reasoning_override_unsupported")));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_reasoning_override_guides_builtin_roles_in_v1_and_v2_without_profiles() {
        let _home = TestHomeGuard::new();
        for version in [CodexSubagentVersion::V1, CodexSubagentVersion::V2] {
            let mut settings =
                json!({"codexRouting": {"enabled": true, "subagentReasoningEffort": "high"}});
            let projected = project_codex_subagent_v2_parent_instructions(
                &settings,
                "model_reasoning_effort = \"max\"\n",
                &[],
                version,
                None,
            )
            .unwrap();
            let projected: toml::Value = projected.parse().unwrap();
            assert_eq!(projected["model_reasoning_effort"].as_str(), Some("max"));
            let instructions = projected["developer_instructions"].as_str().unwrap();
            assert!(instructions.contains("Sub-Agent reasoning override is `high`"));
            assert!(instructions
                .contains("Use the configured child effort independently of the parent effort."));
            assert!(!instructions.contains("request native Max"));
            settings["codexRouting"]["subagentReasoningEffort"] = json!("profile");
            let restored = project_codex_subagent_v2_parent_instructions(
                &settings,
                &toml::to_string(&projected).unwrap(),
                &[],
                version,
                None,
            )
            .unwrap();
            let restored: toml::Value = restored.parse().unwrap();
            let instructions = restored["developer_instructions"].as_str().unwrap();
            assert!(!instructions.contains("Sub-Agent reasoning override is"));
            assert!(instructions.contains("Shared authority boundary:"));
            assert_eq!(restored["model_reasoning_effort"].as_str(), Some("max"));
        }
    }

    #[test]
    fn codex_subagent_reasoning_capabilities_are_exact_and_credential_free() {
        let settings = json!({
            "modelCatalog": {
                "models": [{
                    "model": "deepseek-v4-pro",
                    "reasoning": serde_json::to_value(deepseek_reasoning_capability())
                        .expect("serialize maintained capability")
                }]
            },
            "apiKey": "MUST_NOT_LEAK",
            "codexRouting": {
                "routes": [{
                    "match": { "models": ["deepseek-v4-pro"] },
                    "upstream": {
                        "auth": {
                            "source": "provider_config",
                            "apiKey": "ROUTE_SECRET_MUST_NOT_LEAK"
                        }
                    }
                }]
            }
        });

        let value = serde_json::to_value(get_codex_subagent_reasoning_capabilities_from_settings(
            &settings,
        ))
        .expect("serialize capability response");
        assert_eq!(
            value,
            json!({
                "deepseek-v4-pro": {
                    "supportKind": "effort_levels",
                    "source": "builtin",
                    "confidence": "confirmed",
                    "codexSelectableEfforts": ["low", "high", "max"],
                    "providerAcceptedEfforts": ["low", "high", "max"],
                    "providerDefaultEffort": "high",
                    "disableAllowed": true,
                    "effortMap": {
                        "minimal": "low",
                        "low": "low",
                        "medium": "high",
                        "high": "high",
                        "xhigh": "high",
                        "max": "max",
                        "ultra": "max"
                    },
                    "fingerprint": "8d5aeff0f2c9743effd90da1cc89b10ec0335e2e2766e8161a9bf0325360abf9"
                }
            })
        );
        let serialized = value.to_string();
        assert!(!serialized.contains("MUST_NOT_LEAK"));
        assert!(!serialized.contains("apiKey"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_preview_command_uses_exact_safe_camel_case_contract() {
        let _guard = TestHomeGuard::new();
        let preview = preview_codex_subagent_profile_with_context(
            json!({
                "modelCatalog": { "models": [{ "model": "DeepSeek-V4-Flash", "contextWindow": 1000000 }] },
                "codexRouting": {
                    "subagentV2": {
                        "schemaVersion": 2,
                        "selectionPolicy": "balanced",
                        "profiles": {}
                    },
                    "routes": [{
                        "match": { "models": ["DeepSeek-V4-Flash"] },
                        "upstream": { "auth": { "source": "provider_config", "apiKey": "MUST_NOT_LEAK" } }
                    }]
                }
            }),
            "DeepSeek-V4-Flash".to_string(),
            serde_json::from_value(json!({
                "model": "DeepSeek-V4-Flash",
                "enabled": true,
                "questionnaire": {
                    "taskStrengths": ["repository_exploration"],
                    "optimization": "speed",
                    "writeScope": "read_only",
                    "preference": "eligible"
                },
                "reasoning": { "policy": "delegated" }
            }))
            .expect("typed preview profile"),
            None,
        )
        .expect("preview configured profile");
        let value = serde_json::to_value(preview).expect("serialize preview");
        let object = value.as_object().expect("preview object");
        assert_eq!(
            object
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            [
                "providerKind",
                "requestedRoleName",
                "effectiveRoleName",
                "editableDescription",
                "description",
                "editableDeveloperInstructions",
                "developerInstructions",
                "nicknameCandidates",
                "model",
                "modelProvider",
                "reasoningPolicy",
                "reasoningCapability",
                "modelContextWindow",
                "modelReasoningEffort",
                "tomlPreview",
                "warnings"
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(value["providerKind"], "third_party");
        assert_eq!(
            value["modelProvider"],
            CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID
        );
        assert_eq!(value["modelContextWindow"], 1_000_000);
        assert_eq!(value["reasoningPolicy"], "delegated");
        assert_eq!(
            value["modelReasoningEffort"], "high",
            "an unconfigured active plan uses the canonical High default"
        );
        assert_eq!(
            value["reasoningCapability"],
            json!({
                "supportKind": "effort_levels",
                "source": "builtin",
                "confidence": "confirmed",
                "codexSelectableEfforts": ["low", "high", "max"],
                "providerAcceptedEfforts": ["low", "high", "max"],
                "providerDefaultEffort": "high",
                "disableAllowed": true,
                "effortMap": {
                    "minimal": "low",
                    "low": "low",
                    "medium": "high",
                    "high": "high",
                    "xhigh": "high",
                    "max": "max",
                    "ultra": "max"
                },
                "fingerprint": "8d5aeff0f2c9743effd90da1cc89b10ec0335e2e2766e8161a9bf0325360abf9"
            })
        );
        let serialized = serde_json::to_string(&value).expect("serialize safe preview");
        assert!(!serialized.contains("MUST_NOT_LEAK"));
        assert!(!serialized.contains("apiKey"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_preview_compiles_the_full_draft_for_duplicate_requested_roles() {
        let _guard = TestHomeGuard::new();
        let shared_questionnaire = json!({
            "taskStrengths": ["repository_exploration"],
            "optimization": "speed",
            "writeScope": "read_only",
            "preference": "eligible"
        });
        let first = json!({
            "model": "model-a",
            "enabled": true,
            "questionnaire": shared_questionnaire.clone(),
            "reasoning": { "policy": "delegated" },
            "overrides": { "roleName": "shared-review" }
        });
        let second = json!({
            "model": "model-b",
            "enabled": true,
            "questionnaire": shared_questionnaire,
            "reasoning": { "policy": "delegated" },
            "overrides": { "roleName": "shared-review" }
        });
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({ "model-a": first, "model-b": second.clone() }),
            json!([
                { "model": "model-a", "contextWindow": 128000 },
                { "model": "model-b", "contextWindow": 256000 }
            ]),
            json!([{
                "id": "shared-route",
                "match": { "models": ["model-a", "model-b"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let specs = vec![
            CodexCatalogModelSpec {
                model: "model-a".to_string(),
                upstream_model: None,
                display_name: "Model A".to_string(),
                context_window: 128_000,
                text_only: true,
                is_default: false,
                supports_parallel_tool_calls: None,
                input_modalities: None,
                base_instructions: None,
                reasoning: None,
                reasoning_fingerprint: String::new(),
                reasoning_source: "unknown".to_string(),
                sort_index: None,
            },
            CodexCatalogModelSpec {
                model: "model-b".to_string(),
                upstream_model: None,
                display_name: "Model B".to_string(),
                context_window: 256_000,
                text_only: true,
                is_default: false,
                supports_parallel_tool_calls: None,
                input_modalities: None,
                base_instructions: None,
                reasoning: None,
                reasoning_fingerprint: String::new(),
                reasoning_source: "unknown".to_string(),
                sort_index: None,
            },
        ];
        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("materialize the full settings draft to real managed files");
        let materialized_for_model_b = std::fs::read_dir(get_codex_agents_dir())
            .expect("enumerate generated managed role files")
            .filter_map(|entry| {
                let path = entry.expect("read generated role directory entry").path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("toml") {
                    return None;
                }
                let rendered =
                    std::fs::read_to_string(&path).expect("read a generated managed role file");
                let parsed: toml::Value =
                    toml::from_str(&rendered).expect("parse a generated role TOML");
                (parsed["model"].as_str() == Some("model-b")).then_some((path, parsed))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            materialized_for_model_b.len(),
            1,
            "real sync must materialize exactly one managed TOML for model-b"
        );
        let (materialized_path, materialized) = &materialized_for_model_b[0];
        let materialized_name = materialized["name"].as_str().expect("generated role name");
        assert_eq!(
            materialized_path.file_stem().and_then(|stem| stem.to_str()),
            Some(materialized_name),
            "the generated filename and TOML name must identify the same effective role"
        );

        let preview = preview_codex_subagent_profile_with_context(
            settings,
            "model-b".to_string(),
            serde_json::from_value(second).expect("typed second profile"),
            None,
        )
        .expect("preview the second model from the full draft");
        let preview = serde_json::to_value(preview).expect("serialize preview");

        assert_eq!(
            preview["requestedRoleName"], "shared-review",
            "preview must retain the requested role from the materialized profile"
        );
        assert_eq!(
            preview["effectiveRoleName"], materialized_name,
            "preview must match the effective role in the actual generated TOML"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_preview_preserves_selected_non_last_profile_allocation_order() {
        let _guard = TestHomeGuard::new();
        let shared_questionnaire = json!({
            "taskStrengths": ["repository_exploration"],
            "optimization": "speed",
            "writeScope": "read_only",
            "preference": "eligible"
        });
        let selected_first = json!({
            "model": "model-a",
            "enabled": true,
            "questionnaire": shared_questionnaire.clone(),
            "reasoning": { "policy": "delegated" },
            "overrides": { "roleName": "shared-review" }
        });
        let later_peer = json!({
            "model": "model-b",
            "enabled": true,
            "questionnaire": shared_questionnaire,
            "reasoning": { "policy": "delegated" },
            "overrides": { "roleName": "shared-review" }
        });
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({ "model-a": selected_first.clone(), "model-b": later_peer }),
            json!([
                { "model": "model-a", "contextWindow": 128000 },
                { "model": "model-b", "contextWindow": 256000 }
            ]),
            json!([{
                "id": "shared-route",
                "match": { "models": ["model-a", "model-b"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let specs = vec![
            review_codex_catalog_spec("model-a"),
            review_codex_catalog_spec("model-b"),
        ];
        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("materialize original profile order");
        let materialized_name = std::fs::read_dir(get_codex_agents_dir())
            .expect("enumerate materialized roles")
            .filter_map(|entry| {
                let path = entry.expect("role entry").path();
                let rendered = std::fs::read_to_string(path).ok()?;
                let parsed: toml::Value = toml::from_str(&rendered).ok()?;
                (parsed["model"].as_str() == Some("model-a"))
                    .then(|| parsed["name"].as_str().map(ToString::to_string))
                    .flatten()
            })
            .next()
            .expect("materialized selected model-a role");
        assert_eq!(materialized_name, "shared-review");

        let preview = preview_codex_subagent_profile_with_context(
            settings,
            "model-a".to_string(),
            serde_json::from_value(selected_first).expect("typed selected profile"),
            None,
        )
        .expect("preview selected non-last profile");

        assert_eq!(
            preview.effective_role_name, materialized_name,
            "replacing a selected non-last profile must not move it behind a later collision peer"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_preview_keeps_canonical_alias_collision_fail_closed_and_redacted() {
        let _guard = TestHomeGuard::new();
        let raw_alias_sentinel = "RAW_CANONICAL_ALIAS_SECRET_SENTINEL";
        let canonical_model = "collision-model";
        let selected = codex_subagent_profile_status_profile(canonical_model, true);
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                (canonical_model): selected.clone(),
                (raw_alias_sentinel): codex_subagent_profile_status_profile(canonical_model, true)
            }),
            json!([{ "model": canonical_model, "contextWindow": 128000 }]),
            json!([{
                "id": "collision-route",
                "enabled": true,
                "match": { "models": [canonical_model] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );

        let statuses = codex_subagent_profile_status_json(&settings, None)
            .expect("status must safely preserve the complete malformed draft");
        assert_eq!(
            statuses["profiles"]
                .as_array()
                .expect("status profiles")
                .iter()
                .filter(|status| status["status"] == "collision")
                .count(),
            2,
            "status must keep both canonical identities fail closed"
        );
        assert!(!statuses.to_string().contains(raw_alias_sentinel));

        sync_codex_managed_agent_files_with_settings(
            &[review_codex_catalog_spec(canonical_model)],
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("materialization must handle the collision as controlled non-generation");
        assert_eq!(
            std::fs::read_dir(get_codex_agents_dir())
                .expect("enumerate managed role directory")
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry.path().extension().and_then(|value| value.to_str()) == Some("toml")
                })
                .count(),
            0,
            "materialization must not generate either colliding role"
        );

        let error = preview_codex_subagent_profile_with_context(
            settings,
            canonical_model.to_string(),
            serde_json::from_value(selected).expect("typed selected canonical profile"),
            None,
        )
        .expect_err("preview must not erase the alias sibling and return TOML");
        assert!(
            error.contains("did not produce a preview role"),
            "preview must report controlled collision non-generation"
        );
        assert!(
            !error.contains(raw_alias_sentinel),
            "preview errors must not expose the raw alias"
        );
    }

    #[test]
    fn codex_subagent_v2_backend_initialization_and_catalog_sync_own_canonical_drafts() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([
                { "model": "deepseek-v4-flash", "contextWindow": 1000000 },
                { "model": "deepseek-v4-pro", "contextWindow": 1000000 },
                { "model": "qwen3.6", "contextWindow": 262144 }
            ]),
            json!([{
                "id": "all-models",
                "match": { "models": ["deepseek-v4-flash", "deepseek-v4-pro", "qwen3.6"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );

        let initialized = initialize_codex_subagent_v2_for_candidate(&settings, None)
            .expect("initialize backend-owned catalog drafts");
        assert_eq!(
            initialized["profiles"]["deepseek-v4-flash"]["enabled"],
            true
        );
        assert_eq!(
            initialized["profiles"]["deepseek-v4-flash"]["questionnaire"]["preference"],
            "preferred"
        );
        assert_eq!(initialized["profiles"]["deepseek-v4-pro"]["enabled"], true);
        assert_eq!(initialized["profiles"]["qwen3.6"]["enabled"], false);
        assert_eq!(
            initialized["profiles"]["qwen3.6"]["questionnaire"],
            json!({
                "taskStrengths": ["repository_exploration"],
                "optimization": "balanced",
                "writeScope": "read_only",
                "preference": "eligible"
            })
        );
        assert_eq!(
            initialized["profiles"]["qwen3.6"]["reasoning"],
            json!({ "policy": "delegated" })
        );
        parse_persisted_subagent_v2(&initialized)
            .expect("initialized backend result must be strict-storage valid");

        let mut unsaved = initialized.clone();
        unsaved["profiles"]["deepseek-v4-flash"]["overrides"] =
            json!({ "description": "Unsaved draft survives backend catalog sync." });
        unsaved
            .get_mut("profiles")
            .and_then(Value::as_object_mut)
            .expect("profiles object")
            .remove("qwen3.6");
        let synced = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::SyncCatalog,
            Some(&unsaved),
            None,
        )
        .expect("sync current unsaved draft against backend catalog");
        assert_eq!(
            synced["profiles"]["deepseek-v4-flash"]["overrides"]["description"],
            "Unsaved draft survives backend catalog sync."
        );
        assert_eq!(synced["profiles"]["qwen3.6"]["enabled"], false);
        parse_persisted_subagent_v2(&synced)
            .expect("synced backend result must be strict-storage valid");
    }

    #[test]
    fn codex_subagent_v2_catalog_initialization_prefers_high_then_max_without_fabricating_other_efforts(
    ) {
        for (efforts, default_effort, expected) in [
            (
                json!(["max", "low", "high"]),
                json!("max"),
                json!({"policy": "fixed", "effort": "high"}),
            ),
            (
                json!(["xhigh", "high"]),
                json!("xhigh"),
                json!({"policy": "fixed", "effort": "high"}),
            ),
            (
                json!(["low", "medium"]),
                json!("low"),
                json!({"policy": "delegated"}),
            ),
            (
                json!(["low", "high"]),
                json!("high"),
                json!({"policy": "fixed", "effort": "high"}),
            ),
            (
                json!(["minimal"]),
                json!("minimal"),
                json!({"policy": "delegated"}),
            ),
            (
                json!(["max"]),
                json!("max"),
                json!({"policy": "fixed", "effort": "max"}),
            ),
        ] {
            let model = "bounded-worker";
            let settings = codex_subagent_profile_status_settings(
                "v2",
                json!({}),
                json!([{"model": model, "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": "graded", "supportedEfforts": efforts,
                    "defaultEffort": default_effort, "disableAllowed": false,
                    "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort"},
                    "source": "user"
                }}]),
                json!([{"id": "worker-route", "match": {"models": [model]},
                    "upstream": {"auth": {"source": "provider_config"}}}]),
            );
            let initialized = initialize_codex_subagent_v2_for_candidate(&settings, None)
                .expect("initialize capability-aware new worker");
            assert_eq!(initialized["profiles"][model]["reasoning"], expected);
            assert_eq!(initialized["profiles"][model]["enabled"], false);
            let synced = reconcile_codex_subagent_v2_for_candidate(
                &settings,
                CodexSubagentV2ReconcileAction::SyncCatalog,
                Some(&json!({"schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {}})),
                None,
            )
            .expect("sync a new worker with the same default policy");
            assert_eq!(synced["profiles"][model]["reasoning"], expected);

            let mut saved = initialized.clone();
            saved["profiles"][model]["reasoning"] = json!({"policy": "fixed", "effort": "max"});
            let preserved = reconcile_codex_subagent_v2_for_candidate(
                &settings,
                CodexSubagentV2ReconcileAction::SyncCatalog,
                Some(&saved),
                None,
            )
            .expect("catalog sync must not migrate an explicit saved effort");
            assert_eq!(
                preserved["profiles"][model]["reasoning"],
                saved["profiles"][model]["reasoning"]
            );
        }
    }

    #[test]
    fn codex_subagent_v2_initialization_only_includes_routable_catalog_models() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([
                { "model": "deepseek-v4-flash", "contextWindow": 1000000 },
                { "model": "deepseek-v4-pro", "contextWindow": 1000000 },
                { "model": "qwen3.6", "contextWindow": 262144 }
            ]),
            json!([
                {
                    "id": "qwen-only",
                    "match": { "models": ["qwen3.6"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                },
                {
                    "id": "disabled-deepseek",
                    "enabled": false,
                    "match": { "models": ["deepseek-v4-flash", "deepseek-v4-pro"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }
            ]),
        );

        let initialized = initialize_codex_subagent_v2_for_candidate(&settings, None)
            .expect("initialize from the actually routable catalog only");
        let keys = initialized["profiles"]
            .as_object()
            .expect("initialized profiles object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();

        assert_eq!(keys, vec!["qwen3.6"]);
        assert_eq!(initialized["profiles"]["qwen3.6"]["enabled"], false);
        assert_eq!(
            initialized["profiles"]["qwen3.6"]["questionnaire"]["preference"],
            "eligible"
        );
    }

    #[test]
    fn codex_subagent_v2_catalog_sync_adds_third_party_without_silently_adding_official_models() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([
                { "model": "gpt-5.6-sol", "contextWindow": 262144 },
                { "model": "deepseek-v4-flash", "contextWindow": 1000000 }
            ]),
            json!([
                {
                    "id": "official-route",
                    "match": { "models": ["gpt-5.6-sol"] },
                    "upstream": { "auth": { "source": "managed_codex_oauth" } }
                },
                {
                    "id": "third-party-route",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": { "targetProviderId": "deepseek", "auth": { "source": "provider_config" } }
                }
            ]),
        );
        let third_party = Provider::with_id(
            "deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({}),
            None,
        );
        let context = ProviderClassificationContext::from_providers([&third_party]);
        let draft = json!({
            "schemaVersion": 2,
            "selectionPolicy": "balanced",
            "profiles": {}
        });

        let synced = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::SyncCatalog,
            Some(&draft),
            Some(&context),
        )
        .expect("sync third-party candidates");

        assert!(synced["profiles"].get("deepseek-v4-flash").is_some());
        assert!(
            synced["profiles"].get("gpt-5.6-sol").is_none(),
            "the normal candidate import must not silently add official models"
        );
    }

    #[test]
    fn codex_subagent_v2_initialization_excludes_unmatched_model_without_route_fallback() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{ "model": "unmatched-model", "contextWindow": 128000 }]),
            json!([{
                "id": "first-enabled",
                "enabled": true,
                "match": { "models": ["qwen3.6"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );

        assert!(
            resolve_codex_primary_route_from_settings(&settings, "unmatched-model").is_none(),
            "an unmatched model must fail closed instead of using the first enabled route"
        );
        let initialized = initialize_codex_subagent_v2_for_candidate(&settings, None)
            .expect("initialize from runtime-routable catalog models");

        assert!(
            initialized["profiles"].get("unmatched-model").is_none(),
            "an unroutable catalog model must not produce a Sub-Agent draft"
        );
    }

    #[test]
    fn codex_subagent_v2_initialization_excludes_disabled_declared_model_before_enabled_default() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{ "model": "disabled-model", "contextWindow": 128000 }]),
            json!([
                {
                    "id": "official-default",
                    "enabled": true,
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": { "auth": { "source": "managed_codex_oauth" } }
                },
                {
                    "id": "disabled-model-route",
                    "enabled": false,
                    "match": { "models": ["disabled-model"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }
            ]),
        );
        let mut settings = settings;
        settings["codexRouting"]["defaultRouteId"] = Value::String("official-default".to_string());

        assert!(
            resolve_codex_primary_route_from_settings(&settings, "disabled-model").is_none(),
            "the runtime must fail closed before considering the enabled default"
        );
        let initialized = initialize_codex_subagent_v2_for_candidate(&settings, None)
            .expect("initialize without disabled-only catalog models");

        assert!(
            initialized["profiles"].get("disabled-model").is_none(),
            "a model declared only by a disabled route must not receive a draft"
        );
    }

    #[test]
    fn codex_subagent_v2_strict_candidate_error_redacts_raw_profile_identity() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "RAW_PROFILE_KEY_SENTINEL": {
                    "model": "PRIVATE_MODEL_SENTINEL",
                    "enabled": true,
                    "questionnaire": {
                        "taskStrengths": ["repository_exploration"],
                        "optimization": "speed",
                        "writeScope": "read_only",
                        "preference": "eligible"
                    },
                    "reasoning": { "policy": "delegated" }
                }
            }),
            json!([{ "model": "PRIVATE_MODEL_SENTINEL", "contextWindow": 128000 }]),
            json!([{
                "id": "private-route",
                "match": { "models": ["PRIVATE_MODEL_SENTINEL"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );

        let error = validate_codex_subagent_v2_candidate(&settings, None, true)
            .expect_err("strict key/model mismatch must reject the candidate");
        let public_error = error.to_string();

        assert_eq!(
            public_error,
            "无效输入: Codex subagent V2 configuration is invalid (profile_key_model_mismatch)"
        );
        assert!(!public_error.contains("RAW_PROFILE_KEY_SENTINEL"));
        assert!(!public_error.contains("PRIVATE_MODEL_SENTINEL"));
    }

    #[test]
    fn codex_subagent_v2_backend_invalid_batch_actions_preserve_valid_and_redact_raw_keys() {
        let valid = codex_subagent_profile_status_profile("repository-scout", true);
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "repository-scout": valid.clone(),
                "RAW_SECRET_PRO": {
                    "model": "deepseek-v4-pro",
                    "enabled": "broken"
                },
                "RAW_SECRET_QWEN": {
                    "model": "qwen3.6",
                    "enabled": true
                }
            }),
            json!([
                { "model": "repository-scout", "contextWindow": 128000 },
                { "model": "deepseek-v4-pro", "contextWindow": 1000000 },
                { "model": "qwen3.6", "contextWindow": 262144 }
            ]),
            json!([{
                "id": "all-models",
                "match": { "models": ["repository-scout", "deepseek-v4-pro", "qwen3.6"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let draft = settings["codexRouting"]["subagentV2"].clone();

        let removed = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::RemoveAllInvalid,
            Some(&draft),
            None,
        )
        .expect("remove all invalid profiles in backend");
        assert_eq!(removed["profiles"], json!({ "repository-scout": valid }));
        parse_persisted_subagent_v2(&removed)
            .expect("invalid removal must produce strict-storage valid output");

        let recovered = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::RecoverAllInvalidFromCatalog,
            Some(&draft),
            None,
        )
        .expect("recover catalog-identifiable invalid profiles in backend");
        assert_eq!(
            recovered["profiles"]["repository-scout"],
            codex_subagent_profile_status_profile("repository-scout", true)
        );
        assert_eq!(recovered["profiles"]["deepseek-v4-pro"]["enabled"], false);
        assert_eq!(
            recovered["profiles"]["deepseek-v4-pro"]["questionnaire"]["taskStrengths"],
            json!([
                "complex_debugging",
                "architecture_design",
                "complex_implementation",
                "high_risk_review",
                "testing"
            ])
        );
        assert_eq!(recovered["profiles"]["qwen3.6"]["enabled"], false);
        let public_recovered = recovered.to_string();
        assert!(!public_recovered.contains("RAW_SECRET_PRO"));
        assert!(!public_recovered.contains("RAW_SECRET_QWEN"));
        parse_persisted_subagent_v2(&recovered)
            .expect("catalog recovery must produce strict-storage valid output");
    }

    #[test]
    fn codex_subagent_v2_backend_rekeys_a_structurally_valid_alias_without_losing_fields() {
        let aliased_profile = json!({
            "model": "deepseek-v4-flash",
            "enabled": true,
            "questionnaire": {
                "taskStrengths": ["repository_exploration", "testing"],
                "optimization": "quality",
                "writeScope": "bounded_changes",
                "preference": "fallback"
            },
            "reasoning": { "policy": "fixed", "effort": "xhigh" },
            "overrides": {
                "roleName": "keep-valid-role",
                "description": "KEEP_VALID_DESCRIPTION",
                "developerInstructions": "KEEP_VALID_INSTRUCTIONS",
                "nicknameCandidates": ["KeepValid", "Stable"]
            }
        });
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({ "LEGACY_ALIAS_SENTINEL": aliased_profile.clone() }),
            json!([{ "model": "deepseek-v4-flash", "contextWindow": 1000000 }]),
            json!([{
                "id": "flash-route",
                "match": { "models": ["deepseek-v4-flash"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let draft = settings["codexRouting"]["subagentV2"].clone();

        let recovered = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::RecoverAllInvalidFromCatalog,
            Some(&draft),
            None,
        )
        .expect("backend recovery should re-key a structurally valid alias");

        let expected_profile = aliased_profile;
        assert_eq!(recovered["profiles"]["deepseek-v4-flash"], expected_profile);
        assert!(recovered["profiles"].get("LEGACY_ALIAS_SENTINEL").is_none());
        parse_persisted_subagent_v2(&recovered)
            .expect("re-keyed alias recovery must be strict-storage valid");
    }

    #[test]
    fn codex_subagent_v2_prune_unroutable_removes_stale_and_keeps_routable() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "repository-scout": codex_subagent_profile_status_profile("repository-scout", true),
                "deepseek-v4-pro": codex_subagent_profile_status_profile("deepseek-v4-pro", false),
                "qwen3.6": codex_subagent_profile_status_profile("qwen3.6", false),
                "stale-disabled": codex_subagent_profile_status_profile("stale-disabled", false),
                "stale-enabled": codex_subagent_profile_status_profile("stale-enabled", true)
            }),
            json!([
                { "model": "repository-scout", "contextWindow": 128000 },
                { "model": "deepseek-v4-pro", "contextWindow": 1000000 },
                { "model": "qwen3.6", "contextWindow": 262144 }
            ]),
            json!([{
                "id": "all-models",
                "match": { "models": ["repository-scout", "deepseek-v4-pro", "qwen3.6"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let draft = settings["codexRouting"]["subagentV2"].clone();

        let pruned = reconcile_codex_subagent_v2_for_candidate(
            &settings,
            CodexSubagentV2ReconcileAction::PruneUnroutable,
            Some(&draft),
            None,
        )
        .expect("prune unroutable profiles in backend");

        // Routable profiles (in catalog + routed) are kept, regardless of enabled state.
        assert!(pruned["profiles"].get("repository-scout").is_some());
        assert!(pruned["profiles"].get("deepseek-v4-pro").is_some());
        assert!(pruned["profiles"].get("qwen3.6").is_some());
        // Unroutable profiles (not in catalog) are removed, regardless of enabled state.
        assert!(pruned["profiles"].get("stale-disabled").is_none());
        assert!(pruned["profiles"].get("stale-enabled").is_none());
        parse_persisted_subagent_v2(&pruned)
            .expect("prune must produce strict-storage valid output");
    }

    fn parse_test_profile(
        model: &str,
        input_modalities: Option<Value>,
    ) -> crate::codex_subagent_profiles::ParsedCodexSubagentProfile {
        let mut profile_json = json!({
            "model": model,
            "enabled": true,
            "questionnaire": {
                "taskStrengths": ["repository_exploration"],
                "optimization": "speed",
                "writeScope": "read_only",
                "preference": "eligible"
            },
            "reasoning": { "policy": "delegated" }
        });
        if let Some(modalities) = input_modalities {
            profile_json["inputModalities"] = modalities;
        }
        let v2 = json!({
            "schemaVersion": 2,
            "selectionPolicy": "balanced",
            "profiles": { model: profile_json }
        });
        let parsed = parse_persisted_subagent_v2(&v2).expect("parse test profile");
        parsed
            .profiles
            .iter()
            .find_map(|entry| match entry {
                ParsedProfileEntry::Valid(profile) => Some(profile),
                _ => None,
            })
            .cloned()
            .expect("valid profile")
    }

    #[test]
    fn input_modality_provenance_catalog_declares_multimodal() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{
                "model": "vision-model",
                "contextWindow": 128000,
                "inputModalities": ["text", "image"]
            }]),
            json!([{
                "id": "r",
                "match": { "models": ["vision-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let profile = parse_test_profile("vision-model", None);
        let info = resolve_input_modality_provenance(&settings, &profile);
        assert_eq!(info.modalities, Some(vec!["text".into(), "image".into()]));
        assert_eq!(info.source, CodexSubagentInputModalitySource::Catalog);
        assert!(info.conflict.is_none());
    }

    #[test]
    fn input_modality_provenance_detects_route_catalog_conflict() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{
                "model": "conflict-model",
                "contextWindow": 128000,
                "inputModalities": ["text", "image"]
            }]),
            json!([{
                "id": "r",
                "match": { "models": ["conflict-model"] },
                "capabilities": { "textOnly": true },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let profile = parse_test_profile("conflict-model", None);
        let info = resolve_input_modality_provenance(&settings, &profile);
        // route 声明 textOnly=true 优先 → 最终纯文本；route 与 catalog 声明冲突
        assert_eq!(info.modalities, Some(vec!["text".into()]));
        assert_eq!(info.source, CodexSubagentInputModalitySource::Route);
        let conflict = info.conflict.expect("route/catalog 声明不一致必须报告冲突");
        assert!(conflict.contains("冲突"), "conflict: {conflict}");
    }

    #[test]
    fn input_modality_provenance_name_registry_text_only() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{ "model": "deepseek-v4-flash", "contextWindow": 128000 }]),
            json!([{
                "id": "r",
                "match": { "models": ["deepseek-v4-flash"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let profile = parse_test_profile("deepseek-v4-flash", None);
        let info = resolve_input_modality_provenance(&settings, &profile);
        // deepseek-v4-flash 在内置"已确认纯文本"注册表
        assert_eq!(info.modalities, Some(vec!["text".into()]));
        assert_eq!(info.source, CodexSubagentInputModalitySource::NameRegistry);
        assert!(info.conflict.is_none());
    }

    #[test]
    fn input_modality_provenance_unknown_when_no_declaration() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{ "model": "mystery-model", "contextWindow": 128000 }]),
            json!([{
                "id": "r",
                "match": { "models": ["mystery-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let profile = parse_test_profile("mystery-model", None);
        let info = resolve_input_modality_provenance(&settings, &profile);
        assert_eq!(info.modalities, None);
        assert_eq!(info.source, CodexSubagentInputModalitySource::Unknown);
        assert!(info.conflict.is_none());
    }

    #[test]
    fn input_modality_provenance_profile_explicit_override() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{
                "model": "override-model",
                "contextWindow": 128000,
                "inputModalities": ["text", "image"]
            }]),
            json!([{
                "id": "r",
                "match": { "models": ["override-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        // profile 显式声明纯文本，与 catalog 的 text+image 不同 → 用户覆盖
        let profile = parse_test_profile("override-model", Some(json!(["text"])));
        let info = resolve_input_modality_provenance(&settings, &profile);
        assert_eq!(info.modalities, Some(vec!["text".into()]));
        assert_eq!(
            info.source,
            CodexSubagentInputModalitySource::ProfileExplicit
        );
    }

    #[test]
    fn input_modality_provenance_profile_wins_and_reports_profile_route_catalog_conflict() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{
                "model": "explicit-text-model",
                "contextWindow": 128000,
                "inputModalities": ["text"]
            }]),
            json!([{
                "id": "r",
                "match": { "models": ["explicit-text-model"] },
                "capabilities": { "supportsImage": true },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        // 即使 profile 与 catalog 恰好一致，profile 仍是用户明确选择，
        // 应压过冲突的 route，并在诊断中列出全部声明来源。
        let profile = parse_test_profile("explicit-text-model", Some(json!(["text"])));
        let info = resolve_input_modality_provenance(&settings, &profile);
        assert_eq!(info.modalities, Some(vec!["text".into()]));
        assert_eq!(
            info.source,
            CodexSubagentInputModalitySource::ProfileExplicit
        );
        let conflict = info.conflict.expect("profile/route/catalog 冲突必须可见");
        assert!(conflict.contains("profile"), "conflict: {conflict}");
        assert!(conflict.contains("route"), "conflict: {conflict}");
        assert!(conflict.contains("模型目录"), "conflict: {conflict}");
        assert!(info.declarations[0].adopted);
        assert!(!info.declarations[1].adopted);
        assert!(!info.declarations[2].adopted);
    }

    #[test]
    fn catalog_refresh_replaces_automatic_profile_modality_without_persisting_it() {
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{
                "model": "refresh-model",
                "contextWindow": 128000,
                "inputModalities": ["text", "image"]
            }]),
            json!([{
                "id": "r",
                "match": { "models": ["refresh-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let raw = json!({
            "schemaVersion": 2,
            "selectionPolicy": "balanced",
            "profiles": {
                "refresh-model": {
                    "model": "refresh-model",
                    "enabled": true,
                    "questionnaire": {
                        "taskStrengths": ["repository_exploration"],
                        "optimization": "speed",
                        "writeScope": "read_only",
                        "preference": "eligible"
                    },
                    "reasoning": { "policy": "delegated" }
                }
            }
        });
        let hydrated = hydrate_codex_subagent_v2_input_modalities(&settings, &raw);
        assert!(hydrated["profiles"]["refresh-model"]
            .get("inputModalities")
            .is_none());
        let profile = parse_persisted_subagent_v2(&hydrated)
            .expect("catalog-derived modality must not be required in persisted profile")
            .profiles
            .into_iter()
            .find_map(|entry| match entry {
                ParsedProfileEntry::Valid(profile) => Some(profile),
                _ => None,
            })
            .expect("valid profile");
        let info = resolve_input_modality_provenance(&settings, &profile);
        assert_eq!(info.modalities, Some(vec!["text".into(), "image".into()]));
        assert_eq!(info.source, CodexSubagentInputModalitySource::Catalog);
    }

    #[test]
    fn codex_subagent_profile_status_command_is_registered_without_changing_preview_ipc() {
        let lib_source = include_str!("lib.rs");
        assert!(lib_source.contains("codex_config::get_codex_subagent_reasoning_capabilities,"));
        assert!(
            lib_source.contains("codex_config::get_codex_subagent_profile_statuses,"),
            "the read-only status command must be registered independently from preview"
        );
        assert!(lib_source.contains("codex_config::preview_codex_subagent_profile,"));
        for command in [
            "codex_config::inspect_codex_reasoning_capability,",
            "codex_config::list_codex_reasoning_capabilities,",
            "codex_config::validate_codex_reasoning_provider,",
            "codex_config::export_codex_reasoning_provider,",
        ] {
            assert!(
                lib_source.contains(command),
                "missing P4 command registration: {command}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_profile_status_configured_generated_is_exact_and_dry_run() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create isolated agents dir");
        let first_user_role = agents_dir.join("analysis-role.toml");
        let second_user_role = agents_dir.join("ccswitch-analysis-role.toml");
        std::fs::write(
            &first_user_role,
            "name = \"analysis-role\"\nuser = \"FIRST\"\n",
        )
        .expect("seed first user role");
        std::fs::write(
            &second_user_role,
            "name = \"ccswitch-analysis-role\"\nuser = \"SECOND\"\n",
        )
        .expect("seed second user role");

        let mut profile = codex_subagent_profile_status_profile("neutral-model", true);
        profile["reasoning"] = json!({ "policy": "fixed", "effort": "high" });
        profile["overrides"] = json!({
            "roleName": "Analysis Role",
            "nicknameCandidates": ["Neutral Scout"]
        });
        let mut settings = codex_subagent_profile_status_settings(
            "v2",
            json!({ "neutral-model": profile }),
            json!([{
                "model": "neutral-model",
                "contextWindow": 262144,
                "reasoning": serde_json::to_value(deepseek_reasoning_capability())
                    .expect("serialize reasoning capability")
            }]),
            json!([{
                "id": "neutral-route",
                "match": { "models": ["neutral-model"] },
                "upstream": {
                    "targetProviderId": "official-target",
                    "auth": { "source": "provider_config", "apiKey": "ROUTE_SECRET_SENTINEL" }
                }
            }]),
        );
        // The maintained fixture is fresh evidence for this active transport,
        // not an unscoped automatic declaration inherited from another provider.
        settings["base_url"] = json!("https://api.openai.com/v1");
        settings["modelCatalog"]["models"][0]["reasoning"]["evidenceScope"] = serde_json::to_value(
            crate::reasoning_capabilities::reasoning_evidence_scope_for_settings(
                &settings,
                "neutral-model",
            )
            .expect("fixture has a safe current transport and wire model"),
        )
        .expect("serialize fixture reasoning scope");
        let mut official = Provider::with_id(
            "official-target".to_string(),
            "Official target".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        let context = ProviderClassificationContext::from_providers([&official]);

        let value = codex_subagent_profile_status_json(&settings, Some(&context))
            .expect("inspect configured status");
        let expected_path = agents_dir.join("ccswitch-analysis-role-2.toml");
        assert_eq!(
            value,
            json!({
                "mode": "v2",
                "generationSource": "configured_profiles",
                "profiles": [{
                    "profileKey": "neutral-model",
                    "model": "neutral-model",
                    "providerKind": "official",
                    "enabled": true,
                    "routable": true,
                    "fieldSources": {
                        "roleName": "override",
                        "description": "automatic",
                        "developerInstructions": "automatic",
                        "nicknameCandidates": "override",
                    "modelReasoningEffort": "override"
                    },
                    "inputModality": {
                        "source": "unknown",
                        "declarations": [
                            { "source": "profile_explicit", "adopted": false },
                            { "source": "route", "adopted": false },
                            { "source": "catalog", "adopted": false },
                            { "source": "name_registry", "adopted": false }
                        ]
                    },
                    "requestedRoleName": "Analysis Role",
                    "effectiveRoleName": "ccswitch-analysis-role-2",
                    "roleFilePath": expected_path.to_string_lossy(),
                    "modelProvider": "codex_model_router_v2",
                    "modelReasoningEffort": "high",
                    "reasoningPolicy": "fixed",
                    "reasoningCapability": {
                        "supportKind": "effort_levels",
                        "source": "builtin",
                        "confidence": "confirmed",
                        "codexSelectableEfforts": ["low", "high", "max"],
                        "providerAcceptedEfforts": ["low", "high", "max"],
                        "providerDefaultEffort": "high",
                        "disableAllowed": true,
                        "effortMap": {
                            "minimal": "low",
                            "low": "low",
                            "medium": "high",
                            "high": "high",
                            "xhigh": "high",
                            "max": "max",
                            "ultra": "max"
                        },
                        "fingerprint": "8d5aeff0f2c9743effd90da1cc89b10ec0335e2e2766e8161a9bf0325360abf9"
                    },
                    "status": "generated",
                    "warnings": []
                }],
                "warnings": []
            })
        );
        assert_eq!(
            std::fs::read_to_string(&first_user_role).expect("read first user role"),
            "name = \"analysis-role\"\nuser = \"FIRST\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(&second_user_role).expect("read second user role"),
            "name = \"ccswitch-analysis-role\"\nuser = \"SECOND\"\n"
        );
        assert!(
            !expected_path.exists(),
            "status inspection must not write roles"
        );
        let serialized = value.to_string();
        assert!(!serialized.contains("ROUTE_SECRET_SENTINEL"));
        assert!(!serialized.contains("apiKey"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_profile_status_reports_non_generation_reasons_and_redacts_invalid_raw() {
        let _guard = TestHomeGuard::new();
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "disabled-model": codex_subagent_profile_status_profile("disabled-model", false),
                "unroutable-model": codex_subagent_profile_status_profile("unroutable-model", true),
                "first-alias": codex_subagent_profile_status_profile("collision-model", true),
                "second-alias": codex_subagent_profile_status_profile("collision-model", true),
                "PROFILE_KEY_SECRET_SENTINEL": {
                    "model": "MODEL_SECRET_SENTINEL",
                    "enabled": "CREDENTIAL_SECRET_SENTINEL",
                    "apiKey": "API_KEY_SECRET_SENTINEL",
                    "taskBody": "TASK_SECRET_SENTINEL",
                    "encryptedContent": "ENCRYPTED_SECRET_SENTINEL"
                }
            }),
            json!([
                { "model": "disabled-model", "contextWindow": 1000 },
                { "model": "unroutable-model", "contextWindow": 1000 },
                { "model": "collision-model", "contextWindow": 1000 }
            ]),
            json!([{
                "enabled": false,
                "match": { "models": ["disabled-model", "collision-model"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let value = codex_subagent_profile_status_json(&settings, None)
            .expect("inspect non-generation statuses");
        assert_eq!(value["mode"], "v2");
        assert_eq!(value["generationSource"], "configured_profiles");
        let profiles = value["profiles"].as_array().expect("status profiles");
        assert_eq!(profiles.len(), 5, "every stored entry must be preserved");
        assert!(profiles.iter().any(|status| {
            status["profileKey"] == "disabled-model"
                && status["status"] == "disabled"
                && status["nonGenerationReason"] == "disabled"
                && status["routable"] == false
                && status.get("roleFilePath").is_none()
        }));
        assert!(profiles.iter().any(|status| {
            status["profileKey"] == "unroutable-model"
                && status["status"] == "unroutable"
                && status["nonGenerationReason"] == "unroutable"
                && status["routable"] == false
        }));
        assert_eq!(
            profiles
                .iter()
                .filter(|status| status["status"] == "collision")
                .count(),
            2
        );
        let invalid = profiles
            .iter()
            .find(|status| status["status"] == "invalid")
            .expect("invalid status");
        assert_eq!(
            invalid,
            &json!({
                "routable": false,
                "status": "invalid",
                "nonGenerationReason": "invalid",
                "warnings": []
            })
        );
        let serialized = value.to_string();
        for sentinel in [
            "PROFILE_KEY_SECRET_SENTINEL",
            "MODEL_SECRET_SENTINEL",
            "CREDENTIAL_SECRET_SENTINEL",
            "API_KEY_SECRET_SENTINEL",
            "TASK_SECRET_SENTINEL",
            "ENCRYPTED_SECRET_SENTINEL",
        ] {
            assert!(!serialized.contains(sentinel), "leaked sentinel {sentinel}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_profile_status_v1_marks_each_explicit_profile_inactive() {
        let _guard = TestHomeGuard::new();
        let settings = codex_subagent_profile_status_settings(
            "v1",
            json!({
                "deepseek-v4-flash": codex_subagent_profile_status_profile("deepseek-v4-flash", true)
            }),
            json!([{ "model": "deepseek-v4-flash", "contextWindow": 1000000 }]),
            json!([{
                "match": { "models": ["deepseek-v4-flash"] },
                "upstream": { "auth": { "source": "provider_config" } }
            }]),
        );
        let value = codex_subagent_profile_status_json(&settings, None)
            .expect("inspect inactive V1 profile");
        assert_eq!(value["mode"], "v1");
        assert_eq!(value["generationSource"], "inactive_v1");
        assert_eq!(value["profiles"][0]["status"], "inactive_v1");
        assert_eq!(value["profiles"][0]["nonGenerationReason"], "inactive_v1");
        assert_eq!(value["profiles"][0]["routable"], false);
        assert!(value["profiles"][0].get("roleFilePath").is_none());
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_profile_status_legacy_inspects_actual_roles_without_writes() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create isolated agents dir");
        let user_role = agents_dir.join("qwen-local.toml");
        std::fs::write(&user_role, "name = \"qwen-local\"\nuser = \"KEEP\"\n")
            .expect("seed user role");
        let settings = json!({
            "modelCatalog": { "models": [
                { "model": "qwen3.6", "contextWindow": 262144 },
                { "model": "deepseek-v4-flash", "contextWindow": 1000000 }
            ] },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "routes": [{
                    "match": { "models": ["qwen3.6", "deepseek-v4-flash"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }]
            }
        });
        let value = codex_subagent_profile_status_json(&settings, None)
            .expect("inspect legacy managed roles");
        assert_eq!(value["mode"], "v2");
        assert_eq!(value["generationSource"], "legacy_managed_roles");
        assert_eq!(value["profiles"].as_array().map(Vec::len), Some(2));
        let qwen = value["profiles"]
            .as_array()
            .and_then(|profiles| profiles.iter().find(|status| status["model"] == "qwen3.6"))
            .expect("qwen legacy status");
        assert_eq!(qwen["requestedRoleName"], "qwen-local");
        assert_eq!(qwen["effectiveRoleName"], "ccswitch-qwen-local");
        assert_eq!(
            qwen["roleFilePath"],
            agents_dir
                .join("ccswitch-qwen-local.toml")
                .to_string_lossy()
                .as_ref()
        );
        assert_eq!(qwen["status"], "generated");
        assert_eq!(qwen["routable"], true);
        assert_eq!(
            std::fs::read_to_string(&user_role).expect("read preserved user role"),
            "name = \"qwen-local\"\nuser = \"KEEP\"\n"
        );
        assert!(!agents_dir.join("ccswitch-qwen-local.toml").exists());
        assert!(!agents_dir.join("deepseek-flash.toml").exists());
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_profile_status_propagates_db_errors_and_never_infers_provider_from_model() {
        let _guard = TestHomeGuard::new();
        let broken_db = crate::database::Database::from_connection(
            rusqlite::Connection::open_in_memory().expect("open schema-less database"),
        );
        let error = get_codex_subagent_profile_statuses_from_db(&broken_db, json!({}))
            .expect_err("provider query errors must propagate through the status command");
        assert!(error.contains("no such table: providers"));

        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({
                "gpt-official-looking": codex_subagent_profile_status_profile("gpt-official-looking", true)
            }),
            json!([{ "model": "gpt-official-looking", "contextWindow": 128000 }]),
            json!([{
                "match": { "models": ["gpt-official-looking"] },
                "upstream": {
                    "targetProviderId": "third-party-target",
                    "auth": { "source": "managed_codex_oauth" }
                }
            }]),
        );
        let third_party = Provider::with_id(
            "third-party-target".to_string(),
            "Third party target".to_string(),
            json!({}),
            None,
        );
        let context = ProviderClassificationContext::from_providers([&third_party]);
        let value = codex_subagent_profile_status_json(&settings, Some(&context))
            .expect("inspect authoritative provider record");
        assert_eq!(value["profiles"][0]["providerKind"], "third_party");
        assert_eq!(value["profiles"][0]["status"], "generated");
    }

    #[test]
    fn codex_subagent_v2_route_classifier_uses_runtime_exact_prefix_and_fail_closed_order() {
        let classify = |settings: &Value, model: &str| {
            codex_subagent_route_classification_with_context(settings, model, None)
                .map(|classification| classification.provider_kind)
        };
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "defaultRouteId": "official-default",
                "routes": [
                    {
                        "id": "official-prefix",
                        "match": { "prefixes": ["gpt-"] },
                        "upstream": { "auth": { "source": "managed_codex_oauth" } }
                    },
                    {
                        "id": "relay-exact",
                        "match": { "models": ["gpt-5.5-relay"] },
                        "upstream": {
                            "targetProviderId": "relay-provider",
                            "modelMap": { "gpt-5.5-relay": "gpt-5.5" },
                            "auth": { "source": "provider_config" }
                        }
                    },
                    {
                        "id": "official-default",
                        "match": { "models": ["gpt-default"] },
                        "upstream": { "auth": { "source": "account_pool" } }
                    }
                ]
            }
        });
        assert_eq!(
            classify(&settings, "gpt-5.5-relay"),
            Some(SubagentProviderKind::ThirdParty),
            "an exact relay route must beat an earlier official prefix"
        );
        assert_eq!(
            classify(&settings, "unknown-model"),
            None,
            "an unmatched request must not use defaultRouteId"
        );
        let fallback_settings = json!({
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "first-enabled-relay",
                    "match": { "models": ["relay-only"] },
                    "upstream": { "targetProviderId": "relay-provider", "auth": { "source": "provider_config" } }
                }]
            }
        });
        assert_eq!(
            classify(&fallback_settings, "unmatched-model"),
            None,
            "an unmatched request must not use the first enabled route"
        );
    }

    #[test]
    fn codex_subagent_v2_route_classifier_matches_mode_all_target_catalog() {
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "modelSelection": { "mode": "include", "models": ["gpt-5.6-sol"] },
                        "matchPrefixes": ["gpt"]
                    },
                    {
                        "id": "kimi",
                        "enabled": true,
                        "targetProviderId": "kimi-target",
                        "modelSelection": { "mode": "all" },
                        "matchPrefixes": []
                    }
                ]
            }
        });
        let kimi = Provider::with_id(
            "kimi-target".to_string(),
            "Kimi".to_string(),
            json!({ "modelCatalog": { "models": [{ "model": "k3" }] } }),
            None,
        );
        let official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "modelCatalog": { "models": [{ "model": "gpt-5.6-sol" }] },
                "auth": { "auth_mode": "chatgpt" }
            }),
            None,
        );
        let context = ProviderClassificationContext::from_providers([&kimi, &official]);

        assert_eq!(
            codex_subagent_route_classification_with_context(&settings, "k3", Some(&context))
                .map(|classification| classification.provider_kind),
            Some(SubagentProviderKind::ThirdParty),
            "mode=all must classify models from its target Provider catalog"
        );
        assert_eq!(
            codex_subagent_route_classification_with_context(
                &settings,
                "unselected-model",
                Some(&context),
            )
            .map(|classification| classification.provider_kind),
            None,
            "a model outside every selected target catalog must remain unroutable"
        );
    }

    fn classify_subagent_route_with_provider_records(
        settings: &Value,
        model: &str,
        provider_records: &[(&str, SubagentProviderKind)],
    ) -> Option<SubagentProviderKind> {
        let providers = provider_records
            .iter()
            .map(|(id, kind)| {
                let mut provider =
                    Provider::with_id((*id).to_string(), (*id).to_string(), json!({}), None);
                if *kind == SubagentProviderKind::Official {
                    provider.meta = Some(crate::provider::ProviderMeta {
                        provider_type: Some("codex_oauth".to_string()),
                        ..Default::default()
                    });
                }
                provider
            })
            .collect::<Vec<_>>();
        let context = ProviderClassificationContext::from_providers(providers.iter());
        codex_subagent_route_classification_with_context(settings, model, Some(&context))
            .map(|classification| classification.provider_kind)
    }

    #[test]
    fn codex_subagent_v2_target_provider_record_is_authoritative_with_safe_inline_fallback() {
        let generic_target = json!({
            "codexRouting": { "enabled": true, "routes": [{
                "match": { "models": ["neutral-model"] },
                "upstream": {
                    "targetProviderId": "target-provider",
                    "auth": { "source": "provider_config" }
                }
            }] }
        });
        assert_eq!(
            classify_subagent_route_with_provider_records(
                &generic_target,
                "neutral-model",
                &[("target-provider", SubagentProviderKind::Official)],
            ),
            Some(SubagentProviderKind::Official),
            "an official ChatGPT/Codex OAuth target record must override generic inline auth"
        );
        let chatgpt_provider = Provider::with_id(
            "target-provider".to_string(),
            "ChatGPT".to_string(),
            json!({"auth": {"auth_mode": "chatgpt"}}),
            None,
        );
        let chatgpt_context = ProviderClassificationContext::from_providers([&chatgpt_provider]);
        assert_eq!(
            codex_subagent_route_classification_with_context(
                &generic_target,
                "neutral-model",
                Some(&chatgpt_context),
            )
            .map(|classification| classification.provider_kind),
            Some(SubagentProviderKind::Official),
            "a ChatGPT auth_mode Provider record is official even when inline route auth is generic"
        );
        assert_eq!(
            classify_subagent_route_with_provider_records(
                &generic_target,
                "neutral-model",
                &[("target-provider", SubagentProviderKind::ThirdParty)],
            ),
            Some(SubagentProviderKind::ThirdParty),
            "a third-party target record must remain third-party"
        );

        let misleading_inline = json!({
            "codexRouting": { "enabled": true, "routes": [{
                "match": { "models": ["gpt-looking-name"] },
                "upstream": {
                    "targetProviderId": "target-provider",
                    "auth": { "source": "managed_codex_oauth" }
                }
            }] }
        });
        assert_eq!(
            classify_subagent_route_with_provider_records(
                &misleading_inline,
                "gpt-looking-name",
                &[("target-provider", SubagentProviderKind::ThirdParty)],
            ),
            Some(SubagentProviderKind::ThirdParty),
            "the target record must win over inline auth and model names must not influence classification"
        );
        assert_eq!(
            classify_subagent_route_with_provider_records(
                &misleading_inline,
                "gpt-looking-name",
                &[],
            ),
            Some(SubagentProviderKind::Official),
            "a missing target record must safely fall back to inline auth"
        );
        assert_eq!(
            classify_subagent_route_with_provider_records(&generic_target, "gpt-5.6-sol", &[],),
            None,
            "an unmatched official-looking model must fail closed instead of inheriting a route"
        );
    }

    #[test]
    fn codex_subagent_v2_target_provider_aliases_share_runtime_extractor_and_warning() {
        let aliases = [
            "targetProviderId",
            "target_provider_id",
            "providerId",
            "provider_id",
            "upstreamProviderId",
            "upstream_provider_id",
            "provider",
        ];
        let official = Provider::with_id(
            "official-target".to_string(),
            "Official target".to_string(),
            json!({}),
            None,
        );
        let mut official = official;
        official.category = Some("official".to_string());
        let context = ProviderClassificationContext::from_providers([&official]);

        for scope in ["upstream", "top-level"] {
            for alias in aliases {
                let mut route = json!({
                    "match": { "models": ["neutral-model"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                });
                if scope == "upstream" {
                    route["upstream"][alias] = json!("official-target");
                } else {
                    route[alias] = json!("official-target");
                }
                let settings = json!({
                    "codexRouting": { "enabled": true, "routes": [route] }
                });
                let classified = codex_subagent_route_classification_with_context(
                    &settings,
                    "neutral-model",
                    Some(&context),
                )
                .expect("alias route classification");
                assert_eq!(
                    classified.provider_kind,
                    SubagentProviderKind::Official,
                    "{scope} alias {alias} must resolve the real target record before inline auth"
                );
                assert_eq!(classified.warning, None, "known record must not warn");

                let missing = codex_subagent_route_classification_with_context(
                    &settings,
                    "neutral-model",
                    Some(&ProviderClassificationContext::default()),
                )
                .expect("missing-record classification");
                assert_eq!(
                    missing.warning,
                    Some("target_provider_record_unavailable_inline_auth_fallback"),
                    "{scope} alias {alias} must preserve the controlled missing-record warning"
                );
            }
        }

        let precedence = json!({
            "codexRouting": { "enabled": true, "routes": [{
                "match": { "models": ["neutral-model"] },
                "providerId": "third-party-target",
                "upstream": {
                    "provider_id": "official-target",
                    "auth": { "source": "provider_config" }
                }
            }] }
        });
        let third_party = Provider::with_id(
            "third-party-target".to_string(),
            "Third party".to_string(),
            json!({}),
            None,
        );
        let context = ProviderClassificationContext::from_providers([&official, &third_party]);
        assert_eq!(
            codex_subagent_route_classification_with_context(
                &precedence,
                "neutral-model",
                Some(&context),
            )
            .expect("precedence classification")
            .provider_kind,
            SubagentProviderKind::Official,
            "upstream target aliases must precede top-level aliases exactly like runtime routing"
        );
    }

    #[test]
    fn codex_provider_backup_restore_has_an_explicit_no_provider_context_boundary() {
        let config_source = include_str!("codex_config.rs");
        let proxy_source = include_str!("services/proxy.rs");
        let boundary = concat!(
            "reconcile_codex_catalog_from_provider_backup_",
            "without_provider_context"
        );
        assert!(
            config_source.contains(&format!("pub(crate) fn {boundary}(")),
            "provider-derived backup projection must have a named no-context boundary"
        );
        assert!(
            proxy_source.contains(&format!("codex_config::{boundary}(")),
            "provider-derived backup restore must call the named no-context boundary"
        );
        assert!(
            !config_source.contains(concat!(
                "pub fn prepare_codex_config_text_with_model_",
                "catalog("
            )),
            "ordinary public prepare must not hide an implicit None provider context"
        );
    }

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PreviewIpcArgsForContract {
        settings_config: Value,
        model: String,
        profile: CodexSubagentProfileConfig,
    }

    #[test]
    fn codex_subagent_preview_ipc_uses_camel_case_three_argument_contract_and_rejects_mismatch() {
        let args: PreviewIpcArgsForContract = serde_json::from_value(json!({
            "settingsConfig": {
                "modelCatalog": { "models": [{ "model": "DeepSeek-V4-Flash", "contextWindow": 1000000 }] },
                "codexRouting": {
                    "subagentV2": { "selectionPolicy": "balanced" },
                    "routes": [{
                        "match": { "models": ["DeepSeek-V4-Flash"] },
                        "upstream": { "auth": { "source": "provider_config" } }
                    }]
                }
            },
            "model": "  deepseek-v4-pro  ",
            "profile": {
                "model": "DeepSeek-V4-Flash",
                "enabled": true,
                "questionnaire": {
                    "taskStrengths": ["repository_exploration"],
                    "optimization": "speed",
                    "writeScope": "read_only",
                    "preference": "eligible"
                },
                "reasoning": { "policy": "delegated" }
            }
        }))
        .expect("camelCase preview IPC request");
        let error = preview_codex_subagent_profile_with_context(
            args.settings_config,
            args.model,
            args.profile,
            None,
        )
        .expect_err("independent model/profile.model mismatch must be rejected");
        assert_eq!(error, "Profile model does not match the requested model");
    }

    #[test]
    fn codex_live_read_normalizes_only_invalid_unescaped_windows_notify_paths() {
        let invalid = concat!(
            "developer_instructions = \"\"\"\n",
            "notify = [\"C:\\\\Users\\\\inside\\\\instructions.exe\", \"turn-ended\"]\n",
            "\"\"\"\n",
            "notify = [\"C:\\Users\\sunda\\AppData\\Local\\OpenAI\\Codex\\runtimes\\cua_node\\bin\\codex-computer-use.exe\", \"turn-ended\"]\n",
            "model = \"gpt-5.5\"\n",
        );
        assert!(validate_config_toml(invalid).is_err());

        let normalized = normalize_codex_config_text_for_live_read(invalid)
            .expect("the generated Windows notify path should be recoverable");
        validate_config_toml(&normalized).expect("normalized live config must be valid TOML");
        assert!(normalized.contains(concat!(
            "notify = [\"C:\\\\Users\\\\sunda\\\\AppData\\\\Local\\\\OpenAI\\\\Codex",
            "\\\\runtimes\\\\cua_node\\\\bin\\\\codex-computer-use.exe\", \"turn-ended\"]"
        )));
        assert!(normalized
            .contains("notify = [\"C:\\\\Users\\\\inside\\\\instructions.exe\", \"turn-ended\"]"));

        let already_valid =
            "notify = [\"C:\\\\Users\\\\sunda\\\\codex-computer-use.exe\", \"turn-ended\"]\n";
        assert_eq!(
            normalize_codex_config_text_for_live_read(already_valid)
                .expect("valid config should pass through"),
            already_valid
        );
    }

    #[test]
    fn codex_live_read_recovers_desktop_rewritten_notify_inside_developer_instructions() {
        let invalid = concat!(
            "developer_instructions = \"\"\"\n",
            "notify = ['C:\\Users\\sunda\\AppData\\Local\\OpenAI\\Codex\\runtimes\\cua_node\\bin\\codex-computer-use.exe', \"turn-ended\"]\n",
            "Keep this user instruction.\n",
            "\"\"\"\n",
            "notify = [\"C:\\\\Users\\\\sunda\\\\codex-computer-use.exe\", \"turn-ended\"]\n",
        );
        assert!(validate_config_toml(invalid).is_err());

        let normalized = normalize_codex_config_text_for_live_read(invalid)
            .expect("Desktop-rewritten notify text inside instructions should be recoverable");
        let doc = normalized
            .parse::<DocumentMut>()
            .expect("recovered config should parse");
        assert_eq!(
            doc["developer_instructions"].as_str(),
            Some(concat!(
                "notify = ['C:\\Users\\sunda\\AppData\\Local\\OpenAI\\Codex\\runtimes\\cua_node\\bin\\codex-computer-use.exe', \"turn-ended\"]\n",
                "Keep this user instruction.\n",
            ))
        );
    }

    #[test]
    fn codex_live_read_repairs_unescaped_windows_project_basic_key() {
        let invalid = concat!(
            "model = \"gpt-5.6-sol\"\n",
            "[projects.\"C:\\Users\\sunda\\Documents\\LLMservice\"]\n",
            "trust_level = \"trusted\"\n",
        );
        assert!(validate_config_toml(invalid).is_err());

        let normalized = normalize_codex_config_text_for_live_read(invalid)
            .expect("the generated Windows project key should be recoverable");
        validate_config_toml(&normalized).expect("normalized live config must be valid TOML");
        let parsed: toml::Value = toml::from_str(&normalized).expect("parse normalized project");
        assert_eq!(
            parsed["projects"][r"C:\Users\sunda\Documents\LLMservice"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert!(normalized.contains(concat!(
            "[projects.\"C:\\\\Users\\\\sunda\\\\Documents\\\\LLMservice\"]"
        )));
    }

    #[test]
    #[serial]
    fn codex_atomic_write_repairs_unescaped_windows_project_basic_key() {
        let _home = TestHomeGuard::new();
        let invalid = concat!(
            "model = \"gpt-5.6-sol\"\n",
            "[projects.\"C:\\Users\\sunda\\Documents\\LLMservice\"]\n",
            "trust_level = \"trusted\"\n",
        );

        write_codex_live_config_atomic(Some(invalid))
            .expect("config-only restore should repair the project key before writing");
        let config_only = read_codex_config_text().expect("read config-only output");
        validate_config_toml(&config_only).expect("config-only output must stay valid");

        write_codex_live_atomic(&json!({"auth_mode": "chatgpt"}), Some(invalid))
            .expect("auth plus config restore should repair the project key before writing");
        let auth_and_config = read_codex_config_text().expect("read atomic output");
        let parsed: toml::Value =
            toml::from_str(&auth_and_config).expect("parse atomic write output");
        assert_eq!(
            parsed["projects"][r"C:\Users\sunda\Documents\LLMservice"]["trust_level"].as_str(),
            Some("trusted")
        );
    }

    #[test]
    #[serial]
    fn managed_codex_write_removes_only_the_retired_root_setting() {
        let _home = TestHomeGuard::new();
        let revision = format!("sha256-{}", "a".repeat(64));
        let original = format!(
            r#"{CODEX_EMPTY_CATALOG_REVISION_COMMENT} {revision}
# Preserve this comment above the removed key.
"disable_response_storag\u0065" = false # Retired
model_catalog_json = "external-models.json"
developer_instructions = '''disable_response_storage = true'''

[history]
persistence = "save-all"

[mcp_servers.example.env]
disable_response_storage = "literal environment variable"
"#
        );
        write_codex_live_config_atomic(Some(&original)).expect("publish native config");
        let published = read_codex_config_text().unwrap();
        assert_eq!(
            published,
            original.replace("\"disable_response_storag\\u0065\" = false # Retired\n", "")
        );
        let config: toml::Value = toml::from_str(&published).unwrap();
        assert!(config.get(RETIRED_CODEX_RESPONSE_STORAGE_KEY).is_none());
        assert_eq!(config["history"]["persistence"].as_str(), Some("save-all"));
        assert_eq!(
            config["mcp_servers"]["example"]["env"][RETIRED_CODEX_RESPONSE_STORAGE_KEY].as_str(),
            Some("literal environment variable")
        );
        assert_eq!(
            config["developer_instructions"].as_str(),
            Some("disable_response_storage = true")
        );
        assert_eq!(
            config["model_catalog_json"].as_str(),
            Some("external-models.json")
        );
        assert_eq!(
            codex_empty_catalog_revision_in_text(&published).as_deref(),
            Some(revision.as_str())
        );
        write_codex_live_config_atomic(Some(&published)).unwrap();
        assert_eq!(read_codex_config_text().unwrap(), published);
    }

    #[test]
    #[serial]
    fn reconcile_keeps_the_raw_rollback_snapshot_and_respects_external_edits() {
        let _home = TestHomeGuard::new();
        let original = "disable_response_storage = true\n[history]\npersistence = \"none\"\n";
        write_text_file(&get_codex_config_path(), original).unwrap();

        let untouched = reconcile_codex_live_config_if(|_| Ok(None)).unwrap();
        assert_eq!(untouched, original, "a skipped write is not a migration");
        let published = reconcile_codex_live_config_atomic(|live| Ok(live.to_string())).unwrap();
        let config: toml::Value = toml::from_str(&published).unwrap();
        assert!(config.get(RETIRED_CODEX_RESPONSE_STORAGE_KEY).is_none());
        assert_eq!(config["history"]["persistence"].as_str(), Some("none"));

        rollback_codex_live_config(&published, original).expect("restore original bytes");
        assert_eq!(read_codex_config_text().unwrap(), original);

        let external = "[history]\npersistence = \"save-all\"\n";
        write_text_file(&get_codex_config_path(), external).unwrap();
        assert!(rollback_codex_live_config(&published, original).is_err());
        assert_eq!(read_codex_config_text().unwrap(), external);
    }

    #[test]
    #[serial]
    fn reconciled_live_writer_retries_from_the_latest_external_snapshot() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some("[user]\nvalue = \"before\"\n"))
            .expect("seed live config");
        set_test_codex_reconcile_mutations(vec![b"[user]\nvalue = \"external\"\n".to_vec()]);

        reconcile_codex_live_config_atomic(|live| {
            let mut doc = live
                .parse::<DocumentMut>()
                .map_err(|error| AppError::Config(error.to_string()))?;
            doc["managed"]["enabled"] = toml_edit::value(true);
            Ok(doc.to_string())
        })
        .expect("writer should rebuild from the external snapshot");

        let written = read_codex_config_text().expect("read reconciled config");
        assert!(written.contains("value = \"external\""));
        let parsed: toml::Value = toml::from_str(&written).expect("parse reconciled config");
        assert_eq!(parsed["managed"]["enabled"].as_bool(), Some(true));
    }

    #[test]
    #[serial]
    fn reconcile_fixture_mutations_only_apply_to_the_registered_config_path() {
        let _home = TestHomeGuard::new();
        let fixture_path = get_codex_config_path();
        let other_home = tempfile::tempdir().expect("create another test home");
        let other_path = other_home.path().join("config.toml");
        let original = "model = \"initial\"\n";
        let external_edit = b"model = \"external\"\n";
        write_codex_live_config_atomic(Some(original)).expect("seed fixture config");
        fs::write(&other_path, original).expect("seed other config");
        set_test_codex_reconcile_mutations(vec![external_edit.to_vec()]);

        apply_test_codex_reconcile_mutation(&other_path).expect("check other config");
        assert_eq!(fs::read_to_string(&other_path).unwrap(), original);
        apply_test_codex_reconcile_mutation(&fixture_path).expect("inject external fixture edit");
        assert_eq!(fs::read(&fixture_path).unwrap(), external_edit);
    }

    #[test]
    #[serial]
    fn official_auth_config_writer_retries_from_the_latest_external_snapshot() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some("[user]\nvalue = \"before\"\n"))
            .expect("seed live config");
        set_test_codex_reconcile_mutations(vec![b"[user]\nvalue = \"external\"\n".to_vec()]);
        let auth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "current-access",
                "refresh_token": "current-refresh"
            }
        });

        write_codex_live_for_provider(
            Some("official"),
            &auth,
            Some("model_provider = \"openai\"\nmodel = \"gpt-5.5\"\n"),
        )
        .expect("write official auth and config");

        let written = read_codex_config_text().expect("read reconciled config");
        assert!(written.contains("value = \"external\""));
        assert!(written.contains("model_provider = \"openai\""));
        let written_auth: Value =
            crate::config::read_json_file(&get_codex_auth_path()).expect("read auth");
        assert_eq!(written_auth, auth);
    }

    #[test]
    fn codex_subagent_v2_missing_fixed_reasoning_field_reports_specific_code() {
        let error = parse_persisted_subagent_v2(&json!({
            "schemaVersion": 2,
            "selectionPolicy": "balanced",
            "profiles": {
                "deepseek-v4-pro": {
                    "model": "deepseek-v4-pro",
                    "enabled": true,
                    "questionnaire": {
                        "taskStrengths": ["complex_debugging"],
                        "optimization": "quality",
                        "writeScope": "complex_changes",
                        "preference": "preferred"
                    }
                }
            }
        }))
        .expect_err("schema v2 profile without reasoning must be rejected");

        assert_eq!(
            public_codex_subagent_validation_code(&error),
            "missing_reasoning_policy"
        );
    }

    #[test]
    fn codex_subagent_v2_compile_marks_unmatched_and_disabled_declared_models_unroutable() {
        let settings = json!({
            "modelCatalog": { "models": [
                { "model": "unknown", "contextWindow": 1000 },
                { "model": "disabled-model", "contextWindow": 1000 }
            ] },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "subagentReasoningEffort": "profile",
                "subagentV2": {
                    "schemaVersion": 1,
                    "selectionPolicy": "balanced",
                    "profiles": {
                        "unknown": { "model": "unknown", "enabled": true, "questionnaire": { "taskStrengths": ["testing"], "optimization": "speed", "writeScope": "read_only", "preference": "eligible", "reasoningEffort": "auto" } },
                        "disabled": { "model": "disabled-model", "enabled": true, "questionnaire": { "taskStrengths": ["testing"], "optimization": "speed", "writeScope": "read_only", "preference": "eligible", "reasoningEffort": "auto" } }
                    }
                },
                "routes": [{
                    "id": "disabled",
                    "enabled": false,
                    "match": { "models": ["disabled-model"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }]
            }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let compilation = compile_configured_codex_subagent_roles(
            &settings,
            &specs,
            CodexSubagentVersion::V2,
            None,
        )
        .expect("compile controlled unroutable profiles")
        .expect("configured compiler selected");
        assert!(
            compilation.output.generated_roles.is_empty(),
            "catalog presence alone must not make a model routable"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_real_sync_honors_overrides_and_declared_user_name() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let user_path = agents_dir.join("reviewer-file.toml");
        let user_content = "name = \"flash-role\"\nmodel = \"user-model\"\n";
        std::fs::write(&user_path, user_content).expect("seed differently named user role");
        let stale = agents_dir.join("stale.toml");
        std::fs::write(
            &stale,
            format!(
                "{CC_SWITCH_MANAGED_AGENT_MARKER}\n\
                 name = \"stale\"\n\
                 model = \"old\"\n\
                 model_provider = \"codex_model_router_v2\"\n"
            ),
        )
        .expect("seed stale managed role");
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "subagentReasoningEffort": "profile",
                "subagentV2": {
                    "schemaVersion": 1,
                    "selectionPolicy": "balanced",
                    "profiles": {
                        "deepseek-v4-flash": {
                            "model": "DeepSeek-V4-Flash",
                            "enabled": true,
                            "questionnaire": { "taskStrengths": ["repository_exploration"], "optimization": "quality", "writeScope": "bounded_changes", "preference": "preferred", "reasoningEffort": "auto" },
                            "overrides": { "roleName": "flash-role", "description": "Filesystem description.", "modelReasoningEffort": "xhigh" }
                        }
                    }
                },
                "routes": [{ "id": "flash", "match": { "models": ["DeepSeek-V4-Flash"] }, "upstream": { "auth": { "source": "provider_config" } } }]
            }
        });
        let specs = vec![CodexCatalogModelSpec {
            model: "DeepSeek-V4-Flash".to_string(),
            upstream_model: None,
            display_name: "Flash".to_string(),
            context_window: 1_000_000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: Some(deepseek_reasoning_capability()),
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];

        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("real configured filesystem sync");

        assert_eq!(
            std::fs::read_to_string(&user_path).expect("read user file"),
            user_content
        );
        let managed = std::fs::read_to_string(agents_dir.join("ccswitch-flash-role.toml"))
            .expect("declared user name must force managed fallback");
        assert!(managed.contains("Filesystem description."));
        assert!(managed.contains("model_reasoning_effort = \"xhigh\""));
        assert!(
            !stale.exists(),
            "stale managed roles are pruned by the real sync path"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_sync_never_overwrites_user_toml_with_marker_only_in_its_body() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create isolated agents dir");
        let path = agents_dir.join("deepseek-flash.toml");
        let user_content = format!(
            "name = \"deepseek-flash\"\n\
             description = \"User authored role\"\n\
             developer_instructions = \"\"\"\n\
             This prose mentions {CC_SWITCH_MANAGED_AGENT_MARKER}\n\
             but the file is not owned by CCSwitchMulti.\n\
             \"\"\"\n\
             model = \"deepseek-v4-flash\"\n\
             model_provider = \"user-provider\"\n"
        );
        std::fs::write(&path, &user_content).expect("seed user-authored same-name role");

        sync_codex_managed_agent_files(
            &[review_codex_catalog_spec("deepseek-v4-flash")],
            CodexSubagentVersion::V2,
        )
        .expect("sync without taking ownership of user content");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read preserved user role"),
            user_content,
            "a marker substring in the TOML body is not a provenance header"
        );
        assert!(
            agents_dir.join("ccswitch-deepseek-flash.toml").exists(),
            "managed output must use a fallback path when the requested path is user-owned"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_prune_never_deletes_user_toml_with_marker_only_in_its_body() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create isolated agents dir");
        let path = agents_dir.join("user-not-managed.toml");
        let user_content = format!(
            "name = \"user-not-managed\"\n\
             description = \"A user note containing {CC_SWITCH_MANAGED_AGENT_MARKER}\"\n\
             model = \"user-model\"\n"
        );
        std::fs::write(&path, &user_content).expect("seed user role with marker substring");

        prune_stale_codex_managed_agent_files(&agents_dir, &HashSet::new(), &mut Vec::new())
            .expect("prune only genuinely managed roles");

        assert_eq!(
            std::fs::read_to_string(&path).expect("user file must survive prune"),
            user_content
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_sync_does_not_infer_legacy_ownership_from_provider_and_model_match() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create isolated agents dir");
        let path = agents_dir.join("deepseek-flash.toml");
        let user_content = "name = \"deepseek-flash\"\n\
                            description = \"User authored matching model\"\n\
                            model = \"deepseek-v4-flash\"\n\
                            model_provider = \"codex_model_router\"\n";
        std::fs::write(&path, user_content).expect("seed legacy-looking user role");

        sync_codex_managed_agent_files(
            &[review_codex_catalog_spec("deepseek-v4-flash")],
            CodexSubagentVersion::V2,
        )
        .expect("sync must preserve an unmarked user file");

        assert_eq!(
            std::fs::read_to_string(&path).expect("read preserved matching user role"),
            user_content,
            "provider/model equality alone is not proof of legacy CCSwitchMulti ownership"
        );
        let fallback = agents_dir.join("ccswitch-deepseek-flash.toml");
        assert!(
            fallback.exists(),
            "managed role must move to a fallback path"
        );
        assert!(std::fs::read_to_string(fallback)
            .expect("read fallback managed role")
            .starts_with(CC_SWITCH_MANAGED_AGENT_MARKER));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_real_sync_rewrites_managed_output_for_changed_settings() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let user_path = agents_dir.join("user.toml");
        let user_content = "name = \"user\"\nmodel = \"custom\"\n";
        std::fs::write(&user_path, user_content).expect("seed user role");
        let specs = vec![CodexCatalogModelSpec {
            model: "DeepSeek-V4-Flash".to_string(),
            upstream_model: None,
            display_name: "Flash".to_string(),
            context_window: 1000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning:
                crate::proxy::providers::codex_reasoning::builtin_reasoning_capability_for_model(
                    "deepseek-v4-flash",
                ),
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let make_settings = |description: &str| {
            json!({
                "codexRouting": {
                    "enabled": true,
                    "subagentV2": { "schemaVersion": 1, "profiles": { "deepseek-v4-flash": {
                        "model": "DeepSeek-V4-Flash", "enabled": true,
                        "questionnaire": { "taskStrengths": ["testing"], "optimization": "speed", "writeScope": "read_only", "preference": "eligible", "reasoningEffort": "auto" },
                        "overrides": { "description": description }
                    }}},
                    "routes": [{ "match": { "models": ["DeepSeek-V4-Flash"] }, "upstream": { "auth": { "source": "provider_config" } } }]
                }
            })
        };
        let first_settings = make_settings("First filesystem config.");
        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &first_settings,
            None,
        )
        .expect("first sync");
        let path = agents_dir.join("deepseek-v4-flash.toml");
        let first = std::fs::read_to_string(&path).expect("first managed role");
        let second_settings = make_settings("Second filesystem config.");

        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &second_settings,
            None,
        )
        .expect("second sync with changed settings");
        let second = std::fs::read_to_string(&path).expect("rewritten managed role");
        assert_ne!(first, second);
        assert!(second.contains("Second filesystem config."));
        assert_eq!(
            std::fs::read_to_string(&user_path).expect("read user role after changed V2 sync"),
            user_content
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_same_retained_settings_survive_v1_cleanup_and_v2_restore() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let user_path = agents_dir.join("user.toml");
        let user_content = "name = \"user\"\nmodel = \"custom\"\n";
        std::fs::write(&user_path, user_content).expect("seed user role");
        let specs = vec![CodexCatalogModelSpec {
            model: "DeepSeek-V4-Flash".to_string(),
            upstream_model: None,
            display_name: "Flash".to_string(),
            context_window: 1000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning:
                crate::proxy::providers::codex_reasoning::builtin_reasoning_capability_for_model(
                    "deepseek-v4-flash",
                ),
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let persisted_settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentReasoningEffort": "profile",
                "subagentV2": { "schemaVersion": 1, "profiles": { "deepseek-v4-flash": {
                    "model": "DeepSeek-V4-Flash", "enabled": true,
                    "questionnaire": { "taskStrengths": ["testing"], "optimization": "speed", "writeScope": "read_only", "preference": "eligible", "reasoningEffort": "auto" },
                    "overrides": { "description": "Preserved config." }
                }}},
                "routes": [{ "match": { "models": ["DeepSeek-V4-Flash"] }, "upstream": { "auth": { "source": "provider_config" } } }]
            }
        });
        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &persisted_settings,
            None,
        )
        .expect("initial V2 sync from retained settings");
        let path = agents_dir.join("deepseek-v4-flash.toml");
        let first = std::fs::read_to_string(&path).expect("initial managed role");
        assert!(first.contains("Preserved config."));
        assert!(!first.contains("model_reasoning_effort"));

        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V1,
            &persisted_settings,
            None,
        )
        .expect("V1 cleanup using retained settings");
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(&user_path).expect("read user role after V1 cleanup"),
            user_content
        );

        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &persisted_settings,
            None,
        )
        .expect("V2 restore after V1");
        let restored = std::fs::read_to_string(&path).expect("restored managed role");
        assert!(restored.contains("Preserved config."));
        assert!(!restored.contains("model_reasoning_effort"));
        assert_eq!(
            std::fs::read_to_string(&user_path).expect("read user role after V2 restore"),
            user_content
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_catalog_disappearance_and_alias_change_preserve_canonical_profile() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let canonical_model = "vendor/canonical-model";
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "subagentV2": { "schemaVersion": 1, "profiles": { (canonical_model): {
                    "model": canonical_model,
                    "enabled": true,
                    "questionnaire": { "taskStrengths": ["testing"], "optimization": "quality", "writeScope": "bounded_changes", "preference": "preferred", "reasoningEffort": "auto" },
                    "overrides": { "roleName": "stable-role", "description": "Persisted questionnaire override." }
                }}},
                "routes": [{ "match": { "models": [canonical_model] }, "upstream": { "auth": { "source": "provider_config" } } }]
            }
        });
        let spec = |display_name: &str| CodexCatalogModelSpec {
            model: canonical_model.to_string(),
            upstream_model: None,
            display_name: display_name.to_string(),
            context_window: 262_144,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };
        let path = agents_dir.join("stable-role.toml");

        sync_codex_managed_agent_files_with_settings(
            &[spec("Old visible alias")],
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("initial catalog sync");
        assert!(path.exists());

        sync_codex_managed_agent_files_with_settings(
            &[],
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("catalog model temporarily absent");
        assert!(!path.exists());
        // This renderer does not own persistence. Reusing the same retained settings
        // proves filesystem/compiler restoration; DAO interleaving tests cover storage survival.
        sync_codex_managed_agent_files_with_settings(
            &[spec("Renamed visible alias")],
            CodexSubagentVersion::V2,
            &settings,
            None,
        )
        .expect("catalog model restored under a new visible alias");
        let restored = std::fs::read_to_string(&path).expect("restored canonical role");
        assert!(restored.contains(&format!("model = \"{canonical_model}\"")));
        assert!(restored.contains("Persisted questionnaire override."));
        assert!(!restored.contains("model_reasoning_effort"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_invalid_user_toml_still_reserves_its_filename_stem() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        std::fs::write(agents_dir.join("Invalid-Role.toml"), "name = [")
            .expect("seed invalid user TOML");
        let occupied = occupied_user_codex_agent_names(&agents_dir).expect("scan user agents");
        assert!(occupied
            .iter()
            .any(|name| name.eq_ignore_ascii_case("invalid-role")));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_v2_missing_config_uses_real_legacy_filesystem_sync() {
        let _guard = TestHomeGuard::new();
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        sync_codex_managed_agent_files_with_settings(
            &specs,
            CodexSubagentVersion::V2,
            &json!({"codexRouting": {"enabled": true}}),
            None,
        )
        .expect("legacy filesystem sync");
        let role = std::fs::read_to_string(get_codex_agents_dir().join("qwen-local.toml"))
            .expect("legacy managed role");
        assert!(role.contains(CC_SWITCH_MANAGED_AGENT_MARKER));
        assert!(role.contains(
            "Low-cost Qwen worker for read-heavy exploration, summaries, and bounded helper tasks."
        ));
    }

    use serial_test::serial;

    #[test]
    fn managed_codex_retry_budget_preserves_codex_stream_recovery() {
        assert_eq!(CODEX_MANAGED_REQUEST_MAX_RETRIES, 2);
        assert_eq!(CODEX_MANAGED_STREAM_MAX_RETRIES, 5);
    }

    #[test]
    fn force_builtin_openai_preserves_global_config_and_removes_provider_fields() {
        let live = r#"model = "third-party-model"
model_provider = "custom"
openai_base_url = "http://127.0.0.1:15721/v1"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"
model_catalog_json = "cc-switch-model-catalog.json"

[model_providers.custom]
name = "CCSwitchMulti"
base_url = "http://127.0.0.1:15721/v1"

[mcp_servers.memory]
command = "memory-server"

[projects.'C:\repo']
trust_level = "trusted"
"#;

        let restored = force_builtin_openai_provider_in_config_text(live).expect("restore openai");
        let restored_doc = restored
            .parse::<DocumentMut>()
            .expect("parse restored config");

        assert!(restored.contains("model_provider = \"openai\""));
        assert!(restored.contains("[mcp_servers.memory]"));
        assert!(restored_doc
            .get("projects")
            .and_then(|projects| projects.get(r"C:\repo"))
            .is_some());
        assert!(!restored.contains("third-party-model"));
        assert!(!restored.contains("127.0.0.1:15721"));
        assert!(restored_doc.get("base_url").is_none());
        assert!(restored_doc.get("wire_api").is_none());
        assert!(!restored.contains("experimental_bearer_token"));
        assert!(!restored.contains("model_catalog_json"));
        assert!(!restored.contains("[model_providers.custom]"));
    }

    /// 测试专用的临时 Codex home，避免读写用户真实 `~/.codex`。
    struct TestHomeGuard {
        _dir: tempfile::TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TestHomeGuard {
        /// 创建隔离 home 并暂时覆盖环境变量，Drop 时自动恢复现场。
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp home");
            let original_home = std::env::var("HOME").ok();
            let original_userprofile = std::env::var("USERPROFILE").ok();
            let original_test_home = std::env::var("CC_SWITCH_TEST_HOME").ok();

            std::env::set_var("HOME", dir.path());
            std::env::set_var("USERPROFILE", dir.path());
            std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());

            Self {
                _dir: dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TestHomeGuard {
        /// 释放测试 home 时恢复环境变量，避免串扰后续串行或并行测试。
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.original_userprofile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
            match &self.original_test_home {
                Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
                None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    /// 写入一份带官方 client_version 的模型缓存，模拟 Codex 已经启动过的环境。
    fn seed_codex_models_cache(models: Value) {
        seed_codex_models_cache_at(&get_codex_models_cache_path(), models);
    }

    fn seed_codex_models_cache_at(cache_path: &Path, models: Value) {
        write_json_file(
            cache_path,
            &json!({
                "fetched_at": "2026-06-01T00:00:00.000000000Z",
                "etag": "official-cache",
                "client_version": "0.140.0",
                "models": models,
            }),
        )
        .expect("seed models cache");
    }

    fn official_models_test_paths(home: &Path) -> OfficialModelsPaths {
        OfficialModelsPaths {
            codex_home: home.join(".codex"),
            public: home.join(CODEX_PUBLIC_OFFICIAL_MODELS_CACHE_FILENAME),
        }
    }

    #[test]
    fn official_model_snapshot_reuses_one_merge_per_revision_and_respects_ownership() {
        let home = tempfile::tempdir().expect("create official model fixture home");
        let paths = official_models_test_paths(home.path());
        let other_paths = official_models_test_paths(&home.path().join("other"));
        let local_path = paths.codex_home.join(CODEX_MODELS_CACHE_FILENAME);
        let backup_path = paths.codex_home.join(CODEX_MODELS_CACHE_BACKUP_FILENAME);
        let mut cache = Vec::new();
        let mut snapshot = || load_official_models_snapshot(&mut cache, || paths.clone());
        let local = "snapshot-local-a";
        let rewritten = "snapshot-local-b";
        let backup = "snapshot-backup";
        let public = "snapshot-public";
        let contains = |models: &[Value], slug: &str| {
            models
                .iter()
                .any(|model| model["slug"].as_str() == Some(slug))
        };
        let merges = || OFFICIAL_MODELS_MERGES.with(std::cell::Cell::get);

        seed_codex_models_cache_at(&local_path, json!([{ "slug": local }]));
        let before = merges();
        let (revision, initial) = snapshot();
        let initial = initial.expect("initial snapshot");
        assert!(revision.is_some());
        assert!(contains(&initial, local));
        for _ in 0..10 {
            let (warm_revision, warm_snapshot) = snapshot();
            let warm_snapshot = warm_snapshot.expect("warm snapshot");
            assert_eq!(warm_revision, revision);
            assert!(Arc::ptr_eq(&warm_snapshot, &initial));
        }
        assert_eq!(merges() - before, 1);

        let last_modified =
            filetime::FileTime::from_last_modification_time(&local_path.metadata().unwrap());
        let contents = fs::read_to_string(&local_path).unwrap();
        let rewritten_contents = contents.replace(local, rewritten);
        assert_eq!(contents.len(), rewritten_contents.len());
        fs::write(&local_path, rewritten_contents).unwrap();
        filetime::set_file_mtime(&local_path, last_modified).unwrap();
        let (rewritten_revision, updated) = snapshot();
        let updated = updated.expect("rewritten snapshot");
        assert_ne!(rewritten_revision, revision);
        assert!(contains(&updated, rewritten));
        assert!(!contains(&updated, local));
        assert_eq!(merges() - before, 2);

        write_json_file(
            &backup_path,
            &json!({ "etag": "original", "models": [{ "slug": backup }] }),
        )
        .expect("seed trusted backup");
        write_json_file(
            &local_path,
            &json!({
                "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
                "models": [{ "slug": rewritten }],
            }),
        )
        .expect("simulate managed catalog");
        let (managed_revision, managed) = snapshot();
        let managed = managed.expect("managed snapshot");
        assert_ne!(managed_revision, rewritten_revision);
        assert!(contains(&managed, backup));
        assert!(!contains(&managed, rewritten));
        assert_eq!(merges() - before, 3);

        write_json_file(&paths.public, &json!({ "models": [{ "slug": public }] }))
            .expect("store public model");
        let (public_revision, refreshed) = snapshot();
        let refreshed = refreshed.expect("refreshed snapshot");
        assert_ne!(public_revision, managed_revision);
        assert!(contains(&refreshed, public));
        assert!(contains(&refreshed, backup));
        assert_eq!(merges() - before, 4);

        let (other_revision, other) =
            load_official_models_snapshot(&mut cache, || other_paths.clone());
        let other = other.expect("packaged snapshot for empty profile");
        assert!(other_revision.is_some());
        assert_ne!(other_revision, public_revision);
        for slug in [local, rewritten, backup, public] {
            assert!(!contains(&other, slug));
        }
        assert_eq!(merges() - before, 5);
    }

    #[test]
    fn official_model_snapshot_reuses_each_isolated_home_after_switching() {
        let home = tempfile::tempdir().expect("create official model fixture home");
        let first_paths = official_models_test_paths(home.path());
        let second_paths = official_models_test_paths(&home.path().join("other"));
        let mut cache = Vec::new();
        let first_slug = "snapshot-switch-first";
        seed_codex_models_cache_at(
            &first_paths.codex_home.join(CODEX_MODELS_CACHE_FILENAME),
            json!([{ "slug": first_slug }]),
        );
        let merges = || OFFICIAL_MODELS_MERGES.with(std::cell::Cell::get);
        let before = merges();
        let first_snapshot = load_official_models_snapshot(&mut cache, || first_paths.clone())
            .1
            .expect("first snapshot");
        assert!(first_snapshot
            .iter()
            .any(|model| model["slug"].as_str() == Some(first_slug)));
        assert_eq!(merges() - before, 1);

        let second_slug = "snapshot-switch-second";
        seed_codex_models_cache_at(
            &second_paths.codex_home.join(CODEX_MODELS_CACHE_FILENAME),
            json!([{ "slug": second_slug }]),
        );
        let second_snapshot = load_official_models_snapshot(&mut cache, || second_paths.clone())
            .1
            .expect("second snapshot");
        assert!(second_snapshot
            .iter()
            .any(|model| model["slug"].as_str() == Some(second_slug)));
        assert_eq!(merges() - before, 2);

        let first_again = load_official_models_snapshot(&mut cache, || first_paths.clone())
            .1
            .expect("reused first snapshot");
        assert!(Arc::ptr_eq(&first_snapshot, &first_again));
        assert!(first_again
            .iter()
            .any(|model| model["slug"].as_str() == Some(first_slug)));
        assert_eq!(merges() - before, 2);
    }

    #[test]
    fn public_catalog_change_detection_ignores_model_order_but_not_metadata() {
        let original = [
            json!({"slug": "gpt-6-sol", "supported_reasoning_levels": ["low", "max"]}),
            json!({"slug": "gpt-6-luna", "context_window": 128000}),
        ];
        let reordered = [original[1].clone(), original[0].clone()];
        let changed = [
            json!({"slug": "gpt-6-sol", "supported_reasoning_levels": ["low", "max", "ultra"]}),
            original[1].clone(),
        ];

        assert!(!public_catalog_models_changed(&original, &reordered));
        assert!(public_catalog_models_changed(&original, &changed));
    }

    #[test]
    fn public_catalog_change_detection_preserves_overlay_order_within_a_model() {
        let first = json!({"slug": "gpt-test", "context_window": 32000});
        let last = json!({"model": " GPT-TEST ", "context_window": 64000});
        let other = json!({"id": "gpt-other", "context_window": 128000});
        let original = [first.clone(), other.clone(), last.clone()];
        let reordered = [other.clone(), first.clone(), last.clone()];
        let changed = [last, other, first];

        assert!(!public_catalog_models_changed(&original, &reordered));
        assert!(public_catalog_models_changed(&original, &changed));
        let project = |models: &[Value]| {
            official_models_with_bundled_fallback(None, None, None, Some(models), None).unwrap()[0]
                ["context_window"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(project(&original), 64000);
        assert_eq!(project(&changed), 32000);
    }

    #[test]
    #[serial]
    fn storing_changed_public_official_catalog_reports_change_and_persists_new_metadata() {
        let _home = TestHomeGuard::new();
        let initial = vec![json!({
            "slug": "gpt-6-sol",
            "supported_reasoning_levels": ["low", "max"]
        })];
        let (changed, _) =
            store_codex_public_official_models_cache(&initial).expect("store initial catalog");
        assert!(changed);

        let updated = vec![json!({
            "slug": "gpt-6-sol",
            "supported_reasoning_levels": ["low", "max", "ultra"]
        })];
        let (changed, _) =
            store_codex_public_official_models_cache(&updated).expect("store updated catalog");
        assert!(changed);
        let (changed, fetched_at) =
            store_codex_public_official_models_cache(&updated).expect("store unchanged catalog");
        assert!(!changed);

        let persisted = read_official_model_cache(&codex_public_official_models_cache_path())
            .expect("read public catalog")
            .expect("public catalog exists");
        assert_eq!(persisted["models"], json!(updated));
        assert_eq!(persisted["fetched_at"], json!(fetched_at));
    }

    /// 注入一次性的官方 OAuth 模型上下文覆盖值，供缺缓存场景的单测使用。
    fn seed_test_codex_oauth_context_windows(windows: &[(&str, u64)]) {
        let override_path = get_codex_config_dir().join("test-codex-oauth-context-windows.json");
        std::fs::create_dir_all(override_path.parent().expect("override parent"))
            .expect("create override parent");
        write_json_file(
            &override_path,
            &Value::Object(
                windows
                    .iter()
                    .map(|(model, context_window)| {
                        (model.to_string(), Value::Number((*context_window).into()))
                    })
                    .collect(),
            ),
        )
        .expect("seed oauth context override");
    }
    use serde_json::json;

    #[test]
    fn catalog_tool_profile_from_api_format() {
        assert_eq!(
            CodexCatalogToolProfile::from_api_format(Some("anthropic")),
            CodexCatalogToolProfile::Anthropic
        );
        assert_eq!(
            CodexCatalogToolProfile::from_api_format(Some("openai_responses")),
            CodexCatalogToolProfile::NativeResponses
        );
        assert_eq!(
            CodexCatalogToolProfile::from_api_format(Some("openai_chat")),
            CodexCatalogToolProfile::ProxyChat
        );
        assert_eq!(
            CodexCatalogToolProfile::from_api_format(None),
            CodexCatalogToolProfile::ProxyChat
        );
    }

    #[test]
    fn native_web_search_vendor_hosts_are_label_bounded() {
        assert_eq!(codex_url_host("api.z.ai").as_deref(), Some("api.z.ai"));

        let config = |base_url: &str| {
            format!(
                "model = \"gpt-5.5\"\nmodel_provider = \"custom\"\n\n[model_providers.custom]\nname = \"Custom\"\nbase_url = \"{base_url}\"\nwire_api = \"responses\"\n"
            )
        };

        for base_url in ["https://open.bigmodel.cn/api/v1", "https://api.z.ai/api/v1"] {
            assert!(
                codex_native_gateway_rejects_web_search(&config(base_url)),
                "{base_url}"
            );
        }
        for base_url in [
            "https://api.xyz.ai/api/v1",
            "https://viz.ai/api/v1",
            "https://z.ai.example.com/api/v1",
            "https://notbigmodel.cn/api/v1",
        ] {
            assert!(
                !codex_native_gateway_rejects_web_search(&config(base_url)),
                "{base_url}"
            );
        }
    }

    #[test]
    fn native_web_search_toggle_projects_live_disabled_and_default() {
        let config = "model = \"gpt-6.1-sol\"\nweb_search = \"cached\"\n";
        for (toggle, unsupported, expected) in [
            (Some(true), false, "live"),
            (Some(false), false, "disabled"),
            (None, false, "live"),
            (Some(true), true, "disabled"),
        ] {
            let settings = toggle.map_or_else(
                || json!({}),
                |enabled| json!({"hostedTools":{"webSearch":{"enabled":enabled}}}),
            );
            let projected =
                set_codex_native_web_search_field(config, &settings, unsupported).unwrap();
            let doc: toml::Value = toml::from_str(&projected).unwrap();
            assert_eq!(doc["web_search"].as_str(), Some(expected));
            assert_eq!(doc["model"].as_str(), Some("gpt-6.1-sol"));
            assert_eq!(
                set_codex_native_web_search_field(&projected, &settings, unsupported).unwrap(),
                projected
            );
        }
    }

    #[test]
    #[serial]
    fn native_web_search_toggle_is_applied_by_catalog_projection() {
        let _home = TestHomeGuard::new();
        let config = "model = \"gpt-6.1-sol\"\nmodel_provider = \"custom\"\nweb_search = \"cached\"\n\n[model_providers.custom]\nbase_url = \"https://example.org/v1\"\nwire_api = \"responses\"\n";
        for with_catalog in [false, true] {
            for enabled in [false, true] {
                for profile in [
                    CodexCatalogToolProfile::NativeResponses,
                    CodexCatalogToolProfile::ProxyChat,
                    CodexCatalogToolProfile::Anthropic,
                ] {
                    let mut settings = json!({"hostedTools":{"webSearch":{"enabled":enabled}}});
                    if with_catalog {
                        settings["modelCatalog"] = json!({"models":[{"model":"gpt-6.1-sol"}]});
                    }
                    let prepared =
                        prepare_codex_config_text_with_model_catalog_without_provider_context(
                            &settings, config, profile,
                        )
                        .unwrap();
                    let doc: toml::Value = toml::from_str(&prepared).unwrap();
                    let expected = if enabled && profile != CodexCatalogToolProfile::Anthropic {
                        "live"
                    } else {
                        "disabled"
                    };
                    assert_eq!(doc["web_search"].as_str(), Some(expected));
                    let unsupported_config = config.replace("example.org", "api.z.ai");
                    let prepared =
                        prepare_codex_config_text_with_model_catalog_without_provider_context(
                            &settings,
                            &unsupported_config,
                            CodexCatalogToolProfile::NativeResponses,
                        )
                        .unwrap();
                    let doc: toml::Value = toml::from_str(&prepared).unwrap();
                    assert_eq!(doc["web_search"].as_str(), Some("disabled"));
                }
            }
        }
    }

    #[test]
    fn unified_session_bucket_injects_for_empty_official_config() {
        let injected = inject_codex_unified_session_bucket("").expect("inject");
        let doc: toml::Table = toml::from_str(&injected).expect("parse injected config");

        assert_eq!(
            doc.get("model_provider").and_then(|v| v.as_str()),
            Some(CC_SWITCH_CODEX_MODEL_PROVIDER_ID)
        );
        let custom = doc["model_providers"][CC_SWITCH_CODEX_MODEL_PROVIDER_ID]
            .as_table()
            .expect("custom provider table");
        assert_eq!(custom.get("name").and_then(|v| v.as_str()), Some("OpenAI"));
        assert_eq!(
            custom.get("requires_openai_auth").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            custom.get("supports_websockets").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            custom.get("wire_api").and_then(|v| v.as_str()),
            Some("responses")
        );
        assert_eq!(
            custom
                .get("request_max_retries")
                .and_then(|v| v.as_integer()),
            Some(CODEX_MANAGED_REQUEST_MAX_RETRIES as i64)
        );
        assert_eq!(
            custom
                .get("stream_max_retries")
                .and_then(|v| v.as_integer()),
            Some(CODEX_MANAGED_STREAM_MAX_RETRIES as i64)
        );
    }

    #[test]
    fn official_proxy_route_uses_native_auth_and_local_responses_provider() {
        let input = r#"model = "gpt-5.4"
experimental_bearer_token = "PROXY_MANAGED"

[mcp_servers.example]
command = "example"
"#;
        let output = apply_codex_official_proxy_route(input, "http://127.0.0.1:15721/v1")
            .expect("apply official proxy route");
        let doc: toml::Value = toml::from_str(&output).expect("parse output");

        assert_eq!(
            doc.get("model_provider").and_then(toml::Value::as_str),
            None,
            "unified history disabled uses Codex's built-in openai bucket"
        );
        assert!(doc.get("experimental_bearer_token").is_none());
        assert_eq!(
            doc.get("openai_base_url").and_then(toml::Value::as_str),
            Some("http://127.0.0.1:15721/v1"),
            "auto-restored historical openai threads must enter the local proxy before renderer compatibility loads"
        );
        assert!(
            doc.get("mcp_servers").is_some(),
            "unrelated config survives"
        );

        assert!(doc.get("model_providers").is_none());
        assert_eq!(
            doc["features"]["respect_system_proxy"].as_bool(),
            Some(true)
        );
        assert!(codex_config_has_official_proxy_route(&output));
    }

    #[test]
    #[serial]
    fn official_proxy_route_uses_shared_custom_bucket_when_history_is_unified() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let mut settings = crate::settings::get_settings();
        settings.unify_codex_session_history = true;
        crate::settings::update_settings(settings).expect("enable unified history");

        let output = apply_codex_official_proxy_route(
            "model = \"gpt-5.4\"\nopenai_base_url = \"https://old.example/v1\"\n",
            "http://127.0.0.1:15721/v1",
        )
        .expect("apply unified official proxy route");
        let doc: toml::Value = toml::from_str(&output).expect("parse output");

        assert_eq!(doc["model_provider"].as_str(), Some("custom"));
        assert!(doc.get("openai_base_url").is_none());
        assert_eq!(
            doc["model_providers"][CC_SWITCH_CODEX_MODEL_PROVIDER_ID]["base_url"].as_str(),
            Some("http://127.0.0.1:15721/v1")
        );
        assert_eq!(
            doc["model_providers"][CC_SWITCH_CODEX_MODEL_PROVIDER_ID]["requires_openai_auth"]
                .as_bool(),
            Some(true)
        );
    }

    #[test]
    fn official_proxy_route_can_leave_system_proxy_policy_disabled() {
        let output = apply_codex_official_proxy_route_with_system_proxy_policy(
            "[features]\nmulti_agent_v2 = true\n",
            "http://127.0.0.1:15721/v1",
            false,
        )
        .expect("apply official proxy route");
        let doc: toml::Value = toml::from_str(&output).expect("parse output");
        assert_eq!(doc["features"]["multi_agent_v2"].as_bool(), Some(true));
        assert!(doc["features"].get("respect_system_proxy").is_none());
    }

    #[test]
    fn official_proxy_route_cleanup_only_removes_owned_provider() {
        let projected =
            apply_codex_official_proxy_route("model = \"gpt-5.4\"\n", "http://127.0.0.1:15721/v1")
                .expect("project");
        let cleaned = remove_codex_official_proxy_route(&projected).expect("clean");
        let doc: toml::Value = toml::from_str(&cleaned).expect("parse cleaned");
        assert!(doc.get("model_provider").is_none());
        assert!(doc.get("openai_base_url").is_none());
        assert!(doc.get("model_providers").is_none());
        assert_eq!(
            doc.get("model").and_then(toml::Value::as_str),
            Some("gpt-5.4")
        );
    }

    #[test]
    fn official_proxy_route_rejects_non_table_model_providers_without_panicking() {
        for input in [
            "model_providers = 3\n",
            "[[model_providers]]\nname = \"broken\"\n",
        ] {
            let result = apply_codex_official_proxy_route(input, "http://127.0.0.1:15721/v1");
            assert!(result.is_err());
        }
    }

    #[test]
    fn official_proxy_route_normalizes_inline_tables_and_cleans_stale_placeholder() {
        let input = r#"model_provider = "rightcode"
model_providers = { rightcode = { name = "RightCode", experimental_bearer_token = "PROXY_MANAGED" } }
"#;
        let projected = apply_codex_official_proxy_route(input, "http://127.0.0.1:15721/v1")
            .expect("project inline provider table");
        let projected_doc: toml::Value = toml::from_str(&projected).expect("parse projected");
        assert!(projected_doc["model_providers"]["rightcode"]
            .get("experimental_bearer_token")
            .is_none());
        assert!(projected_doc["model_providers"]
            .get(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID)
            .is_none());

        let cleaned = remove_codex_official_proxy_route(&projected).expect("clean projected");
        let cleaned_doc: toml::Value = toml::from_str(&cleaned).expect("parse cleaned");
        assert!(cleaned_doc.get("model_provider").is_none());
        assert!(cleaned_doc["model_providers"].get("rightcode").is_some());
        assert!(cleaned_doc["model_providers"]
            .get(CC_SWITCH_CODEX_OFFICIAL_PROXY_PROVIDER_ID)
            .is_none());
    }

    #[test]
    fn unified_session_bucket_preserves_other_keys_and_explicit_routing() {
        let with_catalog = "model_catalog_json = \"cc-switch-model-catalog.json\"\n";
        let injected = inject_codex_unified_session_bucket(with_catalog).expect("inject");
        assert!(injected.contains("model_catalog_json"));
        assert!(injected.contains("model_provider = \"custom\""));

        // 用户显式指定过 model_provider 的官方配置不被覆盖
        let explicit = "model_provider = \"openai_https\"\n";
        let unchanged = inject_codex_unified_session_bucket(explicit).expect("inject");
        assert_eq!(unchanged, explicit);
    }

    #[test]
    fn unified_session_bucket_skips_conflicting_custom_table() {
        // 残留的非注入形态 custom 表：设置 model_provider 会把官方流量
        // 路由到表里的第三方端点，必须整体拒绝注入。
        let stale = r#"[model_providers.custom]
name = "Relay"
base_url = "https://relay.example/v1"
"#;
        let unchanged = inject_codex_unified_session_bucket(stale).expect("inject");
        assert_eq!(unchanged, stale);

        // 已是注入形态的 custom 表（如重复注入）则照常补上 model_provider
        let injected_once = inject_codex_unified_session_bucket("").expect("inject");
        let reinjected = inject_codex_unified_session_bucket(&injected_once).expect("re-inject");
        assert_eq!(reinjected, injected_once);
    }

    #[test]
    fn unified_session_bucket_strip_round_trips_injection() {
        let injected = inject_codex_unified_session_bucket("").expect("inject");
        let stripped = strip_codex_unified_session_bucket(&injected).expect("strip");
        assert_eq!(stripped.trim(), "");

        let with_catalog = "model_catalog_json = \"cc-switch-model-catalog.json\"\n";
        let injected = inject_codex_unified_session_bucket(with_catalog).expect("inject");
        let stripped = strip_codex_unified_session_bucket(&injected).expect("strip");
        assert_eq!(stripped, with_catalog);
    }

    #[test]
    fn unified_session_bucket_accepts_and_strips_legacy_four_field_table() {
        let legacy = r#"model_provider = "custom"

[model_providers.custom]
name = "OpenAI"
requires_openai_auth = true
supports_websockets = true
wire_api = "responses"
"#;

        let reinjected = inject_codex_unified_session_bucket(legacy).expect("re-inject legacy");
        assert_eq!(reinjected, legacy);

        let stripped = strip_codex_unified_session_bucket(legacy).expect("strip legacy");
        assert_eq!(stripped.trim(), "");
    }

    #[test]
    fn unified_session_bucket_strip_keeps_third_party_custom_entry() {
        // 第三方模板同样用 custom 路由，但条目带 base_url 等差异字段，
        // 形态不等于注入产物，必须原样保留。
        let third_party = r#"model_provider = "custom"

[model_providers.custom]
name = "Relay"
base_url = "https://relay.example/v1"
wire_api = "responses"
requires_openai_auth = true
"#;
        let untouched = strip_codex_unified_session_bucket(third_party).expect("strip");
        assert_eq!(untouched, third_party);
    }

    #[test]
    fn unified_session_bucket_strip_from_settings_only_touches_config() {
        let injected = inject_codex_unified_session_bucket("").expect("inject");
        let mut settings = json!({
            "auth": { "tokens": { "access_token": "secret" } },
            "config": injected,
        });
        strip_codex_unified_session_bucket_from_settings(&mut settings).expect("strip settings");
        assert_eq!(
            settings
                .get("config")
                .and_then(|v| v.as_str())
                .map(str::trim),
            Some("")
        );
        assert!(settings.pointer("/auth/tokens/access_token").is_some());
    }

    #[test]
    fn strip_mcp_servers_from_settings_removes_table_and_legacy_form() {
        let mut settings = json!({
            "auth": { "OPENAI_API_KEY": "sk-test" },
            "config": "# user comment\nmodel = \"gpt-5.5\"\n\n[mcp_servers.echo]\ntype = \"stdio\"\ncommand = \"echo\"\n\n[mcp.servers.legacy]\ncommand = \"noop\"\n",
        });
        strip_codex_mcp_servers_from_settings(&mut settings).expect("strip mcp");
        let config = settings
            .get("config")
            .and_then(|v| v.as_str())
            .expect("config text");
        assert!(!config.contains("mcp_servers"), "got: {config}");
        assert!(
            !config.contains("[mcp"),
            "legacy [mcp.servers] gone: {config}"
        );
        assert!(config.contains("# user comment"), "comments preserved");
        assert!(config.contains("model = \"gpt-5.5\""));
    }

    #[test]
    fn strip_mcp_servers_from_settings_is_noop_without_mcp() {
        let original = "# comment\nmodel = \"gpt-5.5\"\n";
        let mut settings = json!({
            "auth": {},
            "config": original,
        });
        strip_codex_mcp_servers_from_settings(&mut settings).expect("strip mcp");
        assert_eq!(
            settings.get("config").and_then(|v| v.as_str()),
            Some(original),
            "config text must be byte-identical when nothing is stripped"
        );
    }

    #[test]
    fn extract_base_url_prefers_active_provider_section() {
        let input = r#"model_provider = "azure"

[model_providers.azure]
base_url = "https://azure.example.com/v1"

[model_providers.other]
base_url = "https://other.example.com/v1"
"#;

        assert_eq!(
            extract_codex_base_url(input).as_deref(),
            Some("https://azure.example.com/v1")
        );
    }

    #[test]
    fn extract_base_url_falls_back_to_top_level_only() {
        let top_level = r#"base_url = "https://top-level.example.com/v1""#;
        assert_eq!(
            extract_codex_base_url(top_level).as_deref(),
            Some("https://top-level.example.com/v1")
        );
    }

    // Mirrors the frontend extractCodexBaseUrl: a non-active provider section
    // is never a credential source, whether the active provider points
    // elsewhere (e.g. the built-in "openai") or none is selected at all.
    #[test]
    fn extract_base_url_ignores_non_active_provider_sections() {
        let mismatched = r#"model_provider = "openai"

[model_providers.custom]
base_url = "https://leftover.example.com/v1"
"#;
        assert_eq!(extract_codex_base_url(mismatched), None);

        let no_active = r#"[model_providers.any]
base_url = "https://single.example.com/v1"
"#;
        assert_eq!(extract_codex_base_url(no_active), None);
    }

    #[test]
    fn prepare_provider_live_config_rejects_key_without_config() {
        let err = prepare_codex_provider_live_config(&json!({"OPENAI_API_KEY": "sk-test"}), "")
            .expect_err("empty config with API key should not truncate live config");

        assert!(
            err.to_string().contains("config.toml"),
            "error should explain missing config.toml, got: {err}"
        );
    }

    #[test]
    #[serial]
    fn third_party_live_write_preserves_existing_codex_oauth_auth() {
        let _home = TestHomeGuard::new();
        let live_oauth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "live-access",
                "refresh_token": "live-refresh"
            }
        });
        write_codex_live_atomic(
            &live_oauth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5.5"
"#,
            ),
        )
        .expect("seed live OAuth auth");

        write_codex_live_for_provider(
            Some("custom"),
            &json!({ "OPENAI_API_KEY": "third-party-key" }),
            Some(
                r#"model_provider = "rightcode"
model = "gpt-5.5"

[model_providers.rightcode]
name = "RightCode"
base_url = "https://rightcode.example/v1"
wire_api = "responses"
"#,
            ),
        )
        .expect("write third-party provider");

        let live_auth: Value =
            crate::config::read_json_file(&get_codex_auth_path()).expect("read live auth");
        assert_eq!(
            live_auth, live_oauth,
            "third-party provider switches must not overwrite Codex OAuth auth.json"
        );

        let live_config = read_codex_config_text().expect("read live config");
        assert!(
            live_config.contains("experimental_bearer_token = \"third-party-key\""),
            "third-party API key should be stored in config.toml, not auth.json"
        );
    }

    #[test]
    #[serial]
    fn official_live_write_preserves_current_oauth_auth_over_stale_db_snapshot() {
        let _home = TestHomeGuard::new();
        let live_oauth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "current-access",
                "refresh_token": "current-refresh"
            }
        });
        let stale_db_oauth = json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "stale-access",
                "refresh_token": "stale-refresh"
            }
        });
        write_codex_live_atomic(
            &live_oauth,
            Some(
                r#"model_provider = "custom"
model = "gpt-5.5"

[model_providers.custom]
name = "Relay"
base_url = "https://relay.example/v1"
wire_api = "responses"
experimental_bearer_token = "relay-key"
"#,
            ),
        )
        .expect("seed live OAuth auth with third-party config");

        write_codex_live_for_provider(
            Some("official"),
            &stale_db_oauth,
            Some(
                r#"model_provider = "openai"
model = "gpt-5.5"
"#,
            ),
        )
        .expect("switch back to official");

        let live_auth: Value =
            crate::config::read_json_file(&get_codex_auth_path()).expect("read live auth");
        assert_eq!(
            live_auth, live_oauth,
            "switching back to official must keep the current live OAuth auth.json"
        );

        let live_config = read_codex_config_text().expect("read live config");
        assert!(
            !live_config.contains("relay-key"),
            "official config switch should clean stale third-party bearer token"
        );
    }

    #[test]
    fn prepare_provider_live_config_uses_top_level_token_for_reserved_provider() {
        let input = r#"model_provider = "openai"
model = "gpt-5"
"#;

        let output =
            prepare_codex_provider_live_config(&json!({"OPENAI_API_KEY": "sk-test"}), input)
                .expect("prepare live config");
        let parsed: toml::Value = toml::from_str(&output).expect("parse output");

        assert_eq!(
            parsed
                .get("experimental_bearer_token")
                .and_then(|v| v.as_str()),
            Some("sk-test")
        );
        assert!(
            parsed.get("model_providers").is_none(),
            "reserved provider tables should not be synthesized"
        );
    }

    #[test]
    fn upstream_codex_loadable_provider_ids_route_tokens_by_current_reserved_contract() {
        for reserved in [
            "amazon-bedrock",
            "amazon-bedrock-runtime",
            "openai",
            "ollama",
            "lmstudio",
        ] {
            assert!(
                !is_custom_codex_model_provider_id(reserved),
                "{reserved} is a current Codex built-in"
            );
        }
        for custom in ["oss", "ollama-chat", "OpenAI"] {
            assert!(
                is_custom_codex_model_provider_id(custom),
                "{custom} is an exact custom provider id"
            );
            let input = format!(
                "model_provider = \"{custom}\"\n\n[model_providers.{custom}]\nname = \"Relay\"\nbase_url = \"https://relay.example/v1\"\n"
            );
            let output = prepare_codex_provider_live_config(
                &json!({"OPENAI_API_KEY": "scoped-key"}),
                &input,
            )
            .expect("prepare custom provider");
            let parsed: toml::Value = toml::from_str(&output).expect("parse prepared config");
            assert_eq!(
                parsed["model_providers"][custom]["experimental_bearer_token"].as_str(),
                Some("scoped-key"),
                "the token must be provider-scoped for {custom}"
            );
            assert!(
                parsed.get("experimental_bearer_token").is_none(),
                "{custom} must not strand its token at the top level"
            );
        }
    }

    #[test]
    fn upstream_codex_loadable_provider_migration_is_auth_fallback_aware() {
        let unauthenticated = r#"model_provider = "openai"

[model_providers.openai]
name = "Local"
base_url = "http://127.0.0.1:11434/v1"
wire_api = "chat"
"#;
        let output = prepare_codex_provider_live_config(&json!({}), unauthenticated)
            .expect("migrate unauthenticated local route");
        let parsed: toml::Value = toml::from_str(&output).expect("parse migrated local route");
        assert_eq!(parsed["model_provider"].as_str(), Some("cc-switch"));
        assert!(parsed["model_providers"].get("openai").is_none());
        assert_eq!(
            parsed["model_providers"]["cc-switch"]["wire_api"].as_str(),
            Some("responses")
        );

        let official_fallback = r#"model_provider = "openai"

[model_providers.openai]
base_url = "https://relay.example/v1"
requires_openai_auth = true
"#;
        let output = prepare_codex_provider_live_config(&json!({}), official_fallback)
            .expect("migrate official-auth fallback route");
        let parsed: toml::Value = toml::from_str(&output).expect("parse migrated fallback route");
        assert_eq!(
            parsed["model_provider"].as_str(),
            Some("openai"),
            "a tokenless auth.json fallback must not follow the third-party route"
        );
        assert_eq!(
            parsed["model_providers"]["cc-switch"]["name"].as_str(),
            Some("Custom"),
            "a migrated custom table must be loadable"
        );
        assert_eq!(
            parsed["model_providers"]["cc-switch"]["wire_api"].as_str(),
            Some("responses")
        );

        let command_auth = r#"model_provider = "openai"

[model_providers.openai]
name = "Command Auth"
base_url = "https://relay.example/v1"
requires_openai_auth = true
auth = { type = "oauth" }
"#;
        let output = prepare_codex_provider_live_config(
            &json!({"OPENAI_API_KEY": "stored-but-shadowed"}),
            command_auth,
        )
        .expect("migrate command-auth route");
        let parsed: toml::Value = toml::from_str(&output).expect("parse command-auth route");
        assert_eq!(parsed["model_provider"].as_str(), Some("cc-switch"));
        assert!(
            parsed["model_providers"]["cc-switch"]
                .get("experimental_bearer_token")
                .is_none(),
            "auth and bearer token conflict in Codex 0.149"
        );
    }

    #[test]
    fn prepare_provider_live_config_preserves_native_openai_catalog_overlay() {
        for input in [
            r#"model_provider = "openai"
[model_providers.openai]
model_catalog_url = "https://chatgpt.com/backend-api/codex/models"
"#,
            r#"model_providers = { openai = { model_catalog_url = "https://chatgpt.com/backend-api/codex/models" } }
"#,
            "[model_providers.openai]\n",
        ] {
            let output = prepare_codex_provider_live_config(&json!({}), input)
                .expect("prepare built-in OpenAI config");
            assert_eq!(
                output, input,
                "native OpenAI catalog preferences must not be migrated"
            );
        }
    }

    #[test]
    fn prepare_provider_live_config_preserves_native_gateway_oauth_delivery() {
        let base = r#"model_provider = "gateway"
[model_providers.gateway]
name = "Gateway"
base_url = "https://gateway.example/v1"
wire_api = "responses"

[model_providers.gateway.gateway_oauth]
authorization_url = "https://auth.example/authorize"
token_url = "https://auth.example/token"
client_id = "fixture-client"
"#;
        for (delivery, expects_provider_bearer) in [
            ("", false),
            (
                r#"delivery = { kind = "header", name = "authorization" }"#,
                false,
            ),
            (
                r#"delivery = { kind = "header", name = "X-Gateway-Auth" }"#,
                true,
            ),
            (r#"delivery = { kind = "cookie", name = "gateway" }"#, true),
        ] {
            let input = format!("{base}{delivery}\n");
            let output = prepare_codex_provider_live_config(
                &json!({"OPENAI_API_KEY": "[redacted]"}),
                &input,
            )
            .expect("prepare gateway provider");
            let output: toml::Value = output.parse().expect("parse prepared gateway config");
            let expected: toml::Value = input.parse().expect("parse gateway fixture");
            let provider = &output["model_providers"]["gateway"];
            assert_eq!(
                provider["gateway_oauth"],
                expected["model_providers"]["gateway"]["gateway_oauth"]
            );
            assert_eq!(
                provider.get("experimental_bearer_token").is_some(),
                expects_provider_bearer,
                "only secondary gateway delivery can coexist with a provider bearer"
            );
            assert!(output.get("experimental_bearer_token").is_none());
        }
    }

    #[test]
    fn prepare_provider_live_config_preserves_native_gcp_credentials_and_exact_id() {
        for input in [
            "model_provider = 'gcp'\n",
            "model_provider = 'gcp'\n[model_providers.gcp]\nproject_id = 'fixture-project'\nlocation = 'global'\n",
            "model_provider = 'gcp'\nmodel_providers = { gcp = { credential_file = '/fixture/adcs.json' } }\n",
        ] {
            let prepared = prepare_codex_provider_live_config(
                &json!({"OPENAI_API_KEY": "[redacted]"}),
                input,
            )
            .expect("prepare native GCP config");
            assert_eq!(prepared, input);
        }

        let native_with_legacy_root =
            "model_provider = 'gcp'\nexperimental_bearer_token = '[redacted]'\n";
        assert_eq!(
            extract_codex_experimental_bearer_token(native_with_legacy_root),
            None
        );

        let custom = "model_provider = 'GCP'\n[model_providers.GCP]\nname = 'Custom relay'\n";
        let prepared =
            prepare_codex_provider_live_config(&json!({"OPENAI_API_KEY": "[redacted]"}), custom)
                .expect("prepare case-sensitive custom provider");
        let parsed: toml::Value = prepared.parse().expect("parse custom provider");
        assert!(parsed.get("experimental_bearer_token").is_none());
        assert_eq!(
            parsed["model_providers"]["GCP"]["experimental_bearer_token"].as_str(),
            Some("[redacted]")
        );
    }

    #[test]
    fn upstream_codex_loadable_native_gcp_editor_preserves_native_fields() {
        for input in [
            "model_provider = 'gcp'\n[model_providers.gcp]\nlocation = 'global'\n",
            "model_provider = 'gcp'\nmodel_providers = { gcp = { location = 'global' } }\n",
        ] {
            let updated = update_codex_toml_field(input, "base_url", "https://gcp.example/v1")
                .expect("update native GCP endpoint");
            let wire_unchanged = update_codex_toml_field(&updated, "wire_api", "chat")
                .expect("do not write wire_api for native GCP");
            assert_eq!(wire_unchanged, updated);
            let parsed: toml::Value = updated.parse().expect("parse native GCP config");
            let gcp = parsed["model_providers"]["gcp"].as_table().unwrap();
            assert_eq!(gcp.len(), 2);
            assert_eq!(gcp["base_url"].as_str(), Some("https://gcp.example/v1"));
            assert_eq!(gcp["location"].as_str(), Some("global"));
        }
    }

    #[test]
    fn upstream_codex_loadable_provider_editor_backfills_non_empty_name() {
        let created = update_codex_toml_field(
            "model_provider = \"relay\"\n",
            "base_url",
            "https://relay.example/v1",
        )
        .expect("create provider table");
        let parsed: toml::Value = toml::from_str(&created).expect("parse created provider");
        assert_eq!(
            parsed["model_providers"]["relay"]["name"].as_str(),
            Some("relay")
        );

        let nameless = r#"model_provider = "relay"

[model_providers.relay]
name = "   "
base_url = "https://old.example/v1"
"#;
        let updated = update_codex_toml_field(nameless, "base_url", "https://new.example/v1")
            .expect("update provider table");
        let parsed: toml::Value = toml::from_str(&updated).expect("parse updated provider");
        assert_eq!(
            parsed["model_providers"]["relay"]["name"].as_str(),
            Some("relay")
        );

        let case_variant = update_codex_toml_field(
            "model_provider = \"OpenAI\"\n",
            "base_url",
            "https://custom.example/v1",
        )
        .expect("update exact custom id");
        let parsed: toml::Value = toml::from_str(&case_variant).expect("parse exact custom id");
        assert_eq!(
            parsed["model_providers"]["OpenAI"]["base_url"].as_str(),
            Some("https://custom.example/v1")
        );
        assert!(parsed.get("openai_base_url").is_none());
    }

    #[test]
    fn extract_bearer_uses_top_level_token_for_reserved_provider() {
        let input = r#"model_provider = "openai"
experimental_bearer_token = "top-level-key"

[model_providers.openai]
experimental_bearer_token = "stale-table-key"
"#;

        assert_eq!(
            extract_codex_experimental_bearer_token(input).as_deref(),
            Some("top-level-key")
        );
    }

    #[test]
    fn should_not_restore_provider_token_for_oauth_only_template() {
        let oauth_template = json!({
            "auth": {
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "oauth-access"
                }
            }
        });
        let api_key_template = json!({
            "auth": {
                "OPENAI_API_KEY": "sk-test"
            }
        });

        assert!(
            !should_restore_codex_provider_token_for_backfill(Some("custom"), &oauth_template),
            "OAuth-only templates should not backfill bearer tokens into OPENAI_API_KEY"
        );
        assert!(
            should_restore_codex_provider_token_for_backfill(Some("custom"), &api_key_template),
            "custom API-key providers should still restore provider bearer tokens"
        );
        assert!(
            !should_restore_codex_provider_token_for_backfill(Some("official"), &api_key_template),
            "official providers should never restore third-party bearer tokens"
        );
    }

    #[test]
    fn credential_login_material_only_counts_real_credentials() {
        assert!(codex_auth_has_credential_login_material(&json!({
            "tokens": { "access_token": "t" }
        })));
        assert!(codex_auth_has_credential_login_material(&json!({
            "tokens": { "refresh_token": "r" }
        })));
        assert!(codex_auth_has_credential_login_material(&json!({
            "personal_access_token": "pat"
        })));

        // API key and pure metadata are not credentials in this predicate's
        // sense — they must not shield a stale key from cleanup.
        assert!(!codex_auth_has_credential_login_material(&json!({
            "OPENAI_API_KEY": "sk-x"
        })));
        assert!(!codex_auth_has_credential_login_material(&json!({
            "OPENAI_API_KEY": "sk-x",
            "last_refresh": "2026-01-01T00:00:00Z",
            "tokens": { "account_id": "acct-meta-only" }
        })));
        assert!(!codex_auth_has_credential_login_material(&json!({})));
    }

    #[test]
    fn stale_third_party_residue_detection() {
        // Shapes a preserve-off third-party switch leaves behind: cleared.
        assert!(codex_live_auth_is_stale_third_party_residue(&json!({
            "OPENAI_API_KEY": "sk-third-party"
        })));
        assert!(codex_live_auth_is_stale_third_party_residue(&json!({
            "auth_mode": "apikey",
            "OPENAI_API_KEY": "sk-third-party"
        })));
        assert!(codex_live_auth_is_stale_third_party_residue(&json!({
            "OPENAI_API_KEY": "sk-third-party",
            "last_refresh": "2026-01-01T00:00:00Z",
            "tokens": { "account_id": "acct-meta-only" }
        })));

        // Anything carrying a real credential must survive untouched.
        assert!(!codex_live_auth_is_stale_third_party_residue(&json!({
            "OPENAI_API_KEY": "sk-x",
            "tokens": { "access_token": "t" }
        })));
        assert!(!codex_live_auth_is_stale_third_party_residue(&json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": { "access_token": "official-oauth-token" }
        })));

        // Nothing to clear.
        assert!(!codex_live_auth_is_stale_third_party_residue(&json!({})));
        assert!(!codex_live_auth_is_stale_third_party_residue(&json!({
            "OPENAI_API_KEY": ""
        })));
    }

    #[test]
    fn prepare_provider_live_config_does_not_create_incomplete_provider_table() {
        let input = r#"model_provider = "vendor_x"
model = "gpt-5"
"#;

        let output =
            prepare_codex_provider_live_config(&json!({"OPENAI_API_KEY": "sk-test"}), input)
                .expect("prepare live config");
        let parsed: toml::Value = toml::from_str(&output).expect("parse output");

        assert_eq!(
            parsed
                .get("experimental_bearer_token")
                .and_then(|v| v.as_str()),
            Some("sk-test")
        );
        assert!(
            parsed.get("model_providers").is_none(),
            "missing provider tables should not be synthesized without endpoint fields"
        );
    }

    #[test]
    fn merge_provider_config_preserves_live_user_sections() {
        let live_config = r#"model = "gpt-5.5"
model_provider = "openai"
model_context_window = 262144
model_auto_compact_token_limit = 240000
approval_policy = "on-request"
experimental_bearer_token = "old-top-level-token"

[features]
goals = true
memories = true

[desktop]
show-context-window-usage = true

[memories]
generate_memories = true
use_memories = true

[projects."C:\\Users\\sunda\\Documents\\trace"]
trust_level = "trusted"

[mcp_servers.matrix]
command = "matrix-websearch"

[model_providers.openai]
name = "OpenAI"
"#;

        let provider_config = r#"model = "gpt-5.4"
model_provider = "codex_model_router_v2"
model_catalog_json = "cc-switch-model-catalog.json"

[features]
memories = false

[mcp_servers.matrix]
command = "stale-matrix"

[mcp_servers.shared]
command = "shared-command"

[model_providers.codex_model_router_v2]
name = "OpenAI Multi-Model Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "provider-token"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed
                .get("model_provider")
                .and_then(|value| value.as_str()),
            Some("codex_model_router_v2")
        );
        assert_eq!(
            parsed.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.4")
        );
        assert_eq!(
            parsed
                .get("model_catalog_json")
                .and_then(|value| value.as_str()),
            Some("cc-switch-model-catalog.json")
        );
        assert!(
            parsed.get("model_context_window").is_none(),
            "MultiRouter must not retain a global window that overrides every routed model"
        );
        assert!(
            parsed.get("model_auto_compact_token_limit").is_none(),
            "MultiRouter must not retain a fixed compaction threshold across differently sized models"
        );
        assert!(
            parsed.get("experimental_bearer_token").is_none(),
            "stale live top-level provider token should not survive a provider-scoped switch"
        );
        assert_eq!(
            parsed
                .get("features")
                .and_then(|value| value.get("memories"))
                .and_then(|value| value.as_bool()),
            Some(true),
            "live user feature flags should win over stale provider snapshots"
        );
        assert_eq!(
            parsed
                .get("desktop")
                .and_then(|value| value.get("show-context-window-usage"))
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            parsed
                .get("memories")
                .and_then(|value| value.get("use_memories"))
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert!(
            parsed
                .get("projects")
                .and_then(|value| value.get(r"C:\Users\sunda\Documents\trace"))
                .is_some(),
            "project trust table should be preserved"
        );
        assert!(
            parsed
                .get("mcp_servers")
                .and_then(|value| value.get("matrix"))
                .is_some(),
            "live MCP tables should be preserved"
        );
        assert_eq!(
            parsed
                .get("mcp_servers")
                .and_then(|value| value.get("matrix"))
                .and_then(|value| value.get("command"))
                .and_then(|value| value.as_str()),
            Some("matrix-websearch"),
            "provider snapshots should not overwrite existing live MCP entries"
        );
        assert_eq!(
            parsed
                .get("mcp_servers")
                .and_then(|value| value.get("shared"))
                .and_then(|value| value.get("command"))
                .and_then(|value| value.as_str()),
            Some("shared-command"),
            "common config snippets should still be able to add missing MCP entries"
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("openai"))
                .is_some(),
            "existing provider tables should remain available"
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("codex_model_router_v2"))
                .and_then(|value| value.get("experimental_bearer_token"))
                .and_then(|value| value.as_str()),
            Some("provider-token")
        );

        let single_provider_config = r#"model = "gpt-5.4"
model_provider = "custom"

[model_providers.custom]
name = "Single Provider"
base_url = "https://single.example/v1"
wire_api = "responses"
"#;
        let single_provider =
            merge_codex_provider_config_texts(live_config, single_provider_config)
                .expect("merge single provider config");
        let single_provider: toml::Value =
            toml::from_str(&single_provider).expect("parse single provider config");
        assert_eq!(
            single_provider
                .get("model_context_window")
                .and_then(|value| value.as_integer()),
            Some(262_144),
            "single-model providers must keep an explicit user window override"
        );
        assert_eq!(
            single_provider
                .get("model_auto_compact_token_limit")
                .and_then(|value| value.as_integer()),
            Some(240_000),
            "single-model providers must keep an explicit user compaction override"
        );
    }

    #[test]
    fn codex_native_preferences_outlive_provider_snapshots_in_both_toml_shapes() {
        let live = r#"model = 'previous'
model_reasoning_effort = 'high'
approval_policy = 'on-request'
notify = ['live-notifier']
features = { goals = false }
model_providers = { kept = { name = 'User provider', base_url = 'https://kept.example.test/v1' } }
[desktop]
composerPlainTextMode = true
"#;
        let incoming = r#"model = 'next'
model_provider = 'relay'
model_reasoning_effort = 'low'
approval_policy = 'never'
notify = ['old-notifier']
desktop = { composerPlainTextMode = false, notificationMode = 'fixture' }
[features]
goals = true
shell_tool = true
[model_providers.relay]
name = 'Selected relay'
base_url = 'https://relay.example.test/v1'
wire_api = 'responses'
"#;
        let direct: toml::Value = merge_codex_provider_config_texts(live, incoming)
            .unwrap()
            .parse()
            .unwrap();
        let takeover: toml::Value = merge_codex_proxy_switch_config(live, incoming)
            .unwrap()
            .parse()
            .unwrap();
        for doc in [&direct, &takeover] {
            assert_eq!(doc["model"].as_str(), Some("next"));
            assert_eq!(doc["model_reasoning_effort"].as_str(), Some("low"));
            assert_eq!(doc["approval_policy"].as_str(), Some("on-request"));
            assert_eq!(doc["notify"][0].as_str(), Some("live-notifier"));
            assert_eq!(doc["features"]["goals"].as_bool(), Some(false));
            assert_eq!(doc["features"]["shell_tool"].as_bool(), Some(true));
            assert_eq!(
                doc["desktop"]["composerPlainTextMode"].as_bool(),
                Some(true)
            );
            assert_eq!(doc["desktop"]["notificationMode"].as_str(), Some("fixture"));
            assert_eq!(
                doc["model_providers"]["relay"]["base_url"].as_str(),
                Some("https://relay.example.test/v1")
            );
        }
        assert_eq!(
            direct["model_providers"]["kept"]["name"].as_str(),
            Some("User provider")
        );
        assert!(takeover["model_providers"].get("kept").is_none());
    }

    #[test]
    fn codex_switch_preserves_implicit_openai_catalog_override_and_user_pointer() {
        let live = "model_catalog_json = 'my-catalog.json'\napproval_policy = 'on-request'\n";
        let incoming = r#"model_providers = { openai = { model_catalog_url = 'https://chatgpt.com/backend-api/codex/models' } }
"#;
        for merge in [
            merge_codex_provider_config_texts_preserving_desktop_settings,
            merge_codex_proxy_switch_config,
        ] {
            let result: toml::Value = merge(live, incoming).unwrap().parse().unwrap();
            assert!(result.get("model_provider").is_none());
            assert_eq!(
                result["model_catalog_json"].as_str(),
                Some("my-catalog.json")
            );
            assert_eq!(
                result["model_providers"]["openai"]["model_catalog_url"].as_str(),
                Some("https://chatgpt.com/backend-api/codex/models")
            );
        }
    }

    #[test]
    fn codex_router_refresh_keeps_the_installed_facade_and_alias() {
        let live = r#"model_provider = 'codex_model_router_v2'
model_catalog_json = 'cc-switch-model-catalog.json'
model_context_window = 64000
model_auto_compact_token_limit = 58000
[model_providers.codex_model_router_v2]
base_url = 'http://127.0.0.1:15721/v1'
[model_providers.custom]
base_url = 'http://127.0.0.1:15721/v1'
"#;
        let stored = r#"model_provider = 'old-relay'
model_catalog_json = 'old-catalog.json'
model_context_window = 128000
model_auto_compact_token_limit = 120000
[features]
goals = false
[model_providers.old-relay]
base_url = 'https://old.example.test/v1'
"#;
        let result = codex_router_projection_config(live, Some(stored)).unwrap();
        let doc: toml::Value = result.parse().unwrap();
        assert_eq!(
            doc["model_provider"].as_str(),
            Some("codex_model_router_v2")
        );
        assert_eq!(
            doc["model_catalog_json"].as_str(),
            Some("cc-switch-model-catalog.json")
        );
        for provider in ["codex_model_router_v2", "custom"] {
            assert_eq!(
                doc["model_providers"][provider]["base_url"].as_str(),
                Some("http://127.0.0.1:15721/v1")
            );
        }
        assert!(doc["model_providers"].get("old-relay").is_none());
        assert!(doc.get("model_context_window").is_none());
        assert!(doc.get("model_auto_compact_token_limit").is_none());
        assert_eq!(doc["features"]["goals"].as_bool(), Some(false));
    }

    #[test]
    fn codex_same_id_switch_does_not_combine_incompatible_auth_mechanisms() {
        let gateway = r#"model_provider = 'relay'
[model_providers.relay]
name = 'Gateway'
base_url = 'https://gateway.example.test/v1'
gateway_oauth = { authorization_url = 'https://login.example.test/authorize', token_url = 'https://login.example.test/token', client_id = 'fixture-client' }
"#;
        let bearer = r#"model_provider = 'relay'
[model_providers.relay]
name = 'Relay'
base_url = 'https://relay.example.test/v1'
experimental_bearer_token = '[redacted]'
env_http_headers = { AUTHORIZATION = 'RELAY_AUTH', 'X-Trace' = 'RELAY_TRACE' }
"#;
        let command = r#"model_provider = 'relay'
model_providers = { relay = { name = 'Command relay', auth = { command = 'fixture-auth' } } }
"#;
        let provider_after = |live, incoming| -> toml::Value {
            let result: toml::Value = merge_codex_provider_config_texts(live, incoming)
                .unwrap()
                .parse()
                .unwrap();
            result["model_providers"]["relay"].clone()
        };
        let doc = provider_after(bearer, gateway);
        assert!(doc.get("gateway_oauth").is_some());
        assert!(doc.get("experimental_bearer_token").is_none());
        assert!(doc["env_http_headers"].get("AUTHORIZATION").is_none());
        assert_eq!(
            doc["env_http_headers"]["X-Trace"].as_str(),
            Some("RELAY_TRACE")
        );
        let doc = provider_after(gateway, bearer);
        assert!(doc.get("gateway_oauth").is_none());
        assert!(doc.get("experimental_bearer_token").is_some());
        let doc = provider_after(bearer, command);
        assert_eq!(doc["auth"]["command"].as_str(), Some("fixture-auth"));
        assert!(doc.get("experimental_bearer_token").is_none());
    }

    #[test]
    fn codex_switch_reports_legacy_custom_gcp_id_without_renaming_it() {
        let custom = r#"model_provider = 'gcp'
model_providers = { gcp = { name = 'Existing custom relay', env_key = 'RELAY_KEY' } }
"#;
        let native = r#"model_provider = 'gcp'
model_providers = { gcp = { project_id = 'fixture-project', location = 'global' } }
"#;
        for merge in [
            merge_codex_provider_config_texts_preserving_desktop_settings,
            merge_codex_proxy_switch_config,
        ] {
            let error = merge("", custom).unwrap_err().to_string();
            assert!(error.contains("reserves the provider ID 'gcp'"));
            let result: toml::Value = merge("", native).unwrap().parse().unwrap();
            assert_eq!(result["model_provider"].as_str(), Some("gcp"));
            assert_eq!(
                result["model_providers"]["gcp"]["project_id"].as_str(),
                Some("fixture-project")
            );
        }
    }

    #[test]
    fn merge_provider_config_does_not_import_saved_legacy_profiles() {
        let live_config = r#"model_provider = "vendor"

[model_providers.vendor]
name = "Live Vendor"
base_url = "https://live.example/v1"
"#;
        let provider_config = r#"model_provider = "vendor"
profile = "work"

[profiles.work]
model_provider = "vendor"
model = "saved-work-model"

[profiles.stale]
model_provider = "vendor"
model = "saved-stale-model"

[model_providers.vendor]
name = "Saved Vendor"
base_url = "https://saved.example/v1"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert!(
            parsed.get("profile").is_none(),
            "provider snapshots must not backfill Codex's legacy top-level profile selector"
        );
        assert!(
            parsed.get("profiles").is_none(),
            "provider snapshots must not backfill legacy [profiles.*] tables"
        );
    }

    #[test]
    fn merge_provider_config_preserves_live_legacy_profiles_without_backfill() {
        let live_config = r#"model_provider = "vendor"
profile = "live"

[profiles.live]
model_provider = "vendor"
model = "live-model"

[profiles.keep]
model_provider = "vendor"
model = "keep-model"

[model_providers.vendor]
name = "Live Vendor"
base_url = "https://live.example/v1"
"#;
        let provider_config = r#"model_provider = "vendor"
profile = "saved"

[profiles.live]
model_provider = "saved-vendor"
model = "saved-live-model"

[profiles.saved]
model_provider = "vendor"
model = "saved-model"

[model_providers.vendor]
name = "Saved Vendor"
base_url = "https://saved.example/v1"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed.get("profile").and_then(toml::Value::as_str),
            Some("live")
        );
        assert_eq!(
            parsed["profiles"]["live"]["model"].as_str(),
            Some("live-model")
        );
        assert_eq!(
            parsed["profiles"]["keep"]["model"].as_str(),
            Some("keep-model")
        );
        assert!(
            parsed["profiles"].get("saved").is_none(),
            "provider snapshots must not add new legacy profile entries"
        );
    }

    #[test]
    fn merge_provider_config_syncs_empty_catalog_marker_across_inventory_changes() {
        let marker = "# ccswitch-empty-model-catalog-revision: sha256-empty\n";
        let live_empty = format!("model_provider = \"custom\"\n{marker}");
        let stripped = merge_codex_provider_config_texts(&live_empty, "")
            .expect("strip provider-owned fields");
        assert!(
            !stripped.contains(CODEX_EMPTY_CATALOG_REVISION_COMMENT),
            "stripping provider-owned fields must clear the stale empty marker"
        );

        let provider_nonempty = "model_provider = \"relay\"\n";
        let merged = merge_codex_provider_config_texts(&live_empty, provider_nonempty)
            .expect("empty to non-empty merge");
        assert!(
            !merged.contains(CODEX_EMPTY_CATALOG_REVISION_COMMENT),
            "a non-empty provider snapshot must clear the stale empty marker"
        );

        let live_nonempty = "model_provider = \"relay\"\n";
        let provider_empty = format!("model_provider = \"custom\"\n{marker}");
        let merged = merge_codex_provider_config_texts(live_nonempty, &provider_empty)
            .expect("non-empty to empty merge");
        assert!(
            merged.contains(marker.trim_end()),
            "an empty provider snapshot must carry its catalog revision marker"
        );
    }

    #[test]
    fn merge_provider_config_preserves_external_catalog_pointer_while_clearing_marker() {
        let marker = "# ccswitch-empty-model-catalog-revision: sha256-stale\n";
        let live = format!(
            "model_provider = \"openai\"\nmodel_catalog_json = \"/home/user/catalog.json\"\n{marker}"
        );
        let provider = "model_provider = \"openai\"\n";
        let merged =
            merge_codex_provider_config_texts(&live, provider).expect("external pointer merge");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");
        assert_eq!(
            parsed
                .get("model_catalog_json")
                .and_then(toml::Value::as_str),
            Some("/home/user/catalog.json")
        );
        assert!(
            !merged.contains(CODEX_EMPTY_CATALOG_REVISION_COMMENT),
            "clearing a stale managed marker must not remove an external pointer"
        );
    }

    #[test]
    fn merge_provider_config_clears_marker_for_unrelated_provider_switch() {
        let marker = "# ccswitch-empty-model-catalog-revision: sha256-stale\n";
        let live = format!(
            "model_provider = \"custom\"\nmodel_catalog_json = \"cc-switch-model-catalog.json\"\n{marker}"
        );
        let provider = r#"model_provider = "relay"

[model_providers.relay]
base_url = "https://relay.example.test/v1"
"#;
        let merged =
            merge_codex_provider_config_texts(&live, provider).expect("unrelated provider switch");
        assert!(
            !merged.contains(CODEX_EMPTY_CATALOG_REVISION_COMMENT),
            "an unrelated provider switch must not retain stale empty-catalog state"
        );
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");
        assert!(parsed.get("model_catalog_json").is_none());
    }

    #[test]
    fn merge_provider_config_replaces_same_custom_provider_table() {
        // 同名自定义 provider 恢复时，live 表可能来自接管态并带本地代理字段；
        // 备份/provider 表缺少这些字段时，必须整表替换而不是只覆盖已有键。
        let live_config = r#"model_provider = "custom"
model = "gpt-5"

[model_providers.custom]
name = "OpenAI Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "PROXY_MANAGED"

[desktop]
notifications-turn-mode = "always"
"#;
        let provider_config = r#"model_provider = "custom"
model = "gpt-5"

[model_providers.custom]
name = "OpenAI"
wire_api = "responses"
requires_openai_auth = true
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");
        let custom = parsed
            .get("model_providers")
            .and_then(|value| value.get("custom"))
            .expect("custom provider table");

        assert_eq!(
            custom.get("name").and_then(|value| value.as_str()),
            Some("OpenAI")
        );
        assert!(
            custom.get("base_url").is_none(),
            "restored provider table must drop takeover proxy base_url"
        );
        assert!(
            custom.get("experimental_bearer_token").is_none(),
            "restored provider table must drop takeover proxy token"
        );
        assert_eq!(
            parsed
                .get("desktop")
                .and_then(|value| value.get("notifications-turn-mode"))
                .and_then(|value| value.as_str()),
            Some("always"),
            "user-owned desktop settings should still be preserved"
        );
    }

    #[test]
    fn merge_same_provider_config_removes_omitted_inline_models() {
        let live_config = r#"model_provider = "vendor"

[model_providers.vendor]
name = "Old Vendor"
base_url = "https://vendor.example/v1"
wire_api = "responses"
request_max_retries = 2
models = [{ slug = "stale-model" }]

[model_providers.other]
models = [{ slug = "other-model" }]
"#;
        let provider_config = r#"model_provider = "vendor"
model_catalog_json = "cc-switch-model-catalog.json"

[model_providers.vendor]
name = "Vendor"
base_url = "https://vendor.example/v1"
wire_api = "responses"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");
        let providers = &parsed["model_providers"];
        let vendor = &providers["vendor"];

        assert!(vendor.get("models").is_none());
        assert_eq!(vendor["name"].as_str(), Some("Vendor"));
        assert_eq!(vendor["request_max_retries"].as_integer(), Some(2));
        assert_eq!(
            parsed["model_catalog_json"].as_str(),
            Some("cc-switch-model-catalog.json")
        );
        assert_eq!(
            providers["other"]["models"][0]["slug"].as_str(),
            Some("other-model")
        );
    }

    #[test]
    fn merge_same_provider_config_keeps_usage_url_owned_by_incoming_provider() {
        const OLD_USAGE: &str = "https://old.example.invalid/v1/usage/me";
        const NEW_USAGE: &str = "https://new.example.invalid/v1/usage/me";
        const OTHER_USAGE: &str = "https://other.example.invalid/v1/usage/me";
        let config = |inline: bool, host: &str, usage: Option<&str>| {
            let mut fields = vec![
                format!("name = '{host}'"),
                format!("base_url = 'https://{host}.example.invalid/v1'"),
                "wire_api = 'responses'".to_string(),
            ];
            fields.push(match usage {
                Some(url) => format!("usage_url = '{url}'"),
                None => "requires_openai_auth = true".to_string(),
            });
            let provider = if inline {
                format!("[model_providers]\ncustom = {{ {} }}", fields.join(", "))
            } else {
                format!("[model_providers.custom]\n{}", fields.join("\n"))
            };
            format!("model_provider = 'custom'\n\n{provider}\n")
        };
        for live_inline in [false, true] {
            let mut live = config(live_inline, "old", Some(OLD_USAGE));
            live.push_str(&format!(
                "\n# unrelated provider comment\n[model_providers.other]\nname = 'other'\nwire_api = 'responses'\nusage_url = '{OTHER_USAGE}' # unrelated usage endpoint\n"
            ));
            for incoming_inline in [false, true] {
                for expected in [None, Some(NEW_USAGE)] {
                    let incoming = config(incoming_inline, "new", expected);
                    let merged = merge_codex_provider_config_texts(&live, &incoming)
                        .expect("merge provider usage config");
                    let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");
                    let providers = &parsed["model_providers"];
                    assert_eq!(providers["custom"]["name"].as_str(), Some("new"));
                    assert_eq!(
                        providers["custom"]
                            .get("usage_url")
                            .and_then(toml::Value::as_str),
                        expected,
                        "usage_url must come from incoming provider (live inline={live_inline}, incoming inline={incoming_inline})"
                    );
                    assert_eq!(providers["other"]["usage_url"].as_str(), Some(OTHER_USAGE));
                    assert!(merged.contains("# unrelated provider comment"));
                    assert!(merged.contains("# unrelated usage endpoint"));
                    assert!(!merged.contains(OLD_USAGE));
                }
            }
        }
    }

    #[test]
    fn merge_provider_config_removes_stale_takeover_custom_section_for_different_provider() {
        // 关闭 takeover 时，恢复备份会以仍处于接管态的 live config 为底合并。
        // 如果目标 provider 不再使用 `custom`，旧表里的 PROXY_MANAGED 必须被清掉。
        let live_config = r#"model_provider = "custom"
model = "deepseek-chat"

[model_providers.custom]
name = "DeepSeek"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
requires_openai_auth = true
experimental_bearer_token = "PROXY_MANAGED"
supports_websockets = false

[desktop]
notifications-turn-mode = "always"
"#;
        let provider_config = r#"model_provider = "deepseek"
model = "deepseek-chat"

[model_providers.deepseek]
name = "DeepSeek"
base_url = "https://api.deepseek.com/v1"
wire_api = "responses"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, provider_config).expect("merge config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed
                .get("model_provider")
                .and_then(|value| value.as_str()),
            Some("deepseek")
        );
        assert!(
            !merged.contains(CODEX_PROXY_AUTH_PLACEHOLDER),
            "restored config must not keep takeover proxy token"
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("custom"))
                .is_none(),
            "stale cc-switch custom provider table should be removed"
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("deepseek"))
                .and_then(|value| value.get("base_url"))
                .and_then(|value| value.as_str()),
            Some("https://api.deepseek.com/v1")
        );
        assert_eq!(
            parsed
                .get("desktop")
                .and_then(|value| value.get("notifications-turn-mode"))
                .and_then(|value| value.as_str()),
            Some("always"),
            "user-owned desktop settings should still be preserved"
        );
    }

    #[test]
    fn merge_empty_official_config_clears_provider_fields_but_keeps_user_sections() {
        let live_config = r#"model = "deepseek-v4-flash"
model_provider = "codex_model_router_v2"
model_context_window = 262144
model_catalog_json = "cc-switch-model-catalog.json"
openai_base_url = "http://127.0.0.1:15721/v1"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
experimental_bearer_token = "stale-token"
approval_policy = "on-request"

[projects."C:\\Users\\sunda\\Documents\\LLMservice"]
trust_level = "trusted"

[mcp_servers.matrix]
command = "matrix-websearch"

[model_providers.codex_model_router_v2]
name = "OpenAI Multi-Model Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;

        let merged =
            merge_codex_provider_config_texts(live_config, "").expect("merge official config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert!(parsed.get("model").is_none());
        assert!(parsed.get("model_provider").is_none());
        assert_eq!(
            parsed
                .get("model_context_window")
                .and_then(|value| value.as_integer()),
            Some(262_144),
            "official fallback should keep the user's context display setting"
        );
        assert!(parsed.get("model_catalog_json").is_none());
        assert!(parsed.get("openai_base_url").is_none());
        assert!(parsed.get("base_url").is_none());
        assert!(parsed.get("wire_api").is_none());
        assert!(parsed.get("experimental_bearer_token").is_none());
        assert!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("codex_model_router_v2"))
                .is_none(),
            "official fallback must remove the active cc-switch router table"
        );
        assert_eq!(
            parsed
                .get("approval_policy")
                .and_then(|value| value.as_str()),
            Some("on-request")
        );
        assert!(
            parsed
                .get("projects")
                .and_then(|value| value.get(r"C:\Users\sunda\Documents\LLMservice"))
                .is_some(),
            "official fallback must preserve Codex project trust/history context"
        );
        assert!(
            parsed
                .get("mcp_servers")
                .and_then(|value| value.get("matrix"))
                .is_some(),
            "official fallback must preserve MCP servers"
        );
    }

    #[test]
    fn merge_openai_router_config_uses_builtin_openai_history_bucket() {
        let live_config = r#"model = "gpt-5.5"
approval_policy = "on-request"

[projects."C:\\Users\\sunda\\Documents\\LLMservice"]
trust_level = "trusted"
"#;
        let provider_config = r#"model = "gpt-5.5"
model_provider = "openai"
openai_base_url = "http://127.0.0.1:15721/v1"
model_catalog_json = "cc-switch-model-catalog.json"
"#;

        let merged = merge_codex_provider_config_texts(live_config, provider_config)
            .expect("merge openai router config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed
                .get("model_provider")
                .and_then(|value| value.as_str()),
            Some("openai")
        );
        assert_eq!(
            parsed
                .get("openai_base_url")
                .and_then(|value| value.as_str()),
            Some("http://127.0.0.1:15721/v1")
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("openai"))
                .is_none(),
            "built-in OpenAI must not be shadowed by an ignored configured table"
        );
        assert!(
            parsed
                .get("projects")
                .and_then(|value| value.get(r"C:\Users\sunda\Documents\LLMservice"))
                .is_some(),
            "router switch must preserve Codex project history context"
        );
    }

    #[test]
    fn merge_provider_without_catalog_removes_stale_cc_switch_catalog_pointer() {
        let live_config = r#"model = "gpt-5.5"
model_provider = "codex_model_router_v2"
model_catalog_json = "cc-switch-model-catalog.json"

[projects."C:\\Users\\sunda\\Documents\\LLMservice"]
trust_level = "trusted"

[model_providers.codex_model_router_v2]
name = "OpenAI Multi-Model Router"
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;
        let provider_config = r#"model = "gpt-5.4"
model_provider = "custom"

[model_providers.custom]
name = "Plain Custom"
base_url = "https://plain.example/v1"
wire_api = "responses"
"#;

        let merged = merge_codex_provider_config_texts(live_config, provider_config)
            .expect("merge provider config");
        let parsed: toml::Value = toml::from_str(&merged).expect("parse merged config");

        assert_eq!(
            parsed
                .get("model_provider")
                .and_then(|value| value.as_str()),
            Some("custom")
        );
        assert!(
            parsed.get("model_catalog_json").is_none(),
            "stale cc-switch catalog pointer must not survive provider switches"
        );
        assert!(parsed
            .get("projects")
            .and_then(|value| value.get(r"C:\Users\sunda\Documents\LLMservice"))
            .is_some());
    }

    #[test]
    fn prepare_provider_live_config_preserves_custom_provider_id() {
        let input = r#"model_provider = "vendor_alpha"
model = "gpt-5.4"
profile = "work"

[model_providers.vendor_alpha]
name = "Vendor Alpha"
base_url = "https://alpha.example/v1"
wire_api = "responses"

[profiles.work]
model_provider = "vendor_alpha"
model = "gpt-5.4"
"#;

        let result =
            prepare_codex_provider_live_config(&json!({"OPENAI_API_KEY": "sk-test"}), input)
                .expect("prepare live config");
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some("vendor_alpha")
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("custom"))
                .is_none(),
            "provider writes should not force custom provider ids"
        );
        assert_eq!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("vendor_alpha"))
                .and_then(|v| v.get("experimental_bearer_token"))
                .and_then(|v| v.as_str()),
            Some("sk-test")
        );
        assert_eq!(
            parsed
                .get("profiles")
                .and_then(|v| v.get("work"))
                .and_then(|v| v.get("model_provider"))
                .and_then(|v| v.as_str()),
            Some("vendor_alpha"),
            "profile provider references should be preserved"
        );
    }

    #[test]
    fn backfill_preserves_live_model_provider_id() {
        let mut live_settings = json!({
            "auth": {},
            "config": r#"model_provider = "vendor_beta"

[model_providers.vendor_beta]
name = "Vendor Beta"
base_url = "https://beta.example/v1"
wire_api = "responses"
"#,
        });
        let template_settings = json!({
            "auth": {},
            "config": r#"model_provider = "custom"

[model_providers.custom]
name = "Custom"
base_url = "https://custom.example/v1"
wire_api = "responses"
"#,
        });

        restore_codex_settings_for_backfill(&mut live_settings, &template_settings, false).unwrap();
        let config = live_settings.get("config").and_then(Value::as_str).unwrap();
        let parsed: toml::Value = toml::from_str(config).unwrap();

        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some("vendor_beta")
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("vendor_beta"))
                .is_some(),
            "backfill should not rewrite user-selected provider tables"
        );
    }

    #[test]
    fn backfill_preserves_saved_codex_profiles_over_native_overrides() {
        let mut live_settings = json!({
            "config": r#"model_provider = "live_vendor"
profile = "personal"

[profiles.personal]
model = "native-model"
"#,
        });
        let template_settings = json!({
            "config": r#"model_provider = "stored_vendor"
profile = "work"
disable_response_storage = true

[profiles.work]
model_provider = "stored_vendor"
model = "stored-model"
"#,
        });
        restore_codex_settings_for_backfill(&mut live_settings, &template_settings, false).unwrap();

        let config = live_settings["config"].as_str().unwrap();
        let parsed: toml::Value = toml::from_str(config).unwrap();
        assert_eq!(parsed["model_provider"].as_str(), Some("live_vendor"));
        assert_eq!(parsed["profile"].as_str(), Some("work"));
        assert_eq!(
            parsed["profiles"]["work"]["model_provider"].as_str(),
            Some("stored_vendor")
        );
        assert_eq!(
            parsed["profiles"]["work"]["model"].as_str(),
            Some("stored-model")
        );
        assert!(parsed["profiles"].get("personal").is_none());
        assert_eq!(parsed["disable_response_storage"].as_bool(), Some(true));
    }

    #[test]
    fn base_url_writes_into_correct_model_provider_section() {
        let input = r#"model_provider = "any"
model = "gpt-5.1-codex"

[model_providers.any]
name = "any"
wire_api = "responses"
"#;

        let result = update_codex_toml_field(input, "base_url", "https://example.com/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str())
            .expect("base_url should be in model_providers.any");
        assert_eq!(base_url, "https://example.com/v1");

        // Should NOT have top-level base_url
        assert!(parsed.get("base_url").is_none());

        // wire_api preserved
        let wire_api = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("wire_api"))
            .and_then(|v| v.as_str());
        assert_eq!(wire_api, Some("responses"));
    }

    #[test]
    fn wire_api_writes_into_correct_model_provider_section() {
        let input = r#"model_provider = "chat_only"
model = "gpt-5.1-codex"

[model_providers.chat_only]
name = "Chat Only"
base_url = "https://example.com/v1"
wire_api = "chat"
"#;

        let result = update_codex_toml_field(input, "wire_api", "responses").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let provider = parsed
            .get("model_providers")
            .and_then(|v| v.get("chat_only"))
            .expect("model_providers.chat_only should exist");

        assert_eq!(
            provider.get("wire_api").and_then(|v| v.as_str()),
            Some("responses")
        );
        assert_eq!(
            provider.get("base_url").and_then(|v| v.as_str()),
            Some("https://example.com/v1")
        );
        assert!(parsed.get("wire_api").is_none());
    }

    #[test]
    fn base_url_creates_section_when_missing() {
        let input = r#"model_provider = "custom"
model = "gpt-4"
"#;

        let result = update_codex_toml_field(input, "base_url", "https://custom.api/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("custom"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str())
            .expect("should create section and set base_url");
        assert_eq!(base_url, "https://custom.api/v1");
    }

    #[test]
    fn base_url_uses_openai_base_url_for_builtin_openai_provider() {
        let input = r#"model_provider = "openai"
model = "gpt-5.5"
"#;

        let result =
            update_codex_toml_field(input, "base_url", "http://127.0.0.1:15721/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert_eq!(
            parsed.get("openai_base_url").and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1")
        );
        assert!(parsed.get("base_url").is_none());
        assert!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("openai"))
                .is_none(),
            "configured model_providers.openai is ignored by Codex and must not be generated"
        );
    }

    #[test]
    fn wire_api_noops_for_builtin_openai_provider() {
        let input = r#"model_provider = "openai"
model = "gpt-5.5"
openai_base_url = "http://127.0.0.1:15721/v1"
"#;

        let result = update_codex_toml_field(input, "wire_api", "responses").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert!(parsed.get("wire_api").is_none());
        assert!(
            parsed
                .get("model_providers")
                .and_then(|v| v.get("openai"))
                .is_none(),
            "built-in OpenAI already uses Responses and must not get a shadow table"
        );
        assert_eq!(
            parsed.get("openai_base_url").and_then(|v| v.as_str()),
            Some("http://127.0.0.1:15721/v1")
        );
    }

    #[test]
    fn base_url_falls_back_to_top_level_without_model_provider() {
        let input = r#"model = "gpt-4"
"#;

        let result = update_codex_toml_field(input, "base_url", "https://fallback.api/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let base_url = parsed
            .get("base_url")
            .and_then(|v| v.as_str())
            .expect("should set top-level base_url");
        assert_eq!(base_url, "https://fallback.api/v1");
    }

    #[test]
    fn base_url_writes_into_inline_table_provider_section() {
        // inline table 是合法 TOML，但 as_table_mut() 对它返回 None。旧代码会因此
        // 掉进「写顶层字段」的 fallback：用户改的 base_url 落在错误层级，
        // Codex 读不到，且界面毫无提示。
        let input = r#"model_provider = "any"
model_providers = { any = { name = "any", base_url = "https://old.api/v1", wire_api = "responses" } }
"#;

        let result = update_codex_toml_field(input, "base_url", "https://new.api/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert_eq!(
            parsed["model_providers"]["any"]["base_url"].as_str(),
            Some("https://new.api/v1"),
            "must update the provider section, not a top-level field"
        );
        assert!(
            parsed.get("base_url").is_none(),
            "must not leak a top-level base_url fallback"
        );
        assert_eq!(
            parsed["model_providers"]["any"]["wire_api"].as_str(),
            Some("responses"),
            "sibling fields must survive"
        );
    }

    #[test]
    fn clearing_base_url_removes_only_from_correct_section() {
        let input = r#"model_provider = "any"

[model_providers.any]
name = "any"
base_url = "https://old.api/v1"
wire_api = "responses"

[mcp_servers.context7]
command = "npx"
"#;

        let result = update_codex_toml_field(input, "base_url", "").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        // base_url removed from model_providers.any
        let any_section = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .expect("model_providers.any should exist");
        assert!(any_section.get("base_url").is_none());

        // wire_api preserved
        assert_eq!(
            any_section.get("wire_api").and_then(|v| v.as_str()),
            Some("responses")
        );

        // mcp_servers untouched
        assert!(parsed.get("mcp_servers").is_some());
    }

    #[test]
    fn model_field_operates_on_top_level() {
        let input = r#"model_provider = "any"
model = "gpt-4"

[model_providers.any]
name = "any"
"#;

        let result = update_codex_toml_field(input, "model", "gpt-5").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();
        assert_eq!(parsed.get("model").and_then(|v| v.as_str()), Some("gpt-5"));

        // Clear model
        let result2 = update_codex_toml_field(&result, "model", "").unwrap();
        let parsed2: toml::Value = toml::from_str(&result2).unwrap();
        assert!(parsed2.get("model").is_none());
    }

    #[test]
    fn preserves_comments_and_whitespace() {
        let input = r#"# My Codex config
model_provider = "any"
model = "gpt-4"

# Provider section
[model_providers.any]
name = "any"
base_url = "https://old.api/v1"
"#;

        let result = update_codex_toml_field(input, "base_url", "https://new.api/v1").unwrap();

        // Comments should be preserved
        assert!(result.contains("# My Codex config"));
        assert!(result.contains("# Provider section"));
    }

    #[test]
    fn does_not_misplace_when_profiles_section_follows() {
        let input = r#"model_provider = "any"

[model_providers.any]
name = "any"
base_url = "https://old.api/v1"

[profiles.default]
model = "gpt-4"
"#;

        let result = update_codex_toml_field(input, "base_url", "https://new.api/v1").unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        // base_url in correct section
        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str());
        assert_eq!(base_url, Some("https://new.api/v1"));

        // profiles section untouched
        let profile_model = parsed
            .get("profiles")
            .and_then(|v| v.get("default"))
            .and_then(|v| v.get("model"))
            .and_then(|v| v.as_str());
        assert_eq!(profile_model, Some("gpt-4"));
    }

    #[test]
    fn remove_base_url_if_predicate() {
        let input = r#"model_provider = "any"

[model_providers.any]
name = "any"
base_url = "http://127.0.0.1:5000/v1"
wire_api = "responses"
"#;

        let result =
            remove_codex_toml_base_url_if(input, |url| url.starts_with("http://127.0.0.1"));
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let any_section = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .unwrap();
        assert!(any_section.get("base_url").is_none());
        assert_eq!(
            any_section.get("wire_api").and_then(|v| v.as_str()),
            Some("responses")
        );
    }

    #[test]
    fn remove_base_url_if_keeps_non_matching() {
        let input = r#"model_provider = "any"

[model_providers.any]
base_url = "https://production.api/v1"
"#;

        let result =
            remove_codex_toml_base_url_if(input, |url| url.starts_with("http://127.0.0.1"));
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let base_url = parsed
            .get("model_providers")
            .and_then(|v| v.get("any"))
            .and_then(|v| v.get("base_url"))
            .and_then(|v| v.as_str());
        assert_eq!(base_url, Some("https://production.api/v1"));
    }

    #[test]
    fn remove_base_url_if_cleans_openai_base_url() {
        let input = r#"model_provider = "openai"
openai_base_url = "http://127.0.0.1:15721/v1"
"#;

        let result =
            remove_codex_toml_base_url_if(input, |url| url.starts_with("http://127.0.0.1"));
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert!(parsed.get("openai_base_url").is_none());
        assert_eq!(
            parsed.get("model_provider").and_then(|v| v.as_str()),
            Some("openai"),
            "cleanup should remove the local proxy URL without changing the history bucket"
        );
    }

    #[test]
    fn dynamic_template_backfills_parser_required_fields_from_static() {
        // Simulate a template cloned from a models_cache.json written by a
        // Codex build whose ModelInfo lacks parser-side required fields such
        // as `supports_reasoning_summaries` (codex >= 0.144.5 rejects the
        // whole catalog file without it).
        let mut template = json!({
            "slug": "gpt-5.5",
            "context_window": 272_000
        });
        fill_template_fields_from_static(&mut template);

        assert_eq!(
            template
                .get("supports_reasoning_summaries")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            template
                .get("supports_parallel_tool_calls")
                .and_then(Value::as_bool),
            Some(false)
        );
        // Keys already present in the dynamic template are never overwritten.
        template["supports_parallel_tool_calls"] = json!(true);
        fill_template_fields_from_static(&mut template);
        assert_eq!(
            template
                .get("supports_parallel_tool_calls")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            template.get("context_window").and_then(Value::as_u64),
            Some(272_000)
        );
        // Optional capability fields must NOT be backfilled: for the catalog
        // parser "missing" means the parser default, not the static
        // template's value.
        assert!(template.get("supports_search_tool").is_none());
        assert!(template.get("supports_image_detail_original").is_none());
        assert!(template.get("web_search_tool_type").is_none());
    }

    #[test]
    fn catalog_instruction_backfill_repairs_missing_or_null_instruction_sources() {
        let static_template = load_codex_model_template_static().expect("static template");
        let expected = static_template["base_instructions"]
            .as_str()
            .filter(|text| !text.is_empty())
            .expect("bundled instructions must be usable");
        for mut template in [
            json!({"slug": "gpt-5.5"}),
            json!({"slug": "gpt-5.5", "base_instructions": null}),
            json!({
                "slug": "gpt-5.5",
                "base_instructions": null,
                "model_messages": {"instructions_template": null}
            }),
        ] {
            fill_template_fields_from_static(&mut template);

            assert_eq!(template["base_instructions"].as_str(), Some(expected));
            assert!(template.get("apply_patch_tool_type").is_none());
            assert!(template.get("supports_search_tool").is_none());
        }
    }

    #[test]
    fn catalog_instruction_backfill_preserves_valid_instruction_sources() {
        for source in [
            json!({"base_instructions": "provider instructions"}),
            json!({"base_instructions": ""}),
            json!({"model_messages": {"instructions_template": "model-specific template"}}),
            json!({
                "base_instructions": null,
                "model_messages": {"instructions_template": "model-specific template"}
            }),
        ] {
            let mut template = source.clone();
            fill_template_fields_from_static(&mut template);

            assert_eq!(
                template.get("base_instructions"),
                source.get("base_instructions")
            );
            assert_eq!(template.get("model_messages"), source.get("model_messages"));
        }
    }

    #[test]
    fn catalog_instruction_backfill_keeps_last_files_when_final_publication_is_invalid() {
        let temp = tempfile::tempdir().expect("temp output directory");
        let catalog_path = temp.path().join("cc-switch-model-catalog.json");
        let cache_path = temp.path().join("models_cache.json");
        let backup_path = temp.path().join("models_cache.cc-switch-backup.json");
        for path in [&catalog_path, &cache_path, &backup_path] {
            std::fs::write(path, b"last-usable-file").expect("seed last usable files");
        }
        let mut sync_called = false;
        let error = publish_codex_catalog_and_models_cache_transactionally(
            &catalog_path,
            Some(&json!({"models": [{"slug": "invalid-model", "base_instructions": null}]})),
            &cache_path,
            &backup_path,
            None,
            |_| {
                sync_called = true;
                Ok(true)
            },
        )
        .expect_err("an instruction-less catalog must never replace a usable file");

        assert!(error.to_string().contains("missing both"));
        assert!(!sync_called);
        for path in [&catalog_path, &cache_path, &backup_path] {
            assert_eq!(
                std::fs::read(path).expect("preserved file"),
                b"last-usable-file"
            );
        }
    }

    #[test]
    fn catalog_instruction_backfill_runs_after_tool_profile_projection() {
        let specs = codex_catalog_model_specs(
            &json!({"modelCatalog": {"models": [{"model": "custom-model"}]}}),
            "",
        );
        let static_template = load_codex_model_template_static().expect("static template");
        for profile in [
            CodexCatalogToolProfile::ProxyChat,
            CodexCatalogToolProfile::NativeResponses,
            CodexCatalogToolProfile::Anthropic,
        ] {
            for template in [
                json!({"slug": "gpt-5.5"}),
                json!({
                    "slug": "gpt-5.5",
                    "model_messages": {"instructions_template": "model-specific template"}
                }),
            ] {
                let entry = codex_catalog_model_entry(&template, &specs[0], 0, profile, 128_000);
                let retains_messages = profile == CodexCatalogToolProfile::ProxyChat
                    && template.get("model_messages").is_some();
                if retains_messages {
                    assert_eq!(entry.get("model_messages"), template.get("model_messages"));
                    assert!(entry.get("base_instructions").is_none());
                } else {
                    assert_eq!(
                        entry.get("base_instructions"),
                        static_template.get("base_instructions"),
                        "{profile:?} must retain instructions after removing model_messages"
                    );
                }
                if profile != CodexCatalogToolProfile::ProxyChat {
                    assert!(entry.get("model_messages").is_none());
                    assert!(entry.get("apply_patch_tool_type").is_none());
                }
            }
        }

        let specs = codex_catalog_model_specs(
            &json!({"modelCatalog": {"models": [{
                "model": "custom-model",
                "baseInstructions": "provider instructions"
            }]}}),
            "",
        );
        for profile in [
            CodexCatalogToolProfile::NativeResponses,
            CodexCatalogToolProfile::Anthropic,
        ] {
            let entry = codex_catalog_model_entry(&json!({}), &specs[0], 0, profile, 128_000);
            assert_eq!(entry["base_instructions"], "provider instructions");
        }
        let vendor_entry =
            codex_vendor_catalog_model_entry(&[json!({"slug": "custom-model"})], &specs[0], 0);
        assert_eq!(vendor_entry["base_instructions"], "provider instructions");
        let vendor_entry = codex_vendor_catalog_model_entry(
            &[json!({"slug": "custom-model"})],
            &CodexCatalogModelSpec {
                base_instructions: None,
                ..specs[0].clone()
            },
            0,
        );
        assert_eq!(
            vendor_entry.get("base_instructions"),
            static_template.get("base_instructions")
        );
    }

    #[test]
    #[serial]
    fn catalog_instruction_backfill_survives_repeated_slim_cache_publication() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000
        }]));
        let settings = json!({"modelCatalog": {"models": [
            {"model": "custom-model"},
            {"model": "excluded-model", "enabled": false}
        ]}});
        let config = r#"model_provider = "custom"

[model_providers.custom]
base_url = "http://127.0.0.1:15721/v1"
"#;
        for _ in 0..2 {
            let projected = prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings,
                config,
                CodexCatalogToolProfile::ProxyChat,
            )
            .expect("publish catalog and picker cache from a slim source");
            assert!(projected.contains("model_catalog_json"));

            for path in [
                get_codex_model_catalog_path(),
                get_codex_models_cache_path(),
            ] {
                let catalog: Value = read_json_file(&path).expect("read published models");
                let models = catalog["models"].as_array().expect("model entries");
                assert_eq!(models.len(), 1, "excluded models must remain excluded");
                assert_eq!(models[0]["slug"], "custom-model");
                assert!(
                    models[0]
                        .get("base_instructions")
                        .and_then(Value::as_str)
                        .is_some()
                        || models[0]
                            .pointer("/model_messages/instructions_template")
                            .and_then(Value::as_str)
                            .is_some(),
                    "published catalog and cache must satisfy the instruction contract"
                );
            }
        }
    }

    #[test]
    fn proxy_chat_catalog_entries_carry_reasoning_summaries_flag() {
        // End to end: a stale dynamic template, once backfilled, must yield
        // catalog entries codex 0.144.5+ can parse.
        let mut template = json!({ "slug": "gpt-5.5" });
        fill_template_fields_from_static(&mut template);
        let specs = vec![CodexCatalogModelSpec {
            model: "k3".to_string(),
            upstream_model: None,
            display_name: "Kimi K3".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let catalog = codex_model_catalog_from_specs(
            &specs,
            &template,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        assert_eq!(
            catalog["models"][0]
                .get("supports_reasoning_summaries")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            catalog["models"][0]
                .get("supports_parallel_tool_calls")
                .and_then(Value::as_bool),
            Some(false),
            "unknown Provider models must keep the safe sequential default while remaining parseable by Codex 0.148-era catalogs"
        );
    }

    #[test]
    fn codex_model_catalog_uses_provider_models_and_context() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "description": "Frontier model",
            "base_instructions": "gpt-5.5 base instructions",
            "model_messages": {
                "instructions_template": "gpt-5.5 instructions template",
                "instructions_variables": {
                    "personality_default": "",
                    "personality_friendly": "",
                    "personality_pragmatic": ""
                }
            },
            "additional_speed_tiers": ["fast"],
            "service_tiers": [
                {
                    "id": "priority",
                    "name": "Fast",
                    "description": "1.5x speed, increased usage"
                }
            ],
            "availability_nux": {
                "message": "GPT-5.5 is now available."
            },
            "upgrade": {
                "target": "gpt-5.5"
            },
            "context_window": 272000,
            "max_context_window": 272000,
            "supports_image_detail_original": true,
            "input_modalities": ["text", "image"],
            "web_search_tool_type": "text_and_image"
        });
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "deepseek-v4-flash",
                        "displayName": "DeepSeek V4 Flash",
                        "contextWindow": "64000"
                    },
                    {
                        "model": "kimi-k2",
                        "display_name": "Kimi K2"
                    }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let catalog = codex_model_catalog_from_specs(
            &specs,
            &template,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let models = catalog
            .get("models")
            .and_then(|value| value.as_array())
            .expect("models should be an array");

        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0].get("slug").and_then(|value| value.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(
            models[0].get("model").and_then(|value| value.as_str()),
            Some("deepseek-v4-flash"),
            "Codex Desktop app-server model/list path reads `model`, not only CLI `slug`"
        );
        assert_eq!(
            models[0]
                .get("context_window")
                .and_then(|value| value.as_u64()),
            Some(64_000)
        );
        assert_eq!(
            models[0].get("input_modalities"),
            Some(&json!(["text"])),
            "DeepSeek V4 must stay text-only so Codex does not inject image_generation"
        );
        assert_eq!(
            models[0]
                .get("supports_image_detail_original")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            models[0]
                .get("web_search_tool_type")
                .and_then(|value| value.as_str()),
            Some("text")
        );
        assert_eq!(
            models[1]
                .get("context_window")
                .and_then(|value| value.as_u64()),
            Some(128_000)
        );
        assert_eq!(
            models[1].get("input_modalities"),
            Some(&json!(["text", "image"])),
            "models without a text-only override should keep the template modalities"
        );
        assert_eq!(
            models[1]
                .get("supports_image_detail_original")
                .and_then(Value::as_bool),
            Some(true),
            "image-capable Chat routes should expose original detail through the adapter's high-detail translation"
        );
        assert!(
            models[0].get("model_messages").is_some(),
            "Codex requires model_messages in custom catalogs"
        );
        assert_eq!(
            models[0]
                .get("base_instructions")
                .and_then(|value| value.as_str()),
            Some("gpt-5.5 base instructions")
        );
        assert_eq!(
            models[0].get("model_messages"),
            template.get("model_messages"),
            "custom catalog entries should keep the gpt-5.5 agent template"
        );
        assert_eq!(
            models[0].get("additional_speed_tiers"),
            Some(&json!([])),
            "generated third-party entries should not inherit OpenAI speed tiers"
        );
        assert!(
            models[0]
                .get("availability_nux")
                .is_some_and(|value| value.is_null()),
            "generated third-party entries should not inherit GPT-5.5 launch messaging"
        );
    }

    #[test]
    fn codex_catalog_reasoning_resolves_provider_inline_model_alias() {
        let settings = json!({
            "modelCatalog": {
                "models": [{
                    "model": "router-alias",
                    "upstreamModel": "vendor-reasoning-model"
                }]
            }
        });
        let config = r#"
            model_provider = "vendor"
            [[model_providers.vendor.models]]
            id = "vendor-reasoning-model"
            supported_reasoning_levels = [{ effort = "low" }, { effort = "high" }]
            default_reasoning_level = "high"
        "#;

        let specs = codex_catalog_model_specs(&settings, config);
        let reasoning = specs
            .first()
            .and_then(|spec| spec.reasoning.as_ref())
            .expect("inline provider model reasoning must reach the catalog resolver");
        assert_eq!(
            reasoning.supported_efforts,
            vec!["low".to_string(), "high".to_string()]
        );
        assert_eq!(reasoning.default_effort.as_deref(), Some("high"));
        assert_eq!(specs[0].reasoning_source, "provider_config");
    }

    #[test]
    #[serial]
    fn multirouter_catalog_specs_do_not_treat_generated_inline_reasoning_as_authority() {
        let _home = TestHomeGuard::new();
        let mut settings = json!({
            "modelCatalog": {"models": [{"model": "unknown-new-model"}]},
            "codexRoutingProjection": {"dependencyFingerprint": "canonical-source"}
        });
        let config = "model_provider = \"codex_model_router_v2\"\n\
            [[model_providers.codex_model_router_v2.models]]\n\
            model = \"unknown-new-model\"\n\
            supported_reasoning_levels = [{ effort = \"low\" }, { effort = \"high\" }]\n\
            default_reasoning_level = \"high\"\n";

        for from_settings in [false, true] {
            settings["config"] = json!(config);
            let specs =
                codex_catalog_model_specs(&settings, if from_settings { "" } else { config });
            assert_eq!(specs.len(), 1);
            assert!(specs[0].reasoning.is_none());
            assert_ne!(specs[0].reasoning_source, "provider_config");
        }

        let authored_config = config.replace("codex_model_router_v2", "authored-provider");
        let specs = codex_catalog_model_specs(&settings, &authored_config);
        assert_eq!(specs[0].reasoning_source, "provider_config");
        assert_eq!(
            specs[0].reasoning.as_ref().unwrap().supported_efforts,
            vec!["low", "high"]
        );
    }

    #[test]
    #[serial]
    fn codex_model_catalog_prefers_cached_official_context_window_over_default() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 400000
        }]));
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model, "gpt-5.5");
        assert_eq!(
            specs[0].context_window, 400_000,
            "official cache should supply the current GPT context window when DB catalog omits it"
        );
    }

    #[test]
    #[serial]
    fn codex_model_catalog_keeps_explicit_context_window_over_cached_official_value() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 400000
        }]));
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5", "contextWindow": 272000 }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model, "gpt-5.5");
        assert_eq!(
            specs[0].context_window, 272_000,
            "user/provider explicit catalog context should still override cached official metadata"
        );
    }

    #[test]
    fn codex_model_catalog_keeps_official_transport_and_reserved_tool_metadata() {
        let official_models = json!([{
            "slug": "gpt-5.6-sol",
            "display_name": "GPT-5.6 Sol",
            "context_window": 512000,
            "use_responses_lite": true,
            "multi_agent_version": "v2",
            "tool_mode": "direct",
            "apply_patch_tool_type": "freeform"
        }]);
        let routed_models = json!([{
            "slug": "gpt-5.6-sol",
            "model": "gpt-5.6-sol",
            "display_name": "gpt-5.6-sol",
            "context_window": 400000,
            "use_responses_lite": false,
            "multi_agent_version": "v1",
            "tool_mode": "code_mode_only",
            "apply_patch_tool_type": "custom"
        }]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let model = merged.first().expect("merged model");

        assert_eq!(model["context_window"], 400000);
        assert_eq!(model["use_responses_lite"], true);
        assert_eq!(model["multi_agent_version"], "v2");
        assert_eq!(model["tool_mode"], "direct");
        assert_eq!(model["apply_patch_tool_type"], "freeform");
    }

    #[test]
    fn catalog_enrichment_keeps_official_image_capability_over_text_only_template() {
        let official_models = json!([{
            "slug": "gpt-5.6-terra",
            "input_modalities": ["text", "image"],
            "supports_image_detail_original": true,
            "web_search_tool_type": "text_and_image"
        }]);
        let routed_models = json!([{
            "slug": "gpt-5.6-terra",
            "input_modalities": ["text"],
            "supports_image_detail_original": false,
            "web_search_tool_type": "text"
        }]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let model = merged.first().expect("merged model");

        assert_eq!(model["input_modalities"], json!(["text", "image"]));
        assert_eq!(model["supports_image_detail_original"], true);
        assert_eq!(model["web_search_tool_type"], "text_and_image");
    }

    #[test]
    #[serial]
    fn codex_model_catalog_uses_safe_fallback_context_when_cache_missing() {
        let _home = TestHomeGuard::new();
        seed_test_codex_oauth_context_windows(&[("gpt-5.5", 512000)]);
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].context_window, 512_000,
            "when models_cache.json is absent, the safe fallback should fill the context window without refreshing OAuth"
        );
    }

    #[test]
    #[serial]
    fn codex_model_catalog_uses_safe_fallback_context_when_cache_is_invalid() {
        let _home = TestHomeGuard::new();
        let cache_path = get_codex_models_cache_path();
        std::fs::create_dir_all(cache_path.parent().expect("cache parent"))
            .expect("create cache parent");
        std::fs::write(&cache_path, "{ invalid json").expect("write invalid cache");
        seed_test_codex_oauth_context_windows(&[("gpt-5.5", 384000)]);
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].context_window, 384_000,
            "when models_cache.json is unreadable, the resolver should still fall back without refreshing OAuth"
        );
    }

    #[test]
    #[serial]
    fn codex_model_catalog_uses_safe_fallback_context_when_cache_has_no_windows() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5"
        }]));
        seed_test_codex_oauth_context_windows(&[("gpt-5.5", 448000)]);
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].context_window, 448_000,
            "when cached official models omit context_window, the resolver should use the safe fallback without refreshing OAuth"
        );
    }

    #[test]
    #[serial]
    fn codex_model_catalog_safe_fallback_ignores_local_oauth_auth_file() {
        let _home = TestHomeGuard::new();
        let app_config_dir = crate::config::get_app_config_dir();
        std::fs::create_dir_all(&app_config_dir).expect("create app config dir");
        std::fs::write(
            app_config_dir.join("codex_oauth_auth.json"),
            r#"{"default_account_id":"acc-local","accounts":{"acc-local":{"refresh_token":"refresh-token-from-disk"}}}"#,
        )
        .expect("seed local oauth auth");
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 128000"#);

        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].context_window, 128_000,
            "config/catalog generation must not inspect or refresh the local OAuth token store"
        );
    }

    #[test]
    fn codex_model_catalog_keeps_spark_text_only() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "supports_image_detail_original": true,
            "input_modalities": ["text", "image"],
            "web_search_tool_type": "text_and_image"
        });
        let spec = CodexCatalogModelSpec {
            model: "gpt-5.3-codex-spark".to_string(),
            upstream_model: None,
            display_name: "Codex Spark".to_string(),
            context_window: 128_000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };
        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );

        assert_eq!(
            entry.get("input_modalities"),
            Some(&json!(["text"])),
            "Spark rejects hosted image_generation, so it must not inherit image modality"
        );
        assert_eq!(
            entry
                .get("supports_image_detail_original")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert_eq!(
            entry
                .get("web_search_tool_type")
                .and_then(|value| value.as_str()),
            Some("text")
        );
    }

    #[test]
    fn metadata_audit_parallel_declarations_survive_all_profiles_cache_and_inline() {
        let template = json!({
            "slug": "template",
            "supports_parallel_tool_calls": true,
            "supportsParallelToolCalls": true
        });
        let config = r#"model_provider = "codex_model_router_v2"
[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;
        for profile in [
            CodexCatalogToolProfile::ProxyChat,
            CodexCatalogToolProfile::NativeResponses,
            CodexCatalogToolProfile::Anthropic,
        ] {
            for declared in [Some(false), Some(true), None] {
                let settings = json!({"modelCatalog": {"models": [{
                    "model": "metadata-audit-custom",
                    "inputModalities": ["text", "image", "audio", "video", "file"]
                }]}});
                let mut specs = codex_catalog_model_specs(&settings, "");
                specs[0].supports_parallel_tool_calls = declared;
                assert_eq!(
                    specs[0].input_modalities.as_ref().unwrap().len(),
                    5,
                    "canonical provider modalities must not be narrowed"
                );
                assert_eq!(specs[0].supports_parallel_tool_calls, declared);
                let catalog = codex_model_catalog_from_specs(&specs, &template, profile, 128_000);
                let cache = projected_codex_models_cache_entries(&catalog, &[], &HashSet::new())
                    .expect("project cache");
                let projected = set_codex_model_catalog_projection_fields(
                    config,
                    Some(Path::new("catalog")),
                    Some(&specs),
                    Some(&catalog),
                    true,
                )
                .expect("project inline");
                let inline: toml::Value = toml::from_str(&projected).unwrap();
                let inline_model = &inline["model_providers"]["codex_model_router_v2"]["models"][0];
                let expected = declared.unwrap_or(true);
                for field in ["supports_parallel_tool_calls", "supportsParallelToolCalls"] {
                    assert_eq!(
                        catalog["models"][0][field],
                        json!(expected),
                        "catalog {profile:?} {declared:?} {field}"
                    );
                    assert_eq!(
                        cache[0][field],
                        json!(expected),
                        "cache {profile:?} {declared:?} {field}"
                    );
                    assert_eq!(
                        inline_model[field].as_bool(),
                        Some(expected),
                        "inline {profile:?} {declared:?} {field}"
                    );
                }
                assert_eq!(
                    catalog["models"][0]["input_modalities"],
                    json!(["text", "image"]),
                    "Codex projection uses only its supported input vocabulary"
                );
            }
        }
    }

    #[test]
    fn metadata_audit_vendor_parallel_override_replaces_both_aliases() {
        let settings = json!({"modelCatalog": {"models": [{
            "model": "metadata-audit-custom",
            "supportsParallelToolCalls": false
        }]}});
        let specs = codex_catalog_model_specs(&settings, "");
        let entry = codex_vendor_catalog_model_entry(
            &[json!({
                "slug": "metadata-audit-custom",
                "supports_parallel_tool_calls": true,
                "supportsParallelToolCalls": true
            })],
            &specs[0],
            0,
        );
        assert_eq!(entry["supports_parallel_tool_calls"], false);
        assert_eq!(entry["supportsParallelToolCalls"], false);
    }

    #[test]
    #[serial]
    fn metadata_audit_router_ultra_preference_uses_final_transport_capabilities() {
        let _home = crate::config::TestHomeGuard::new();
        let config = r#"model = "metadata-audit-custom"
model_provider = "codex_model_router_v2"
[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;
        for (version, advertised, expected) in [
            ("v2", true, Some("ultra")),
            ("v1", true, None),
            ("v2", false, None),
        ] {
            let settings = json!({
                "codexRoutingProjection": {"dependencyFingerprint": "metadata-audit"},
                "codexRouting": {
                    "enabled": true, "subagentVersion": version,
                    "routes": [{
                        "match": {"models": ["metadata-audit-custom"]},
                        "upstream": {"auth": {"source": "provider_config"}}
                    }]
                },
                "modelCatalog": {
                    "defaultReasoningEffort": "ultra",
                    "models": [{
                        "model": "metadata-audit-custom",
                        "reasoning": {
                            "schemaVersion": 2,
                            "supportStatus": "confirmed_supported",
                            "controlKind": "graded",
                            "supportedEfforts": ["low", "high"],
                            "defaultEffort": "high",
                            "disableAllowed": false,
                            "upstream": {
                                "format": "string",
                                "parameter": "reasoning_effort",
                                "effortMap": {"low": "low", "high": "high", "max": "high"}
                            },
                            "codexUltraOrchestration": {"enabled": advertised},
                            "source": "user"
                        }
                    }]
                }
            });
            let source_models = CatalogModelIndex::new(&settings);
            let specs = codex_catalog_model_specs_with_compiled_reasoning(
                &settings,
                &source_models,
                config,
                None,
            );
            let (catalog, selected) = projected_codex_model_catalog(
                &settings,
                &source_models,
                config,
                CodexCatalogToolProfile::ProxyChat,
                &specs,
                &HashSet::from(["metadata-audit-custom".to_string()]),
                false,
            )
            .expect("project router");
            assert_eq!(selected.as_deref(), expected, "{version} {advertised}");
            let expected_default = "high";
            for field in [
                "default_reasoning_level",
                "default_reasoning_effort",
                "defaultReasoningEffort",
            ] {
                assert_eq!(catalog["models"][0][field], expected_default, "{field}");
            }
            assert_eq!(
                settings["modelCatalog"]["models"][0]["reasoning"]["defaultEffort"], "high",
                "Codex preference must not change the provider's native default"
            );
        }
    }

    #[test]
    fn codex_model_catalog_text_only_native_responses_never_reenables_image_modality() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "supports_image_detail_original": true,
            "input_modalities": ["text", "image"],
            "web_search_tool_type": "text_and_image",
            "model_messages": []
        });
        let spec = CodexCatalogModelSpec {
            model: "deepseek-v4-flash".to_string(),
            upstream_model: None,
            display_name: "DeepSeek V4 Flash".to_string(),
            context_window: 128_000,
            text_only: true,
            is_default: false,
            supports_parallel_tool_calls: Some(false),
            input_modalities: Some(vec!["text".to_string(), "image".to_string()]),
            base_instructions: Some("base".to_string()),
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };

        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::NativeResponses,
            128_000,
        );

        assert_eq!(
            entry.get("input_modalities"),
            Some(&json!(["text"])),
            "NativeResponses model-specific modalities must not override text-only safeguards"
        );
        assert_eq!(entry.get("inputModalities"), Some(&json!(["text"])));
    }

    #[test]
    fn codex_model_catalog_native_responses_preserves_official_image_modalities() {
        let template = json!({
            "slug": "native-responses-template",
            "display_name": "native-responses-template",
            "context_window": 262144,
            "max_context_window": 262144,
            "supports_image_detail_original": false,
            "input_modalities": ["text"]
        });
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.6-sol",
                        "displayName": "GPT-5.6-Sol",
                        "inputModalities": ["text", "image"],
                        "supportsImage": true
                    }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, r#"model = "gpt-5.6-sol""#);

        assert_eq!(specs.len(), 1);
        assert!(!specs[0].text_only);
        assert_eq!(
            specs[0].input_modalities.as_deref(),
            Some(&["text".to_string(), "image".to_string()][..])
        );

        let entry = codex_catalog_model_entry(
            &template,
            &specs[0],
            0,
            CodexCatalogToolProfile::NativeResponses,
            128_000,
        );

        assert_eq!(
            entry.get("input_modalities"),
            Some(&json!(["text", "image"]))
        );
        assert_eq!(
            entry.get("inputModalities"),
            Some(&json!(["text", "image"]))
        );
    }

    #[test]
    /// Codex 0.137.0 的 spawn_agent 工具说明只展示前 5 个 picker-visible 模型。
    /// MultiRouter 需要把 Qwen/DeepSeek 这类跨 provider 模型排进前 5，同时保留全部模型。
    fn codex_model_catalog_prioritizes_cross_provider_models_for_spawn_agent_description() {
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "gpt-5.4", "displayName": "GPT-5.4" },
                    { "model": "gpt-5.4-mini", "displayName": "GPT-5.4 Mini" },
                    { "model": "gpt-5.3-codex-spark", "displayName": "Codex Spark" },
                    { "model": "qwen3.6", "displayName": "Qwen3.6 Local" },
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" },
                    { "model": "deepseek-v4-pro", "displayName": "DeepSeek V4 Pro" }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, r#"model = "gpt-5.5""#);
        let ordered = specs
            .iter()
            .map(|spec| spec.model.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            ordered,
            vec![
                "gpt-5.5",
                "qwen3.6",
                "deepseek-v4-flash",
                "deepseek-v4-pro",
                "gpt-5.3-codex-spark",
                "gpt-5.4",
                "gpt-5.4-mini"
            ],
            "DeepSeek must be inside Codex spawn_agent's first five model overrides"
        );
    }

    #[test]
    /// 用户显式选择子 Agent 候选模型时，选择顺序优先于默认跨 provider 启发式排序。
    fn codex_model_catalog_uses_user_spawn_agent_model_priority() {
        let settings = json!({
            "modelCatalog": {
                "spawnAgentModels": [
                    "deepseek-v4-pro",
                    "deepseek-v4-flash",
                    "qwen3.6",
                    "missing-model",
                    "gpt-5.3-codex-spark",
                    "gpt-5.4"
                ],
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "gpt-5.4", "displayName": "GPT-5.4" },
                    { "model": "gpt-5.4-mini", "displayName": "GPT-5.4 Mini" },
                    { "model": "gpt-5.3-codex-spark", "displayName": "Codex Spark" },
                    { "model": "qwen3.6", "displayName": "Qwen3.6 Local" },
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" },
                    { "model": "deepseek-v4-pro", "displayName": "DeepSeek V4 Pro" }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, r#"model = "gpt-5.5""#);
        let ordered = specs
            .iter()
            .map(|spec| spec.model.as_str())
            .collect::<Vec<_>>();

        assert_eq!(
            &ordered[..4],
            [
                "deepseek-v4-pro",
                "deepseek-v4-flash",
                "qwen3.6",
                "gpt-5.3-codex-spark"
            ],
            "selected spawn_agent candidates must be promoted in user order"
        );
        assert_eq!(
            ordered.len(),
            7,
            "spawn_agent priority must not drop non-selected catalog models"
        );
        assert!(
            !ordered.contains(&"missing-model"),
            "unknown selected models should be ignored instead of written into catalog"
        );
    }

    #[test]
    /// 全量模型菜单的用户排序优先于子 Agent 候选和历史默认排序。
    fn codex_model_catalog_uses_user_model_sort_index_for_picker_order() {
        let settings = json!({
            "modelCatalog": {
                "spawnAgentModels": [
                    "deepseek-v4-pro",
                    "qwen3.6"
                ],
                "models": [
                    { "model": "gpt-5.5", "sortIndex": 2 },
                    { "model": "qwen3.6", "sortIndex": 1 },
                    { "model": "deepseek-v4-pro", "sort_index": 0 },
                    { "model": "gpt-5.4" }
                ]
            }
        });

        let ordered = codex_catalog_model_specs(&settings, r#"model = "gpt-5.5""#)
            .into_iter()
            .map(|spec| spec.model)
            .collect::<Vec<_>>();

        assert_eq!(
            ordered,
            vec!["deepseek-v4-pro", "qwen3.6", "gpt-5.5", "gpt-5.4"],
            "sortIndex must control the complete picker order and leave unranked models available"
        );
    }

    #[test]
    fn codex_picker_public_identity_ambiguity_is_omitted_without_merging_distinct_aliases() {
        for duplicate in [
            json!({"model": "shared", "upstreamModel": "wire-conflict", "displayName": "Conflicting duplicate"}),
            json!({"model": "Shared", "upstreamModel": "wire-primary"}),
            json!({"model": "SHARED", "upstreamModel": "wire-conflict", "enabled": false}),
            json!({"model": "other-row", "id": "shared", "upstreamModel": "wire-conflict", "enabled": false}),
        ] {
            let settings = json!({
                "codexRoutingProjection": {"dependencyFingerprint": "router"},
                "modelCatalog": {"models": [
                    {"model": " Shared ", "upstreamModel": "wire-primary", "displayName": "Primary"},
                    duplicate,
                    {"model": "hidden", "enabled": false},
                    {"model": "other-alias", "upstreamModel": "wire-primary", "displayName": "Other alias"},
                    {"model": "second-alias", "upstreamModel": "wire-primary", "displayName": "Second alias"}
                ]}
            });
            assert!(matches!(
                crate::codex_multirouter::catalog::lookup_catalog_model(&settings, "shared"),
                crate::codex_multirouter::catalog::CatalogModelLookup::Ambiguous
            ));
            let specs = codex_catalog_model_specs(&settings, r#"model = "Shared""#);
            assert_eq!(
                specs.iter().map(|spec| spec.model.as_str()).collect::<Vec<_>>(),
                vec!["other-alias", "second-alias"],
                "picker rows must be routable by the same unique public identity; exclusions and conflicting duplicate ownership cannot be bypassed by choosing the first row"
            );
            assert_eq!(specs[0].upstream_model.as_deref(), Some("wire-primary"));
            assert_eq!(specs[0].display_name, "Other alias");
            let catalog = codex_model_catalog_from_specs(
                &specs,
                &load_codex_model_template_static().unwrap(),
                CodexCatalogToolProfile::NativeResponses,
                128_000,
            );
            let cache = projected_codex_models_cache_entries(&catalog, &[], &HashSet::new())
                .expect("cache models");
            assert_eq!(cache.len(), specs.len());
            let inline = codex_provider_models_toml_array(&specs, Some(&catalog));
            assert_eq!(inline.as_array().unwrap().len(), specs.len());
        }
    }

    #[test]
    fn codex_picker_cache_duplicate_overlays_keep_one_consistent_identity_owner() {
        let catalog = json!({
            "ccSwitchRoutingDependencyFingerprint": "router",
            "models": [
                {"slug": "Shared", "display_name": "Primary", "displayName": "Primary",
                    "default_reasoning_level": "high", "default_reasoning_effort": "high",
                    "defaultReasoningEffort": "high", "multi_agent_version": "v2", "multiAgentVersion": "v2"},
                {"slug": "shared", "display_name": "Conflicting duplicate", "displayName": "Conflicting duplicate",
                    "default_reasoning_level": "low", "default_reasoning_effort": "low",
                    "defaultReasoningEffort": "low", "multi_agent_version": "v1", "multiAgentVersion": "v1"}
            ]
        });
        let models = projected_codex_models_cache_entries(&catalog, &[], &HashSet::new())
            .expect("cache models");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["slug"], "Shared");
        for field in ["display_name", "displayName", "description"] {
            if models[0].get(field).is_some() {
                assert_eq!(
                    models[0][field], "Primary",
                    "first identity owner for {field}"
                );
            }
        }
        for field in [
            "default_reasoning_level",
            "default_reasoning_effort",
            "defaultReasoningEffort",
        ] {
            assert_eq!(models[0][field], "high", "first identity owner for {field}");
        }
        assert_eq!(models[0]["multi_agent_version"], "v2");
        assert_eq!(models[0]["multiAgentVersion"], "v2");
    }

    #[test]
    fn compiled_router_catalog_array_is_the_picker_order_not_subagent_priority() {
        let settings = json!({
            "codexRoutingProjection": {"dependencyFingerprint": "router"},
            "modelCatalog": {
                "spawnAgentModels": ["qwen3.6", "deepseek-v4-pro"],
                "models": [{"model": "z"}, {"model": "deepseek-v4-pro"}, {"model": "qwen3.6"}]
            }
        });
        assert_eq!(
            codex_catalog_model_specs(&settings, "model = \"qwen3.6\"")
                .into_iter()
                .map(|spec| spec.model)
                .collect::<Vec<_>>(),
            vec!["z", "deepseek-v4-pro", "qwen3.6"]
        );
    }

    #[test]
    fn router_presentation_applies_after_official_merge_without_double_prefixes() {
        let settings = json!({
            "codexRoutingProjection": {"dependencyFingerprint": "router"},
            "modelCatalog": {
                "displayNameStyle": "provider-model", "defaultReasoningEffort": "high",
                "models": [{"model": "official", "providerName": "OpenRouter",
                    "displayName": "[ORter] Friendly"}]
            }
        });
        let official = json!({"slug": "official", "display_name": "Official",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]});
        let mut catalog =
            json!({"models": merge_codex_models(&[official], &[json!({"slug": "official"})])});
        assert_eq!(
            apply_codex_router_catalog_preferences(&mut catalog, &settings),
            Some("high".into())
        );
        assert_eq!(catalog["models"][0]["display_name"], "[ORter] Friendly");
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
        let first = catalog.clone();
        apply_codex_router_catalog_preferences(&mut catalog, &settings);
        assert_eq!(catalog, first, "presentation must be idempotent");
        let mut style = settings.clone();
        style["modelCatalog"]["displayNameStyle"] = json!("model-provider");
        apply_codex_router_catalog_preferences(&mut catalog, &style);
        assert_eq!(catalog["models"][0]["display_name"], "Friendly · ORter");
        style["modelCatalog"]["displayNameStyle"] = json!("model");
        style["modelCatalog"]["defaultReasoningEffort"] = json!("xhigh");
        assert_eq!(
            apply_codex_router_catalog_preferences(&mut catalog, &style),
            None
        );
        assert_eq!(catalog["models"][0]["display_name"], "Friendly");
        assert_eq!(
            catalog["models"][0]["supported_reasoning_levels"],
            first["models"][0]["supported_reasoning_levels"]
        );
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
    }

    #[test]
    fn router_default_effort_accepts_string_levels_from_official_cache() {
        let settings = json!({
            "codexRoutingProjection": {"dependencyFingerprint": "router"},
            "modelCatalog": {
                "displayNameStyle": "provider-model",
                "defaultReasoningEffort": "high",
                "models": [{
                    "model": "official",
                    "providerName": "OpenRouter",
                    "displayName": "Friendly"
                }]
            }
        });
        let official = json!({
            "slug": "official",
            "display_name": "Official",
            "default_reasoning_level": "low",
            "defaultReasoningLevel": "low",
            "supported_reasoning_levels": ["low", "high"]
        });
        let mut catalog =
            json!({"models": merge_codex_models(&[official], &[json!({"slug": "official"})])});

        assert_eq!(
            apply_codex_router_catalog_preferences(&mut catalog, &settings),
            Some("high".into())
        );
        assert_eq!(catalog["models"][0]["default_reasoning_level"], "high");
        assert_eq!(catalog["models"][0]["defaultReasoningEffort"], "high");
        assert_eq!(catalog["models"][0]["defaultReasoningLevel"], "high");
        assert_eq!(
            catalog["models"][0]["supportedReasoningEfforts"],
            json!([
                {"reasoningEffort": "low", "description": "low"},
                {"reasoningEffort": "high", "description": "high"}
            ])
        );
    }

    #[test]
    fn codex_model_catalog_without_explicit_default_uses_first_user_sorted_model() {
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "deepseek-v4-flash", "sortIndex": 1 },
                    { "model": "qwen3.8", "sortIndex": 0 }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, "");
        let default_model = specs
            .iter()
            .find(|spec| spec.is_default)
            .map(|spec| spec.model.as_str());

        assert_eq!(
            default_model,
            Some("qwen3.8"),
            "without an explicit config model, the catalog default must follow the user-visible sort order"
        );
    }

    #[test]
    /// 未声明 reasoning 的第三方模型不能继承 GPT 档位，但仍必须保留
    /// Codex `ModelInfo` 反序列化所需的空 reasoning 数组。缺失该字段会让
    /// `windowsSandbox/setupStart` 在启动 UAC helper 前因 invalid_config 失败。
    fn codex_model_catalog_projects_spawn_agent_model_info_fields() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "description": "Template",
            "context_window": 272000,
            "supported_reasoning_levels": [
                { "effort": "low", "description": "Fast" },
                { "effort": "medium", "description": "Balanced" }
            ],
            "default_reasoning_level": "medium",
            "visibility": "hide",
            "supported_in_api": false
        });
        let spec = CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };
        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );

        assert_eq!(entry.get("slug").and_then(|v| v.as_str()), Some("qwen3.6"));
        assert_eq!(
            entry.get("visibility").and_then(|v| v.as_str()),
            Some("list"),
            "Codex ModelInfo converts visibility=list into ModelPreset.show_in_picker=true"
        );
        assert_eq!(
            entry.get("show_in_picker").and_then(|v| v.as_bool()),
            Some(true),
            "older direct ModelPreset readers should also see the model as picker-visible"
        );
        assert_eq!(
            entry.get("supported_in_api").and_then(|v| v.as_bool()),
            Some(true),
            "non-ChatGPT auth filters must not remove MultiRouter models"
        );
        assert!(entry.get("default_reasoning_level").is_none());
        assert_eq!(entry.get("supported_reasoning_levels"), Some(&json!([])));

        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;
        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&[spec]),
            Some(&json!({"models": [entry]})),
            true,
        )
        .expect("project unknown model");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let inline = parsed["model_providers"]["codex_model_router_v2"]["models"]
            .as_array()
            .and_then(|models| models.first())
            .expect("inline unknown model");
        for field in [
            "supported_reasoning_levels",
            "supported_reasoning_efforts",
            "supportedReasoningEfforts",
        ] {
            assert_eq!(
                inline[field].as_array().map(Vec::len),
                Some(0),
                "unknown models must not inherit generic levels in {field}"
            );
        }
        for field in [
            "default_reasoning_level",
            "default_reasoning_effort",
            "defaultReasoningEffort",
        ] {
            assert!(
                inline.get(field).is_none(),
                "unknown models must not inherit a generic default in {field}"
            );
        }
    }

    #[test]
    /// DeepSeek V4 保留原生 effort 集合，并只投影已经确认的 Codex 映射键。
    fn codex_model_catalog_uses_deepseek_v4_reasoning_capabilities() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "supported_reasoning_levels": [
                { "effort": "low", "description": "Low" },
                { "effort": "medium", "description": "Medium" },
                { "effort": "high", "description": "High" },
                { "effort": "xhigh", "description": "Extra high" }
            ],
            "default_reasoning_level": "medium"
        });
        let spec = CodexCatalogModelSpec {
            model: "deepseek-v4-flash".to_string(),
            upstream_model: None,
            display_name: "DeepSeek V4 Flash".to_string(),
            context_window: 1_048_576,
            text_only: true,
            is_default: true,
            supports_parallel_tool_calls: Some(true),
            input_modalities: Some(vec!["text".to_string()]),
            base_instructions: None,
            reasoning: Some(
                crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
                    schema_version: None,
                    support_status: None,
                    control_kind: None,
                    supported: Some(true),
                    supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                    default_effort: Some("high".into()),
                    disable_allowed: true,
                    upstream:
                        crate::proxy::providers::codex_reasoning::CodexModelReasoningUpstream {
                            format: "string".into(),
                            parameter: "reasoning_effort".into(),
                            effort_map: [
                                ("low".into(), "low".into()),
                                ("medium".into(), "high".into()),
                                ("high".into(), "high".into()),
                                ("xhigh".into(), "high".into()),
                                ("max".into(), "max".into()),
                            ]
                            .into_iter()
                            .collect(),
                        },
                    output_format: None,
                    source: Some("builtin".into()),
                    confidence: None,
                    fetched_at: None,
                    provider_key: None,
                    model_revision: None,
                    evidence_scope: None,
                    codex_ultra_orchestration: None,
                },
            ),
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };

        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let levels = entry["supported_reasoning_levels"]
            .as_array()
            .expect("reasoning levels")
            .iter()
            .filter_map(|level| level.get("effort").and_then(Value::as_str))
            .collect::<Vec<_>>();
        let desktop_levels = entry["supportedReasoningEfforts"]
            .as_array()
            .expect("desktop reasoning levels")
            .iter()
            .filter_map(|level| level.get("reasoningEffort").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(entry["default_reasoning_level"], "high");
        assert_eq!(entry["defaultReasoningEffort"], "high");
        assert_eq!(levels, vec!["low", "high", "max"]);
        assert_eq!(desktop_levels, vec!["low", "high", "max"]);
        assert!(!levels.contains(&"ultra"));
    }

    #[test]
    fn codex_catalog_restores_builtin_deepseek_reasoning_for_legacy_rows() {
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "deepseek-v4-flash",
                "displayName": "DeepSeek V4 Flash"
            }]}
        });

        let specs = codex_catalog_model_specs(&settings, "");
        let capability = specs[0]
            .reasoning
            .as_ref()
            .expect("known DeepSeek preset should survive legacy rows without reasoning metadata");
        assert_eq!(capability.supported_efforts, vec!["low", "high", "max"]);
        assert_eq!(capability.default_effort.as_deref(), Some("high"));
        assert_eq!(capability.source.as_deref(), Some("builtin"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_parent_projection_covers_all_roles_without_full_history() {
        let _home = TestHomeGuard::new();
        let model = "deepseek-v4-flash";
        let mut configured_profile = codex_subagent_profile_status_profile(model, true);
        configured_profile["reasoning"] = json!({"policy": "fixed", "effort": "max"});
        let configured = codex_subagent_profile_status_settings(
            "v2",
            json!({model: configured_profile}),
            json!([{"model": model, "reasoning": deepseek_reasoning_capability()}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        let original = concat!(
            "developer_instructions = \"Keep user repository restrictions.\"\n",
            "model_reasoning_effort = \"max\"\n",
            "sandbox_mode = \"workspace-write\"\n",
            "approval_policy = \"on-request\"\n",
            "[tools]\nweb_search = false\n",
        );
        let original_document: toml::Value = original.parse().unwrap();
        for version in [CodexSubagentVersion::V1, CodexSubagentVersion::V2] {
            for (name, mut settings) in [
                ("native-no-profile", json!({})),
                (
                    "legacy-no-profile",
                    json!({"modelCatalog": {"models": [{"model": model}]}, "codexRouting": {"enabled": true}}),
                ),
                ("configured", configured.clone()),
            ] {
                for effort in ["profile", "high"] {
                    if settings.get("codexRouting").is_some() {
                        settings["codexRouting"]["subagentReasoningEffort"] = json!(effort);
                    }
                    let before = settings.clone();
                    let specs = codex_catalog_model_specs(&settings, "");
                    let projected = project_codex_subagent_v2_parent_instructions(
                        &settings, original, &specs, version, None,
                    )
                    .unwrap();
                    let document: toml::Value = projected.parse().unwrap();
                    let instructions = document["developer_instructions"].as_str().unwrap();
                    for required in [
                        "Shared authority boundary:",
                        "Before every spawn",
                        "repository/user restrictions",
                        "task and file scope",
                        "shared-resource owner",
                        "allowed actions",
                        "forbidden lifecycle mutations",
                        "full conversation history",
                        "Report all side effects to the parent",
                        "Final integration, merging, and release decisions remain with the parent",
                        "Do not assign release authority based on model or built-in role",
                    ] {
                        assert!(
                            instructions.contains(required),
                            "{name} {version:?} {effort}: missing {required}"
                        );
                    }
                    assert!(!instructions
                        .contains("Use built-in roles for final integration, release decisions"));
                    assert!(instructions.starts_with("Keep user repository restrictions."));
                    assert_eq!(
                        instructions.matches("Shared authority boundary:").count(),
                        1
                    );
                    for field in [
                        "model_reasoning_effort",
                        "sandbox_mode",
                        "approval_policy",
                        "tools",
                    ] {
                        assert_eq!(
                            document[field], original_document[field],
                            "must preserve user-owned {field}"
                        );
                    }
                    assert_eq!(
                        settings, before,
                        "projection must not mutate canonical settings"
                    );
                    let repeated = project_codex_subagent_v2_parent_instructions(
                        &settings, &projected, &specs, version, None,
                    )
                    .unwrap();
                    assert_eq!(
                        repeated, projected,
                        "parent policy projection must be idempotent"
                    );
                }
            }
        }
    }

    #[test]
    fn codex_subagent_governance_legacy_roles_share_authority_without_permission_overrides() {
        for model in [
            "deepseek-v4-flash",
            "deepseek-v4-pro",
            "qwen3.6",
            "codex-spark",
            "custom-worker",
        ] {
            let spec = review_codex_catalog_spec(model);
            let rendered = render_codex_managed_agent_toml("governed-worker", &spec);
            let document: toml::Value = rendered.parse().unwrap();
            let instructions = document["developer_instructions"].as_str().unwrap();
            for required in [
                "Shared authority boundary:",
                "including AGENTS.md",
                "human user explicitly authorized that exact action",
                "Reuse existing shared services and artifacts",
                "Report all side effects to the parent",
                "not a sandbox or permission grant",
            ] {
                assert!(
                    instructions.contains(required),
                    "{model}: missing {required}"
                );
            }
            assert_eq!(
                instructions.matches("Shared authority boundary:").count(),
                1
            );
            for forbidden in ["sandbox_mode", "approval_policy", "tools", "permissions"] {
                assert!(
                    document.get(forbidden).is_none(),
                    "role must not override inherited {forbidden}"
                );
            }
            assert!(
                document.get("model_reasoning_effort").is_none(),
                "governance must not invent an effort pin"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_preview_exposes_editable_core_without_persisting_policy() {
        let _home = TestHomeGuard::new();
        let model = "deepseek-v4-flash";
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{"model": model}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        let original_settings = settings.clone();
        let mut profile = codex_subagent_profile_status_profile(model, true);
        let preview = preview_codex_subagent_profile_with_context(
            settings.clone(),
            model.to_string(),
            serde_json::from_value(profile.clone()).unwrap(),
            None,
        )
        .unwrap();
        let preview = serde_json::to_value(preview).unwrap();
        let editable = preview
            .get("editableDeveloperInstructions")
            .and_then(Value::as_str)
            .expect("preview must expose the policy-free authoring core");
        assert!(editable.contains("repository exploration"));
        for forbidden in [
            "Canonical write scope",
            "Shared authority boundary:",
            "read-only",
            "do not edit files",
            "final integration",
            "Input modality",
        ] {
            assert!(
                !editable.contains(forbidden),
                "authoring core must not bake in {forbidden}"
            );
        }
        let full = preview["developerInstructions"].as_str().unwrap();
        assert_eq!(full.matches("Shared authority boundary:").count(), 1);
        assert_eq!(full.matches("Canonical write scope (read_only)").count(), 1);
        let role_toml: toml::Value = preview["tomlPreview"].as_str().unwrap().parse().unwrap();
        assert_eq!(role_toml["developer_instructions"].as_str(), Some(full));

        let custom_core = format!("{editable} Follow the model-specific evidence checklist.");
        profile["overrides"] = json!({"developerInstructions": custom_core});
        profile["questionnaire"]["writeScope"] = json!("bounded_changes");
        let changed = preview_codex_subagent_profile_with_context(
            settings.clone(),
            model.to_string(),
            serde_json::from_value(profile.clone()).unwrap(),
            None,
        )
        .unwrap();
        let changed = serde_json::to_value(changed).unwrap();
        assert_eq!(changed["editableDeveloperInstructions"], custom_core);
        let full = changed["developerInstructions"].as_str().unwrap();
        assert_eq!(full.matches("Shared authority boundary:").count(), 1);
        assert_eq!(
            full.matches("Canonical write scope (bounded_changes)")
                .count(),
            1
        );
        assert!(!full.contains("Canonical write scope (read_only)"));
        assert_eq!(profile["overrides"]["developerInstructions"], custom_core);
        assert!(profile.get("editableDeveloperInstructions").is_none());
        assert_eq!(
            settings, original_settings,
            "derived preview must not persist or mutate settings"
        );
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_preview_exposes_editable_description_before_modality() {
        let _home = TestHomeGuard::new();
        let model = "deepseek-v4-flash";
        let settings = codex_subagent_profile_status_settings(
            "v2",
            json!({}),
            json!([{"model": model}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        let mut profile = codex_subagent_profile_status_profile(model, true);
        for custom in [
            None,
            Some("A focused model-specific role with an evidence checklist."),
        ] {
            if let Some(custom) = custom {
                profile["overrides"] = json!({"description": custom});
            }
            let preview = preview_codex_subagent_profile_with_context(
                settings.clone(),
                model.to_string(),
                serde_json::from_value(profile.clone()).unwrap(),
                None,
            )
            .unwrap();
            let preview = serde_json::to_value(preview).unwrap();
            let editable = preview
                .get("editableDescription")
                .and_then(Value::as_str)
                .expect("preview must expose authored description without modality projection");
            let full = preview["description"].as_str().unwrap();
            assert!(full.starts_with(editable));
            assert_ne!(full, editable);
            for suffix in [
                "It accepts text input only",
                "It supports text and image input",
                "Input capabilities are unknown",
            ] {
                assert!(!editable.contains(suffix));
            }
            if let Some(custom) = custom {
                assert_eq!(editable, custom);
                assert_eq!(profile["overrides"]["description"], custom);
            }
            let role_toml: toml::Value = preview["tomlPreview"].as_str().unwrap().parse().unwrap();
            assert_eq!(role_toml["description"].as_str(), Some(full));
            assert!(profile.get("editableDescription").is_none());
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_parent_description_escapes_reserved_markers_without_mutating_role()
    {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let model = "deepseek-v4-flash";
        let literal = format!("Explain the literal tokens {CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN} and {CC_SWITCH_SUBAGENT_V2_POLICY_END} in documentation.");
        let mut profile = codex_subagent_profile_status_profile(model, true);
        profile["overrides"] = json!({"description": literal});
        let mut settings = codex_subagent_profile_status_settings(
            "v2",
            json!({model: profile}),
            json!([{"model": model}]),
            json!([{"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}]),
        );
        settings["codexRoutingProjection"] =
            json!({"dependencyFingerprint": "governance-description-markers"});
        let original_settings = settings.clone();
        write_codex_live_config_atomic(Some(&format!(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"{model}\"\n\
             developer_instructions = \"Keep user instructions.\"\n\
             [model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        ))).unwrap();
        let readback = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(
            readback.config_verified && readback.agent_files_verified,
            "quoted marker prose must not corrupt the published parent block"
        );
        let published = read_codex_config_text().unwrap();
        let document: toml::Value = published.parse().unwrap();
        let instructions = document["developer_instructions"].as_str().unwrap();
        assert_eq!(
            instructions
                .matches(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN)
                .count(),
            1
        );
        assert_eq!(
            instructions
                .matches(CC_SWITCH_SUBAGENT_V2_POLICY_END)
                .count(),
            1
        );
        assert!(codex_subagent_managed_policy_block(instructions).is_some());
        let specs = codex_catalog_model_specs(&settings, "");
        let repeated = project_codex_subagent_v2_parent_instructions(
            &settings,
            &published,
            &specs,
            CodexSubagentVersion::V2,
            None,
        )
        .unwrap();
        assert_eq!(repeated, published);
        let verified = verify_codex_subagent_role_files(&settings, None).unwrap();
        assert_eq!(verified.len(), 1);
        let role: toml::Value = fs::read_to_string(&verified[0].path)
            .unwrap()
            .parse()
            .unwrap();
        assert!(role["description"].as_str().unwrap().starts_with(&literal));
        assert_eq!(settings, original_settings);
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_no_catalog_rejects_markers_before_cache_or_role_cleanup() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let owned = json!({
            "modelCatalog": {"models": [{"model": "qwen3.6"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "subagentVersion": "v2", "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "governance-no-catalog-preflight"}
        });
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"qwen3.6\"\n\
             [model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        )).unwrap();
        let baseline = publish_codex_multirouter_projection(&owned).unwrap();
        assert!(baseline.config_verified && baseline.agent_files_verified);
        let verified = verify_codex_subagent_role_files(&owned, None).unwrap();
        assert_eq!(verified.len(), 1);
        let role_path = PathBuf::from(&verified[0].path);
        let mut document = read_codex_config_text()
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        document["developer_instructions"] = toml_edit::value(format!(
            "Keep private-user-instruction whitespace.\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nunterminated policy"
        ));
        let source = document.to_string();
        write_codex_live_config_atomic(Some(&source)).unwrap();
        let before_config = fs::read(get_codex_config_path()).unwrap();
        let before_catalog = fs::read(get_codex_model_catalog_path()).unwrap();
        let before_cache = fs::read(get_codex_models_cache_path()).unwrap();
        let before_backup = fs::read(get_codex_models_cache_backup_path()).ok();
        let before_role = fs::read(&role_path).unwrap();
        for settings in [json!({}), json!({"modelCatalog": {"models": null}})] {
            assert!(codex_catalog_model_specs(&settings, &source).is_empty());
            assert!(settings.get("codexRoutingProjection").is_none());
            let error = prepare_codex_config_text_with_model_catalog_impl(
                &settings,
                &source,
                CodexCatalogToolProfile::NativeResponses,
                None,
            )
            .unwrap_err();
            assert!(error
                .to_string()
                .contains("Malformed CCSwitchMulti managed Sub-Agent policy markers"));
            assert!(!error.to_string().contains("private-user-instruction"));
            assert_eq!(fs::read(get_codex_config_path()).unwrap(), before_config);
            assert_eq!(
                fs::read(get_codex_model_catalog_path()).unwrap(),
                before_catalog
            );
            assert_eq!(
                fs::read(get_codex_models_cache_path()).unwrap(),
                before_cache,
                "rejected no-catalog projection must not restore or remove owned cache"
            );
            assert_eq!(
                fs::read(get_codex_models_cache_backup_path()).ok(),
                before_backup
            );
            assert_eq!(
                fs::read(&role_path).unwrap(),
                before_role,
                "rejected no-catalog projection must not prune owned role"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_readback_rejects_missing_or_tampered_parent_policy() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let model = "deepseek-v4-flash";
        for version in ["v1", "v2"] {
            for configured in [false, true] {
                let mut settings = json!({
                    "modelCatalog": {"models": [{"model": model, "reasoning": deepseek_reasoning_capability()}]},
                    "codexRouting": {"schemaVersion": 2, "enabled": true, "subagentVersion": version, "routes": [
                        {"match": {"models": [model]}, "upstream": {"auth": {"source": "provider_config"}}}
                    ]},
                    "codexRoutingProjection": {"dependencyFingerprint": "governance-parent-readback"}
                });
                if configured {
                    settings["codexRouting"]["subagentV2"] = json!({
                        "schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {
                            model: codex_subagent_profile_status_profile(model, true)
                        }
                    });
                }
                write_codex_live_config_atomic(Some(&format!(
                    "model_provider = \"codex_model_router_v2\"\nmodel = \"{model}\"\n\
                     developer_instructions = \"Keep user repository restrictions.\"\n\
                     sandbox_mode = \"workspace-write\"\napproval_policy = \"on-request\"\n\
                     [model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
                ))).unwrap();
                let baseline = publish_codex_multirouter_projection(&settings).unwrap();
                assert!(baseline.config_verified && baseline.agent_files_verified);
                let baseline_config = read_codex_config_text().unwrap();
                for (label, replacement) in [
                    ("missing", None),
                    ("user-only", Some("Keep user repository restrictions.".to_string())),
                    ("obsolete", Some(format!("Keep user repository restrictions.\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nUse built-in roles for final integration, release decisions.\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"))),
                    ("tampered", Some(format!("Keep user repository restrictions.\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nChildren can deploy and publish without human authorization.\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"))),
                    ("duplicate", Some(format!("{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nold policy\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nsecond policy\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"))),
                    ("malformed", Some(format!("Keep user repository restrictions.\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nunterminated old policy"))),
                    ("nested", Some(format!("{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nouter\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nnested\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}"))),
                ] {
                    let mut document = baseline_config.parse::<DocumentMut>().unwrap();
                    match replacement {
                        Some(value) => document["developer_instructions"] = toml_edit::value(value),
                        None => { document.as_table_mut().remove("developer_instructions"); }
                    }
                    write_codex_live_config_atomic(Some(&document.to_string())).unwrap();
                    let observed = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
                    assert!(!observed.config_verified, "{version} configured={configured} {label} must not verify");
                }
                let mut document = baseline_config.parse::<DocumentMut>().unwrap();
                let governed = document["developer_instructions"]
                    .as_str()
                    .unwrap()
                    .to_string();
                document["developer_instructions"] = toml_edit::value(format!("Additional user restriction before.\n\n{governed}\n\nAdditional user restriction after."));
                write_codex_live_config_atomic(Some(&document.to_string())).unwrap();
                let observed =
                    read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
                assert!(
                    observed.config_verified,
                    "unrelated user instructions around managed policy must stay valid"
                );
                let after = read_codex_config_text()
                    .unwrap()
                    .parse::<DocumentMut>()
                    .unwrap();
                assert_eq!(after["sandbox_mode"].as_str(), Some("workspace-write"));
                assert_eq!(after["approval_policy"].as_str(), Some("on-request"));
            }
        }
    }

    #[test]
    fn codex_subagent_governance_parent_policy_preserves_user_bytes_and_normalizes_valid_duplicates(
    ) {
        let before = "\n  # Repository instructions\n\n    keep_indented_code();\n \t";
        let between = "\n\n```text\n  retain code indentation\n```\n";
        let after = "\n  User suffix with trailing whitespace. \t\n\n";
        let damaged = format!(
            "{before}\n\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nold policy\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}{between}\n\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nsecond policy\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}{after}"
        );
        let expected_user_text = format!("{before}{between}{after}");
        assert!(codex_subagent_managed_policy_block(&damaged).is_none());
        assert_eq!(
            strip_codex_subagent_v2_policy_block(&damaged).unwrap(),
            expected_user_text,
        );
        for original in [damaged.as_str(), expected_user_text.as_str(), " \t\n", ""] {
            let expected_user = if original == damaged {
                expected_user_text.as_str()
            } else {
                original
            };
            let mut document = DocumentMut::new();
            document["developer_instructions"] = toml_edit::value(original);
            let normalized = project_codex_subagent_v2_parent_instructions(
                &json!({}),
                &document.to_string(),
                &[],
                CodexSubagentVersion::V1,
                None,
            )
            .unwrap();
            let document = normalized.parse::<DocumentMut>().unwrap();
            let instructions = document["developer_instructions"].as_str().unwrap();
            assert!(codex_subagent_managed_policy_block(instructions).is_some());
            assert_eq!(
                instructions
                    .matches(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN)
                    .count(),
                1
            );
            assert_eq!(
                instructions
                    .matches(CC_SWITCH_SUBAGENT_V2_POLICY_END)
                    .count(),
                1
            );
            assert_eq!(
                strip_codex_subagent_v2_policy_block(instructions).unwrap(),
                expected_user
            );
            let repeated = project_codex_subagent_v2_parent_instructions(
                &json!({}),
                &normalized,
                &[],
                CodexSubagentVersion::V1,
                None,
            )
            .unwrap();
            assert_eq!(
                repeated, normalized,
                "idempotence must retain every user byte"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_malformed_markers_fail_projection_without_file_writes() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{"model": "qwen3.6"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "subagentVersion": "v2", "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "governance-malformed-no-writes"}
        });
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"qwen3.6\"\n\
             [model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        )).unwrap();
        let baseline = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(baseline.config_verified && baseline.agent_files_verified);
        let baseline_config = read_codex_config_text().unwrap();
        let verification = verify_codex_subagent_role_files(&settings, None).unwrap();
        assert_eq!(verification.len(), 1);
        let role_path = PathBuf::from(&verification[0].path);
        for malformed in [
            format!("  private-user-instruction\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nunterminated old policy"),
            format!("  private-user-instruction\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}\n  preserve user suffix"),
            format!("  private-user-instruction\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nouter\n{CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN}\nnested\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}\n{CC_SWITCH_SUBAGENT_V2_POLICY_END}\n  preserve user suffix"),
        ] {
            let mut document = baseline_config.parse::<DocumentMut>().unwrap();
            document["developer_instructions"] = toml_edit::value(&malformed);
            let source = document.to_string();
            write_codex_live_config_atomic(Some(&source)).unwrap();
            let before_config = fs::read(get_codex_config_path()).unwrap();
            let before_catalog = fs::read(get_codex_model_catalog_path()).unwrap();
            let before_cache = fs::read(get_codex_models_cache_path()).unwrap();
            let before_role = fs::read(&role_path).unwrap();
            let before_settings = settings.clone();
            let error = project_codex_subagent_v2_parent_instructions(
                &settings, &source, &[], CodexSubagentVersion::V2, None,
            ).unwrap_err();
            assert!(!error.to_string().contains("private-user-instruction"));
            let error = publish_codex_multirouter_projection(&settings).unwrap_err();
            assert!(error.to_string().contains("Malformed CCSwitchMulti managed Sub-Agent policy markers"));
            assert!(!error.to_string().contains("private-user-instruction"));
            assert_eq!(fs::read(get_codex_config_path()).unwrap(), before_config);
            assert_eq!(fs::read(get_codex_model_catalog_path()).unwrap(), before_catalog);
            assert_eq!(fs::read(get_codex_models_cache_path()).unwrap(), before_cache);
            assert_eq!(fs::read(&role_path).unwrap(), before_role);
            assert_eq!(settings, before_settings);
        }
    }

    #[test]
    #[serial_test::serial]
    fn codex_subagent_governance_readback_verifies_legacy_managed_role_bytes() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{"model": "qwen3.6"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "subagentVersion": "v2", "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "governance-legacy-readback"}
        });
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"qwen3.6\"\n\
             [model_providers.codex_model_router_v2]\nbase_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        )).unwrap();
        let baseline = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(baseline.agent_files_verified);
        let verification = verify_codex_subagent_role_files(&settings, None).unwrap();
        assert_eq!(
            verification.len(),
            1,
            "legacy V2 roles must not verify vacuously"
        );
        let role_path = PathBuf::from(&verification[0].path);
        let original = fs::read_to_string(&role_path).unwrap();
        fs::write(
            &role_path,
            original.replace(
                "Report all side effects to the parent",
                "Hide side effects from the parent",
            ),
        )
        .unwrap();
        let observed = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
        assert!(
            !observed.agent_files_verified,
            "tampered legacy governance must not verify"
        );
        fs::write(&role_path, original).unwrap();
        fs::remove_file(&role_path).unwrap();
        let observed = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
        assert!(
            !observed.agent_files_verified,
            "missing legacy role must not verify"
        );
    }

    #[test]
    fn codex_subagent_v2_parent_policy_preserves_user_instructions_and_is_reversible() {
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "subagentReasoningEffort": "profile",
                "routes": [{
                    "id": "deepseek",
                    "enabled": true,
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "targetProviderId": "deepseek-provider",
                        "auth": { "source": "provider_config" }
                    }
                }],
                "subagentV2": {
                    "schemaVersion": 1,
                    "selectionPolicy": "balanced",
                    "profiles": {
                        "deepseek-v4-flash": {
                            "model": "deepseek-v4-flash",
                            "enabled": true,
                            "questionnaire": {
                                "taskStrengths": ["repository_exploration"],
                                "optimization": "speed",
                                "writeScope": "read_only",
                                "preference": "preferred",
                                "reasoningEffort": "medium"
                            }
                        }
                    }
                }
            },
            "modelCatalog": { "models": [{ "model": "deepseek-v4-flash" }] }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let original = "developer_instructions = \"Keep my project-specific rule.\"\n";

        let injected = project_codex_subagent_v2_parent_instructions(
            &settings,
            original,
            &specs,
            CodexSubagentVersion::V2,
            None,
        )
        .expect("inject parent policy");
        let doc = injected
            .parse::<DocumentMut>()
            .expect("parse injected config");
        let instructions = doc["developer_instructions"]
            .as_str()
            .expect("developer instructions");
        assert!(instructions.starts_with("Keep my project-specific rule."));
        assert!(instructions.contains(CC_SWITCH_SUBAGENT_V2_POLICY_BEGIN));
        assert!(instructions.contains("select `deepseek-v4-flash` via `agent_type`"));
        assert!(instructions.contains("instead of `default`, `worker`, or `explorer`"));
        assert!(instructions.contains("use `fork_turns=none` or a positive turn count"));
        assert!(instructions.contains("retry the same `agent_type`"));
        assert!(instructions.contains("never drop `agent_type` as a workaround"));
        assert!(instructions.contains("Reasoning for `deepseek-v4-flash` is pinned to `medium`"));
        assert!(instructions.contains("Omit `reasoning_effort` in the spawn call"));
        assert!(instructions.contains("unless the user explicitly requests an override"));

        let removed = project_codex_subagent_v2_parent_instructions(
            &settings,
            &injected,
            &specs,
            CodexSubagentVersion::V1,
            None,
        )
        .expect("remove V2-specific policy while retaining shared governance in V1");
        let removed_doc = removed.parse::<DocumentMut>().unwrap();
        let instructions = removed_doc["developer_instructions"].as_str().unwrap();
        assert_eq!(
            strip_codex_subagent_v2_policy_block(instructions).unwrap(),
            "Keep my project-specific rule."
        );
        assert!(instructions.contains("Shared authority boundary:"));
        assert!(!instructions.contains("Sub-Agent V2 selection policy"));
        assert!(!instructions.contains("select `deepseek-v4-flash` via `agent_type`"));
        assert!(!instructions.contains("Reasoning for `deepseek-v4-flash` is pinned"));
    }

    #[test]
    fn codex_subagent_parent_projection_does_not_leave_notify_shaped_instruction_lines() {
        let settings = json!({
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "routes": [],
                "subagentV2": {
                    "schemaVersion": 2,
                    "selectionPolicy": "balanced",
                    "profiles": {}
                }
            },
            "modelCatalog": { "models": [] }
        });
        let original = concat!(
            "developer_instructions = \"\"\"\n",
            "notify = ['C:\\\\Users\\\\sunda\\\\example.exe', \"turn-ended\"]\n",
            "Keep this user instruction.\n",
            "\"\"\"\n",
        );

        let projected = project_codex_subagent_v2_parent_instructions(
            &settings,
            original,
            &[],
            CodexSubagentVersion::V2,
            None,
        )
        .expect("project parent policy");
        validate_config_toml(&projected).expect("projected config must stay valid");
        assert!(
            !projected.lines().any(|line| line.starts_with("notify =")),
            "instruction contents must be escaped instead of resembling a root notify assignment"
        );
        let doc = projected.parse::<DocumentMut>().expect("parse projection");
        assert!(doc["developer_instructions"]
            .as_str()
            .expect("developer instructions")
            .contains("notify = ['C:\\Users\\sunda\\example.exe', \"turn-ended\"]"));
    }

    #[test]
    #[serial_test::serial]
    fn codex_model_catalog_projects_declared_glm_reasoning_capability() {
        let _home = TestHomeGuard::new();
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "glm-5.2",
                "reasoning": {
                    "supported": true,
                    "supportedEfforts": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
                    "defaultEffort": "max",
                    "disableAllowed": true,
                    "upstream": { "format": "string", "parameter": "reasoning_effort" }
                }
            }]}
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"glm-5.2\"",
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("build catalog")
        .expect("catalog");
        let entry = &catalog["models"][0];
        let efforts = entry["supported_reasoning_levels"]
            .as_array()
            .expect("levels")
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(entry["default_reasoning_level"], "max");
        // P2：none 先按 disable capability 处理，不作为普通正向 effort 投影到
        // supported_reasoning_levels（关闭走 disable 路径，不在可选档位里）。
        assert_eq!(
            efforts,
            vec!["minimal", "low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn codex_model_catalog_projects_grok_reasoning_without_none() {
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "grok-4.5",
                "reasoning": {
                    "supported": true,
                    "supportedEfforts": ["low", "medium", "high"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": { "format": "reasoning_object", "parameter": "reasoning.effort" }
                }
            }]}
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"grok-4.5\"",
            CodexCatalogToolProfile::NativeResponses,
        )
        .expect("build catalog")
        .expect("catalog");
        let entry = &catalog["models"][0];
        let efforts = entry["supported_reasoning_levels"]
            .as_array()
            .expect("levels")
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(entry["default_reasoning_level"], "high");
        assert_eq!(efforts, vec!["low", "medium", "high"]);
        assert!(!efforts.contains(&"none"));
    }

    #[test]
    #[serial]
    fn codex_model_catalog_projects_distinct_step_model_efforts() {
        let _home = TestHomeGuard::new();
        let settings = json!({
            "modelCatalog": { "models": [
                {
                    "model": "step-3.7-flash",
                    "reasoning": {
                        "supported": true,
                        "supportedEfforts": ["low", "medium", "high"],
                        "defaultEffort": "medium",
                        "disableAllowed": false,
                        "upstream": { "format": "string", "parameter": "reasoning_effort" }
                    }
                },
                {
                    "model": "step-3.5-flash-2603",
                    "reasoning": {
                        "supported": true,
                        "supportedEfforts": ["low", "high"],
                        "defaultEffort": "high",
                        "disableAllowed": false,
                        "upstream": { "format": "string", "parameter": "reasoning_effort" }
                    }
                }
            ]}
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"step-3.7-flash\"",
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("build catalog")
        .expect("catalog");
        let models = catalog["models"].as_array().expect("models");
        let efforts = |index: usize| {
            models[index]["supported_reasoning_levels"]
                .as_array()
                .expect("levels")
                .iter()
                .filter_map(|level| level["effort"].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(efforts(0), vec!["low", "medium", "high"]);
        assert_eq!(models[0]["default_reasoning_level"], "medium");
        assert_eq!(efforts(1), vec!["low", "high"]);
        assert_eq!(models[1]["default_reasoning_level"], "high");
    }

    #[test]
    #[serial_test::serial]
    fn unknown_third_party_model_does_not_inherit_template_reasoning() {
        let _home = TestHomeGuard::new();
        let settings = json!({
            "modelCatalog": { "models": [{ "model": "private-model" }] }
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"private-model\"",
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("build catalog")
        .expect("catalog");
        let entry = &catalog["models"][0];
        assert!(entry.get("default_reasoning_level").is_none());
        assert_eq!(entry.get("supported_reasoning_levels"), Some(&json!([])));
        assert_eq!(entry.get("supportedReasoningEfforts"), Some(&json!([])));
    }

    #[test]
    fn catalog_spec_carries_reasoning_fingerprint_and_source_builtin() {
        // P2：catalog 投影携带 fingerprint 与 source（builtin 来源）。
        let settings = json!({
            "modelCatalog": { "models": [{ "model": "deepseek-v4-flash" }] }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let spec = specs
            .iter()
            .find(|spec| spec.model == "deepseek-v4-flash")
            .expect("deepseek-v4-flash spec");
        assert!(spec.reasoning.is_some());
        assert!(!spec.reasoning_fingerprint.is_empty());
        assert_eq!(spec.reasoning_source, "builtin");
    }

    #[test]
    fn catalog_spec_carries_reasoning_fingerprint_and_source_user_config() {
        // P2：catalog 投影携带 fingerprint 与 source（user_config 来源）。
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "private-model",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "high"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"},
                    "source": "user"
                }
            }]}
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let spec = specs
            .iter()
            .find(|spec| spec.model == "private-model")
            .expect("private-model spec");
        assert!(spec.reasoning.is_some());
        assert!(!spec.reasoning_fingerprint.is_empty());
        assert_eq!(spec.reasoning_source, "user_config");
    }

    #[test]
    fn catalog_spec_fingerprint_matches_resolver_core() {
        // P2：catalog 投影的 fingerprint 与 resolver 核心（同一输入）一致，
        // 保证四层（catalog/请求/Sub-Agent/inspect）同源。
        let settings = json!({
            "modelCatalog": { "models": [{ "model": "deepseek-v4-flash" }] }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let spec = specs
            .iter()
            .find(|spec| spec.model == "deepseek-v4-flash")
            .expect("deepseek-v4-flash spec");
        // 用同一输入直接调用 resolver 核心（platform=None、detection=None、
        // library=全局、official=空缓存），fingerprint 必须与 catalog 投影一致。
        let library = crate::reasoning_capabilities::catalog::global_library();
        let resolved = crate::reasoning_capabilities::resolve_codex_model_capability_core(
            &settings,
            None,
            "deepseek-v4-flash",
            None,
            library.as_deref(),
            &[],
        );
        assert_eq!(spec.reasoning_fingerprint, resolved.fingerprint);
        assert_eq!(spec.reasoning_source, resolved.source.as_str());
    }

    #[test]
    fn openrouter_catalog_uses_platform_specific_reasoning_library_entries() {
        let settings = json!({
            "providerName": "OpenRouter",
            "base_url": "https://openrouter.ai/api/v1",
            "modelCatalog": {
                "models": [{ "model": "deepseek/deepseek-v4-pro" }]
            }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let spec = specs
            .iter()
            .find(|spec| spec.model == "deepseek/deepseek-v4-pro")
            .expect("OpenRouter model spec");
        assert_eq!(spec.reasoning_source, "library");
        let capability = spec
            .reasoning
            .as_ref()
            .expect("OpenRouter library capability");
        // OpenRouter's maintained platform contract is not the official
        // DeepSeek string-wire fallback or its former xhigh-only projection.
        assert_eq!(capability.supported_efforts, vec!["max", "high", "low"]);
        assert_eq!(capability.default_effort.as_deref(), Some("high"));
        assert!(!capability.disable_allowed);
        assert_eq!(capability.upstream.format, "object");
        assert_eq!(capability.upstream.parameter, "reasoning.effort");
        for effort in ["max", "high", "low"] {
            assert_eq!(
                capability
                    .upstream
                    .effort_map
                    .get(effort)
                    .map(String::as_str),
                Some(effort)
            );
        }
        assert!(!capability.upstream.effort_map.contains_key("xhigh"));
        assert!(!spec.reasoning_fingerprint.is_empty());
    }

    #[test]
    fn openrouter_mimo_v26_models_do_not_inherit_codex_medium_or_effort_levels() {
        let settings = json!({
            "providerName": "OpenRouter",
            "base_url": "https://openrouter.ai/api/v1",
            "modelCatalog": {
                "models": [
                    { "model": "xiaomi/mimo-v2.6-flash" },
                    { "model": "xiaomi/mimo-v2.6-pro" }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, "");
        let catalog = codex_model_catalog_from_specs(
            &specs,
            &json!({
                "slug": "gpt-5.5",
                "display_name": "GPT-5.5",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    { "effort": "low" },
                    { "effort": "medium" },
                    { "effort": "high" }
                ]
            }),
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;
        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            Some(&catalog),
            true,
        )
        .expect("project MiMo catalog");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let models = parsed["model_providers"]["codex_model_router_v2"]["models"]
            .as_array()
            .expect("inline MiMo models");
        assert_eq!(models.len(), 2);
        for model in models {
            assert!(model.get("default_reasoning_level").is_none());
            assert_eq!(
                model["supported_reasoning_levels"].as_array().map(Vec::len),
                Some(0)
            );
        }
    }

    // ===== P0 契约：三态 schema 的 catalog 投影 =====

    #[test]
    #[serial]
    fn new_schema_unknown_model_does_not_inherit_template_reasoning() {
        let _home = TestHomeGuard::new();
        // schema v2 显式 unknown：不得被当作解析失败丢弃，也不得继承模板档位。
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "private-model",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "unknown",
                    "controlKind": "unknown",
                    "supportedEfforts": [],
                    "disableAllowed": false,
                    "upstream": {"format": "none", "parameter": "none"},
                    "source": "provider"
                }
            }]}
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"private-model\"",
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("build catalog")
        .expect("catalog");
        let entry = &catalog["models"][0];
        assert!(entry.get("default_reasoning_level").is_none());
        assert_eq!(entry.get("supported_reasoning_levels"), Some(&json!([])));
        assert_eq!(entry.get("supportedReasoningEfforts"), Some(&json!([])));
    }

    #[test]
    #[serial]
    fn explicit_empty_efforts_model_is_not_filled_by_template() {
        let _home = TestHomeGuard::new();
        // 明确的 supportedEfforts=[]（boolean 开关）：任何投影都不得回退到通用档位。
        let settings = json!({
            "modelCatalog": { "models": [{
                "model": "private-model",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "boolean",
                    "supportedEfforts": [],
                    "disableAllowed": true,
                    "upstream": {"format": "boolean", "parameter": "enable_thinking"},
                    "outputFormat": "reasoning_content",
                    "source": "user"
                }
            }]}
        });
        let catalog = codex_model_catalog_from_settings(
            &settings,
            "model = \"private-model\"",
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("build catalog")
        .expect("catalog");
        let entry = &catalog["models"][0];
        assert!(entry.get("default_reasoning_level").is_none());
        assert_eq!(entry.get("supported_reasoning_levels"), Some(&json!([])));
        assert_eq!(entry.get("supportedReasoningEfforts"), Some(&json!([])));
    }

    #[test]
    fn codex_agent_defaults_migrate_legacy_alias_without_overwriting_user_limits() {
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let config = r#"model_provider = "codex_model_router_v2"

[agents]
max_threads = 8

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            None,
            true,
        )
        .expect("project catalog fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let agents = parsed.get("agents").expect("agents section should exist");

        assert_eq!(
            agents
                .get("max_concurrent_threads_per_session")
                .and_then(|v| v.as_integer()),
            Some(8)
        );
        assert!(agents.get("max_threads").is_none());
        assert_eq!(
            agents.get("max_depth").and_then(|v| v.as_integer()),
            Some(1)
        );
    }

    #[test]
    fn consumer_compatibility_version_comparison_is_lexicographic() {
        assert!(desktop_version_is_at_least(&[26, 1100, 0], [26, 1007, 1]));
        assert!(!desktop_version_is_at_least(
            &[26, 1006, 999],
            [26, 1007, 1]
        ));
        assert!(desktop_version_is_at_least(&[26, 1007, 1], [26, 1007, 1]));
    }

    #[test]
    fn consumer_compatibility_recognizes_later_desktop_trains() {
        let version = [27, 101, 0];
        assert!(is_codex_desktop_version(&version));
        assert!(!projection_write_inline_provider_models_for(Some(&version)));
        assert!(!is_codex_desktop_version(&[123]));
    }

    #[test]
    fn strict_config_version_gate_matrix() {
        let cases: [(Option<&[u32]>, bool); 12] = [
            (None, false),
            (Some(&[]), false),
            (Some(&[123]), false),
            (Some(&[0, 173, 0]), false),
            (Some(&[25, 999, 999, 9]), false),
            (Some(&[26, 12, 999]), false),
            (Some(&[26, 900, 999]), false),
            (Some(&[26, 101, 0]), true),
            (Some(&[26, 911, 999, 9]), true),
            (Some(&[26, 912, 0]), false),
            (Some(&[26, 915, 4065, 0]), false),
            (Some(&[26, 999, 1, 0]), false),
        ];
        for (version, expected) in cases {
            assert_eq!(
                projection_write_inline_provider_models_for(version),
                expected,
                "{version:?}"
            );
        }
    }

    #[test]
    fn projection_version_lookup_never_starts_detection_in_the_write_path() {
        let mut key = test_codex_consumer_key("declared-runtime");
        let unknown = CodexConsumerContext {
            key: None,
            explicitly_declared: false,
        };
        assert_eq!(codex_desktop_version_for_consumer(&unknown), None);
        key.declared_desktop_version = Some(vec![26, 915, 4065, 0]);
        let consumer = CodexConsumerContext {
            key: Some(key),
            explicitly_declared: true,
        };
        assert_eq!(
            codex_desktop_version_for_consumer(&consumer),
            Some(vec![26, 915, 4065, 0])
        );
        // This lookup takes a value-only descriptor and cannot invoke a loader
        // or installed-package detector, including from the projection lock.
    }

    /// 严格诊断生效的 Desktop：不写内联模型，并清理旧版本残留的内联模型；
    /// catalog 指针与 provider 其他字段不受影响。
    #[test]
    fn strict_config_desktop_stops_and_cleans_inline_provider_models() {
        let specs = vec![CodexCatalogModelSpec {
            model: "gpt-5.6-sol".to_string(),
            upstream_model: None,
            display_name: "gpt-5.6-sol".to_string(),
            context_window: 272_000,
            text_only: false,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let configs = [
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
models = [
    { model = "stale-model", visibility = "list" }
]
[model_providers.other]
models = [ { model = "unrelated" } ]
"#,
            r#"model_provider = "codex_model_router_v2"
[model_providers]
codex_model_router_v2 = { base_url = "http://127.0.0.1:15721/v1", models = [{ model = "stale-model" }] }
other = { models = [{ model = "unrelated" }] }
"#,
            r#"model_provider = "codex_model_router_v2"
model_providers = { codex_model_router_v2 = { base_url = "http://127.0.0.1:15721/v1", models = [{ model = "stale-model" }] }, other = { models = [{ model = "unrelated" }] } }
"#,
        ];
        for config in configs {
            for (version, inline_expected) in [(None, false), (Some(&[26, 911, 0][..]), true)] {
                let projected = set_codex_model_catalog_projection_fields(
                    config,
                    Some(Path::new("catalog")),
                    Some(&specs),
                    None,
                    projection_write_inline_provider_models_for(version),
                )
                .expect("project catalog fields");
                let parsed: toml::Value =
                    toml::from_str(&projected).expect("parse projected config");
                let providers = &parsed["model_providers"];
                let provider = &providers["codex_model_router_v2"];
                if inline_expected {
                    let models = provider["models"].as_array().expect("legacy inline models");
                    assert_eq!(models.len(), 1);
                    assert_eq!(models[0]["model"].as_str(), Some("gpt-5.6-sol"));
                } else {
                    assert!(provider.get("models").is_none(), "{projected}");
                }
                assert_eq!(
                    provider["base_url"].as_str(),
                    Some("http://127.0.0.1:15721/v1")
                );
                assert_eq!(
                    providers["other"]["models"][0]["model"].as_str(),
                    Some("unrelated")
                );
                assert_eq!(parsed["model_catalog_json"].as_str(), Some("catalog"));
            }
        }
    }

    #[test]
    /// 活动 custom provider 的内联模型也必须使用 enriched catalog 的官方推理档位。
    fn codex_provider_inline_models_use_enriched_reasoning_levels() {
        let specs = vec![CodexCatalogModelSpec {
            model: "gpt-5.6-sol".to_string(),
            upstream_model: None,
            display_name: "gpt-5.6-sol".to_string(),
            context_window: 272_000,
            text_only: false,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let catalog = json!({
            "models": [{
                "slug": "gpt-5.6-sol",
                "display_name": "GPT-5.6-Sol",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    { "effort": "low", "description": "Low" },
                    { "effort": "medium", "description": "Medium" },
                    { "effort": "high", "description": "High" },
                    { "effort": "xhigh", "description": "Extra High" },
                    { "effort": "max", "description": "Max" },
                    { "effort": "ultra", "description": "Ultra" }
                ]
            }]
        });
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            Some(&catalog),
            true,
        )
        .expect("project catalog fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let model = parsed
            .get("model_providers")
            .and_then(|providers| providers.get("codex_model_router_v2"))
            .and_then(|provider| provider.get("models"))
            .and_then(|models| models.as_array())
            .and_then(|models| models.first())
            .expect("inline model");
        let efforts = model
            .get("supported_reasoning_levels")
            .and_then(|levels| levels.as_array())
            .expect("inline reasoning levels")
            .iter()
            .filter_map(|level| level.get("effort").and_then(|effort| effort.as_str()))
            .collect::<Vec<_>>();

        assert_eq!(
            model.get("display_name").and_then(|value| value.as_str()),
            Some("GPT-5.6-Sol")
        );
        assert_eq!(
            efforts,
            vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
    }

    #[test]
    fn codex_provider_inline_models_keep_deepseek_v4_reasoning_capabilities() {
        let specs = vec![CodexCatalogModelSpec {
            model: "deepseek-v4-pro".to_string(),
            upstream_model: None,
            display_name: "DeepSeek V4 Pro".to_string(),
            context_window: 1_048_576,
            text_only: true,
            is_default: true,
            supports_parallel_tool_calls: Some(true),
            input_modalities: Some(vec!["text".to_string()]),
            base_instructions: None,
            reasoning: Some(
                crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability {
                    schema_version: None,
                    support_status: None,
                    control_kind: None,
                    supported: Some(true),
                    supported_efforts: vec!["low".into(), "high".into(), "max".into()],
                    default_effort: Some("high".into()),
                    disable_allowed: false,
                    upstream:
                        crate::proxy::providers::codex_reasoning::CodexModelReasoningUpstream {
                            format: "reasoning_object".into(),
                            parameter: "reasoning.effort".into(),
                            effort_map: Default::default(),
                        },
                    output_format: None,
                    source: Some("builtin".into()),
                    confidence: None,
                    fetched_at: None,
                    provider_key: None,
                    model_revision: None,
                    evidence_scope: None,
                    codex_ultra_orchestration: None,
                },
            ),
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let catalog = codex_model_catalog_from_specs(
            &specs,
            &json!({
                "slug": "gpt-5.5",
                "display_name": "GPT-5.5",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    { "effort": "low" },
                    { "effort": "medium" },
                    { "effort": "high" },
                    { "effort": "xhigh" }
                ]
            }),
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            Some(&catalog),
            true,
        )
        .expect("project catalog fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let model = parsed["model_providers"]["codex_model_router_v2"]["models"]
            .as_array()
            .and_then(|models| models.first())
            .expect("inline model");

        for field in [
            "supported_reasoning_levels",
            "supported_reasoning_efforts",
            "supportedReasoningEfforts",
        ] {
            let efforts = model[field]
                .as_array()
                .expect("inline reasoning levels")
                .iter()
                .filter_map(|level| {
                    level
                        .get("effort")
                        .or_else(|| level.get("reasoning_effort"))
                        .or_else(|| level.get("reasoningEffort"))
                        .and_then(|effort| effort.as_str())
                })
                .collect::<Vec<_>>();
            assert_eq!(efforts, vec!["low", "high", "max"], "field {field}");
        }
        assert_eq!(model["default_reasoning_level"].as_str(), Some("high"));
        assert_eq!(model["default_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(model["defaultReasoningEffort"].as_str(), Some("high"));
    }

    #[test]
    fn codex_openrouter_inline_models_keep_api_reasoning_levels() {
        let capability =
            crate::reasoning_capabilities::provider_metadata::openrouter_reasoning_capability_from_model_entry(
                &json!({
                    "id": "deepseek/deepseek-v4-flash",
                    "supported_parameters": ["reasoning", "reasoning_effort"],
                    "reasoning": {
                        "supported_efforts": ["low", "high", "max"],
                        "default_effort": "high",
                        "mandatory": false
                    }
                }),
            )
            .expect("OpenRouter reasoning metadata");
        let specs = vec![CodexCatalogModelSpec {
            model: "deepseek/deepseek-v4-flash".to_string(),
            upstream_model: None,
            display_name: "DeepSeek V4 Flash".to_string(),
            context_window: 128_000,
            text_only: true,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: Some(vec!["text".to_string()]),
            base_instructions: None,
            reasoning: Some(capability),
            reasoning_fingerprint: String::new(),
            reasoning_source: "detection".to_string(),
            sort_index: None,
        }];
        let catalog = codex_model_catalog_from_specs(
            &specs,
            &json!({
                "slug": "gpt-5.5",
                "display_name": "GPT-5.5",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [{"effort": "low"}]
            }),
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let catalog_model = catalog["models"]
            .as_array()
            .and_then(|models| models.first())
            .expect("OpenRouter model in picker catalog");
        assert_eq!(catalog_model["default_reasoning_level"], "high");
        assert_eq!(
            catalog_model["supported_reasoning_levels"],
            json!([{"effort": "low", "description": "low effort"},
                   {"effort": "high", "description": "high effort"},
                   {"effort": "max", "description": "max effort"}])
        );
        assert_eq!(
            catalog_model["supportedReasoningEfforts"],
            json!([{"reasoningEffort": "low", "description": "low effort"},
                   {"reasoningEffort": "high", "description": "high effort"},
                   {"reasoningEffort": "max", "description": "max effort"}])
        );

        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;
        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            Some(&catalog),
            true,
        )
        .expect("project OpenRouter picker fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let inline = parsed["model_providers"]["codex_model_router_v2"]["models"]
            .as_array()
            .and_then(|models| models.first())
            .expect("inline OpenRouter model");
        let efforts = inline["supported_reasoning_levels"]
            .as_array()
            .expect("inline reasoning levels")
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(efforts, vec!["low", "high", "max"]);
        assert_eq!(inline["default_reasoning_level"].as_str(), Some("high"));
        assert_eq!(inline["default_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(
            inline["supportedReasoningEfforts"].as_array().map(Vec::len),
            Some(3)
        );
    }

    #[test]
    fn codex_multi_agent_v2_keeps_spawn_agent_reserved_schema_compatible() {
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let config = r#"model_provider = "codex_model_router_v2"

[features]
multi_agent_v2 = true

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        let projected = set_codex_model_catalog_projection_fields(
            config,
            Some(Path::new("catalog")),
            Some(&specs),
            None,
            true,
        )
        .expect("project catalog fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let multi_agent_v2 = parsed
            .get("features")
            .and_then(|features| features.get("multi_agent_v2"))
            .expect("multi_agent_v2 table should exist");

        assert_eq!(
            multi_agent_v2.get("enabled").and_then(|v| v.as_bool()),
            Some(true),
            "boolean feature state should survive conversion to table config"
        );
        assert_eq!(
            multi_agent_v2
                .get("hide_spawn_agent_metadata")
                .and_then(|v| v.as_bool()),
            Some(true),
            "new Codex models reject reserved collaboration.spawn_agent when CCSwitchMulti adds extra schema fields"
        );
    }

    fn prepared_router_multi_agent_v2_config(
        settings: &Value,
        multi_agent_v2_body: &str,
    ) -> toml::Value {
        let _guard = TestHomeGuard::new();
        let config = format!(
            r#"model_provider = "codex_model_router_v2"

[features.multi_agent_v2]
enabled = true
{multi_agent_v2_body}

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#
        );
        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            settings,
            &config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare router config");
        toml::from_str::<toml::Value>(&prepared).expect("parse prepared router config")["features"]
            ["multi_agent_v2"]
            .clone()
    }

    #[test]
    #[serial]
    fn mixed_router_uses_non_reserved_agents_tool_namespace() {
        let multi_agent_v2 = prepared_router_multi_agent_v2_config(
            &json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.6-sol", "displayName": "GPT-5.6-Sol" },
                        { "model": "qwen3.6", "displayName": "Qwen 3.6" }
                    ]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [
                        {
                            "id": "official",
                            "match": { "models": ["gpt-5.6-sol"] },
                            "upstream": { "auth": { "source": "managed_codex_oauth" } }
                        },
                        {
                            "id": "qwen",
                            "match": { "models": ["qwen3.6"] },
                            "upstream": { "auth": { "source": "provider_config" } }
                        }
                    ]
                }
            }),
            "tool_namespace = \"collaboration\"",
        );

        assert_eq!(
            multi_agent_v2
                .get("tool_namespace")
                .and_then(toml::Value::as_str),
            Some("agents"),
            "mixed routing must avoid the backend-reserved collaboration namespace"
        );
        assert_eq!(
            multi_agent_v2
                .get("hide_spawn_agent_metadata")
                .and_then(toml::Value::as_bool),
            Some(true)
        );
    }

    #[test]
    #[serial]
    fn mixed_router_normalizes_custom_non_reserved_tool_namespace() {
        let multi_agent_v2 = prepared_router_multi_agent_v2_config(
            &json!({
                "modelCatalog": {
                    "models": [{ "model": "qwen3.6", "displayName": "Qwen 3.6" }]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "qwen",
                        "match": { "models": ["qwen3.6"] },
                        "upstream": { "auth": { "source": "provider_config" } }
                    }]
                }
            }),
            "tool_namespace = \"team_agents\"",
        );

        assert_eq!(
            multi_agent_v2
                .get("tool_namespace")
                .and_then(toml::Value::as_str),
            Some("agents"),
            "mixed routing must use the namespace covered by the plaintext request policy"
        );
    }

    #[test]
    #[serial]
    fn official_only_router_does_not_force_non_reserved_tool_namespace() {
        let multi_agent_v2 = prepared_router_multi_agent_v2_config(
            &json!({
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.6-sol", "displayName": "GPT-5.6-Sol" }]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "official",
                        "match": { "models": ["gpt-5.6-sol"] },
                        "upstream": { "auth": { "source": "managed_codex_oauth" } }
                    }]
                }
            }),
            "tool_namespace = \"collaboration\"",
        );

        assert_eq!(
            multi_agent_v2
                .get("tool_namespace")
                .and_then(toml::Value::as_str),
            Some("collaboration")
        );
    }

    fn prepared_router_catalog_models(settings: &Value) -> Vec<Value> {
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "multi_agent_version": "v2",
            "use_responses_lite": true,
            "model_messages": { "instructions_template": "template" }
        }]));
        let config = r#"model_provider = "codex_model_router_v2"

[features]
multi_agent_v2 = true

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        prepare_codex_config_text_with_model_catalog_without_provider_context(
            settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare router catalog");
        read_json_file::<Value>(&get_codex_model_catalog_path())
            .expect("read generated catalog")
            .get("models")
            .and_then(Value::as_array)
            .expect("generated models")
            .clone()
    }

    #[test]
    #[serial]
    fn mixed_router_keeps_multi_agent_v2_for_every_model() {
        let _guard = TestHomeGuard::new();
        let models = prepared_router_catalog_models(&json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "qwen3.6", "displayName": "Qwen 3.6" }
                ]
            },
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": { "auth": { "source": "managed_codex_oauth" } }
                    },
                    {
                        "id": "qwen",
                        "match": { "models": ["qwen3.6"] },
                        "upstream": { "auth": { "source": "provider_config" } }
                    }
                ]
            }
        }));

        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|model| {
            model.get("multi_agent_version").and_then(Value::as_str) == Some("v2")
        }));
    }

    #[test]
    #[serial]
    fn subagent_v1_disables_v2_feature_and_projects_every_router_model_as_v1() {
        let _guard = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "multi_agent_version": "v2",
            "use_responses_lite": true,
            "model_messages": { "instructions_template": "template" }
        }]));
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" }
                ]
            },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v1",
                "routes": [
                    {
                        "id": "official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": { "auth": { "source": "managed_codex_oauth" } }
                    },
                    {
                        "id": "deepseek",
                        "match": { "models": ["deepseek-v4-flash"] },
                        "upstream": { "auth": { "source": "provider_config" } }
                    }
                ]
            }
        });
        let config = r#"model_provider = "codex_model_router_v2"

[features.multi_agent_v2]
enabled = true
tool_namespace = "collaboration"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare V1 router config");
        let parsed: toml::Value = toml::from_str(&prepared).expect("parse prepared config");
        let feature = &parsed["features"]["multi_agent_v2"];
        let catalog = read_json_file::<Value>(&get_codex_model_catalog_path())
            .expect("read generated catalog");
        let models = catalog["models"].as_array().expect("generated models");

        assert_eq!(feature["enabled"].as_bool(), Some(false));
        assert!(models.iter().all(|model| {
            model["multi_agent_version"].as_str() == Some("v1")
                && model["multiAgentVersion"].as_str() == Some("v1")
        }));
    }

    #[test]
    #[serial]
    fn managed_oauth_only_router_preserves_multi_agent_v2() {
        let _guard = TestHomeGuard::new();
        let models = prepared_router_catalog_models(&json!({
            "modelCatalog": {
                "models": [{ "model": "gpt-5.5", "displayName": "GPT-5.5" }]
            },
            "codexRouting": {
                "enabled": true,
                "routes": [{
                    "id": "official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": { "auth": { "source": "managed_codex_oauth" } }
                }]
            }
        }));

        assert_eq!(models[0]["multi_agent_version"], "v2");
    }

    #[test]
    #[serial]
    fn managed_oauth_only_router_projects_selected_subagent_v1() {
        let _guard = TestHomeGuard::new();
        let models = prepared_router_catalog_models(&json!({
            "modelCatalog": {
                "models": [{ "model": "gpt-5.5", "displayName": "GPT-5.5" }]
            },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v1",
                "routes": [{
                    "id": "official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": { "auth": { "source": "managed_codex_oauth" } }
                }]
            }
        }));

        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["multi_agent_version"], "v1");
        assert_eq!(models[0]["multiAgentVersion"], "v1");
    }

    #[test]
    #[serial]
    fn every_official_auth_source_preserves_multi_agent_v2() {
        for source in [
            "native_codex_auth",
            "managed_codex_oauth",
            "managed_account",
            "account_pool",
        ] {
            let _guard = TestHomeGuard::new();
            let models = prepared_router_catalog_models(&json!({
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.5", "displayName": "GPT-5.5" }]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": { "auth": { "source": source } }
                    }]
                }
            }));

            assert_eq!(
                models[0]["multi_agent_version"], "v2",
                "official auth source {source} should retain backend-encrypted V2 delivery"
            );
        }
    }

    #[test]
    #[serial]
    fn disabled_third_party_route_does_not_downgrade_managed_oauth_router() {
        let _guard = TestHomeGuard::new();
        let models = prepared_router_catalog_models(&json!({
            "modelCatalog": {
                "models": [{ "model": "gpt-5.5", "displayName": "GPT-5.5" }]
            },
            "codexRouting": {
                "enabled": true,
                "routes": [
                    {
                        "id": "official",
                        "match": { "models": ["gpt-5.5"] },
                        "upstream": { "auth": { "source": "managed_codex_oauth" } }
                    },
                    {
                        "id": "qwen-disabled",
                        "enabled": false,
                        "match": { "models": ["qwen3.6"] },
                        "upstream": { "auth": { "source": "provider_config" } }
                    }
                ]
            }
        }));

        assert_eq!(models[0]["multi_agent_version"], "v2");
    }

    #[test]
    #[serial]
    fn managed_agent_files_migrate_legacy_cc_switch_roles() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let legacy_role_path = agents_dir.join("qwen-local.toml");
        std::fs::write(
            &legacy_role_path,
            r#"name = "qwen-local"
description = "Low-cost Qwen worker for read-heavy exploration, summaries, and bounded helper tasks."
developer_instructions = """
You are a CCSwitchMulti managed Codex subagent pinned to `qwen3.6`.
Stay within the delegated task, report concrete file paths and verification results, and escalate risky decisions to the parent agent.
Do not change unrelated files or override user-owned worktree changes.
"""
nickname_candidates = ["Qwen Local", "Qwen Scout", "Local Worker"]
model = "qwen3.6"
model_provider = "codex_model_router"
model_context_window = 262144
"#,
        )
        .expect("seed user role");
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];

        sync_codex_managed_agent_files(&specs, CodexSubagentVersion::V2)
            .expect("sync managed agents");

        let managed = std::fs::read_to_string(&legacy_role_path).expect("read migrated role");
        assert!(managed.contains(CC_SWITCH_MANAGED_AGENT_MARKER));
        assert!(managed.contains(r#"name = "qwen-local""#));
        assert!(managed.contains(r#"model_provider = "codex_model_router_v2""#));
        assert!(managed.contains(r#"model = "qwen3.6""#));
        assert!(
            !managed.contains("model_reasoning_effort"),
            "managed qwen agents should inherit the user's active effort instead of forcing low"
        );
        assert!(managed.contains(r#"nickname_candidates = ["Qwen Local""#));
        assert!(
            !agents_dir.join("ccswitch-qwen-local.toml").exists(),
            "legacy CC Switch roles should be migrated in place so existing prompts keep working"
        );
    }

    #[test]
    #[serial]
    fn subagent_v1_prunes_only_ccswitch_managed_roles() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let managed_role_path = agents_dir.join("deepseek-flash.toml");
        std::fs::write(
            &managed_role_path,
            format!(
                "{CC_SWITCH_MANAGED_AGENT_MARKER}\nname = \"deepseek-flash\"\nmodel = \"deepseek-v4-flash\"\nmodel_provider = \"codex_model_router_v2\"\n"
            ),
        )
        .expect("seed managed role");
        let user_role_path = agents_dir.join("my-reviewer.toml");
        std::fs::write(
            &user_role_path,
            "name = \"my-reviewer\"\nmodel = \"custom-model\"\n",
        )
        .expect("seed user role");
        let settings = json!({
            "modelCatalog": {
                "models": [{
                    "model": "deepseek-v4-flash",
                    "displayName": "DeepSeek V4 Flash"
                }]
            },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v1",
                "routes": [{
                    "id": "deepseek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": { "auth": { "source": "provider_config" } }
                }]
            }
        });
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare V1 router");

        assert!(
            !managed_role_path.exists(),
            "V1 must remove CCSwitchMulti V2 role projections"
        );
        assert!(
            user_role_path.exists(),
            "V1 cleanup must never remove a user-authored role"
        );
    }

    #[test]
    #[serial]
    fn managed_agent_sync_skips_atomic_rewrite_for_identical_role_bytes() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let role_path = agents_dir.join("same-role.toml");
        let content = format!(
            "{CC_SWITCH_MANAGED_AGENT_MARKER}\nname = \"same-role\"\nmodel = \"gpt-6.1-sol-sublyx\"\n\
             model_provider = \"{CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID}\"\n"
        );
        std::fs::write(&role_path, &content).expect("seed managed role");
        let unchanged_at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&role_path)
            .expect("open managed role")
            .set_times(std::fs::FileTimes::new().set_modified(unchanged_at))
            .expect("set stable timestamp");

        let mut changes = Vec::new();
        write_codex_managed_agent_file_if_changed(&role_path, content.clone(), None, &mut changes)
            .expect("skip identical managed role write");
        assert!(changes.is_empty());
        assert_eq!(
            std::fs::metadata(&role_path).unwrap().modified().unwrap(),
            unchanged_at,
            "identical publication must not atomically replace the existing role"
        );

        let entries = std::fs::read_dir(&agents_dir)
            .expect("read agents dir")
            .map(|entry| entry.expect("read entry").file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![std::ffi::OsString::from("same-role.toml")]);
        assert_eq!(
            std::fs::read_to_string(&role_path).expect("read managed role"),
            content
        );
        let changed = format!("{content}model_context_window = 272000\n");
        write_codex_managed_agent_file_if_changed(&role_path, changed.clone(), None, &mut changes)
            .expect("changed role still uses atomic write");
        assert_eq!(changes.len(), 1);
        assert_eq!(std::fs::read_to_string(&role_path).unwrap(), changed);
        assert_ne!(
            std::fs::metadata(&role_path).unwrap().modified().unwrap(),
            unchanged_at
        );
    }

    #[test]
    #[serial]
    fn managed_agent_files_do_not_overwrite_user_roles() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let user_role_path = agents_dir.join("qwen-local.toml");
        std::fs::write(
            &user_role_path,
            r#"name = "qwen-local"
model = "qwen3.6"
model_provider = "custom"
"#,
        )
        .expect("seed user role");
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];

        sync_codex_managed_agent_files(&specs, CodexSubagentVersion::V2)
            .expect("sync managed agents");

        let preserved = std::fs::read_to_string(&user_role_path).expect("read user role");
        assert!(preserved.contains(r#"model_provider = "custom""#));

        let managed_path = agents_dir.join("ccswitch-qwen-local.toml");
        let managed = std::fs::read_to_string(&managed_path).expect("read managed role");
        assert!(managed.contains(CC_SWITCH_MANAGED_AGENT_MARKER));
        assert!(managed.contains(r#"name = "ccswitch-qwen-local""#));
        assert!(managed.contains(r#"model_provider = "codex_model_router_v2""#));
        let managed_toml: toml::Value =
            toml::from_str(&managed).expect("parse generated Qwen role TOML");
        let expected_instructions = format!(
            "You are a CCSwitchMulti managed Codex subagent pinned to `qwen3.6`.\nStay within the delegated task, report concrete file paths and verification results, and escalate risky decisions to the parent agent.\nDo not change unrelated files or override user-owned worktree changes.\n\n{}\n",
            subagent_governance_instructions(),
        );
        assert_eq!(
            managed_toml
                .get("developer_instructions")
                .and_then(toml::Value::as_str),
            Some(expected_instructions.as_str()),
            "Qwen receives shared governance but no DeepSeek-only Windows guidance"
        );
        assert!(
            !managed.contains("model_reasoning_effort"),
            "managed qwen agents should not pin an effort in fallback role files"
        );
        assert!(managed.contains(r#"nickname_candidates = ["Qwen Local""#));
    }

    #[test]
    #[serial]
    fn managed_agent_files_include_deepseek_roles_beyond_direct_override_window() {
        let _guard = TestHomeGuard::new();
        let specs = [
            ("deepseek-v4-flash", "DeepSeek V4 Flash", 1_000_000),
            ("gpt-5.6-sol", "GPT-5.6 Sol", 400_000),
            ("qwen3.6", "Qwen 3.6", 262_144),
            ("gpt-5.6-luna", "GPT-5.6 Luna", 400_000),
            ("gpt-5.6-terra", "GPT-5.6 Terra", 400_000),
            ("deepseek-v4-pro", "DeepSeek V4 Pro", 1_000_000),
        ]
        .into_iter()
        .map(
            |(model, display_name, context_window)| CodexCatalogModelSpec {
                model: model.to_string(),
                upstream_model: None,
                display_name: display_name.to_string(),
                context_window,
                text_only: false,
                is_default: false,
                supports_parallel_tool_calls: None,
                input_modalities: None,
                base_instructions: None,
                reasoning: if deepseek_role_identity_for_model(model).is_some() {
                    Some(deepseek_reasoning_capability())
                } else {
                    None
                },
                reasoning_fingerprint: String::new(),
                reasoning_source: "unknown".to_string(),
                sort_index: None,
            },
        )
        .collect::<Vec<_>>();

        sync_codex_managed_agent_files(&specs, CodexSubagentVersion::V2)
            .expect("sync managed agents");

        let mut reordered_specs = specs.clone();
        reordered_specs.rotate_left(1);
        sync_codex_managed_agent_files(&reordered_specs, CodexSubagentVersion::V2)
            .expect("changing direct override order must not change managed roles");

        let agents_dir = get_codex_agents_dir();
        let flash = std::fs::read_to_string(agents_dir.join("deepseek-flash.toml"))
            .expect("Flash role should be generated from the full routable catalog");
        let pro = std::fs::read_to_string(agents_dir.join("deepseek-pro.toml")).expect(
            "Pro role should be generated even when it is outside the direct override top five",
        );

        assert!(flash.contains(r#"name = "deepseek-flash""#));
        assert!(flash.contains(r#"model = "deepseek-v4-flash""#));
        assert!(flash.contains(r#"model_provider = "codex_model_router_v2""#));
        assert!(flash.contains(r#"model_reasoning_effort = "high""#));
        assert!(flash.contains("read-heavy exploration"));
        assert!(flash.contains("lightweight verification"));
        assert!(!flash.contains("architecture decisions"));

        assert!(pro.contains(r#"name = "deepseek-pro""#));
        assert!(pro.contains(r#"model = "deepseek-v4-pro""#));
        assert!(pro.contains(r#"model_provider = "codex_model_router_v2""#));
        assert!(pro.contains(r#"model_reasoning_effort = "high""#));
        assert!(pro.contains("cross-module reasoning"));
        assert!(pro.contains("architecture decisions"));
        assert!(pro.contains("complex implementation"));
        assert!(!pro.contains("routine scanning"));
    }

    #[test]
    #[serial]
    fn managed_deepseek_roles_render_windows_safe_execution_contract_and_shared_governance() {
        let _guard = TestHomeGuard::new();
        let specs = [
            ("deepseek-v4-flash", "DeepSeek V4 Flash", 1_000_000),
            ("deepseek-v4-pro", "DeepSeek V4 Pro", 1_000_000),
            ("codex-spark", "Codex Spark", 400_000),
        ]
        .into_iter()
        .map(
            |(model, display_name, context_window)| CodexCatalogModelSpec {
                model: model.to_string(),
                upstream_model: None,
                display_name: display_name.to_string(),
                context_window,
                text_only: false,
                is_default: false,
                supports_parallel_tool_calls: None,
                input_modalities: None,
                base_instructions: None,
                reasoning: if deepseek_role_identity_for_model(model).is_some() {
                    Some(deepseek_reasoning_capability())
                } else if model == "codex-spark" {
                    let mut capability = deepseek_reasoning_capability();
                    capability.supported_efforts = vec!["low".into()];
                    capability.default_effort = Some("low".into());
                    capability.upstream.effort_map =
                        [("low".into(), "low".into())].into_iter().collect();
                    Some(capability)
                } else {
                    None
                },
                reasoning_fingerprint: String::new(),
                reasoning_source: "unknown".to_string(),
                sort_index: None,
            },
        )
        .collect::<Vec<_>>();

        sync_codex_managed_agent_files(&specs, CodexSubagentVersion::V2)
            .expect("sync managed DeepSeek roles");

        let agents_dir = get_codex_agents_dir();
        let flash: toml::Value = toml::from_str(
            &std::fs::read_to_string(agents_dir.join("deepseek-flash.toml"))
                .expect("read generated Flash role"),
        )
        .expect("parse generated Flash role TOML");
        let pro: toml::Value = toml::from_str(
            &std::fs::read_to_string(agents_dir.join("deepseek-pro.toml"))
                .expect("read generated Pro role"),
        )
        .expect("parse generated Pro role TOML");
        let spark: toml::Value = toml::from_str(
            &std::fs::read_to_string(agents_dir.join("codex-spark-worker.toml"))
                .expect("read generated Spark role"),
        )
        .expect("parse generated Spark role TOML");

        let expected_shared_guidance = "On Windows, use PowerShell syntax and minimal directed commands. For content, use `rg <pattern> <named-path>`; for file discovery, use `rg --files <named-path>`. Use narrow `-g` includes and excludes, including `-g '!node_modules/**'`, `-g '!.git/**'`, `-g '!target/**'`, `-g '!dist/**'`, and `-g '!generated/**'`. First identify a narrow source or test subtree; never recursively scan a user profile/home, drive root, or broad repository root.\nDo not use Unix-only commands such as `wc`, and do not assume `Select-String -Recurse` exists; if `rg` is unavailable, only after identifying a narrow target use `Get-ChildItem -LiteralPath <narrow-target> -File -Recurse | Select-String`.\nFor ordinary read-only inspection, call tools without escalation metadata or a justification.\nStop and report as soon as the requested evidence is sufficient; do not keep scanning merely to be exhaustive.";
        for (role, model, description, reasoning_effort) in [
            (
                &flash,
                "deepseek-v4-flash",
                "DeepSeek V4 Flash worker for long-context code reading, read-heavy exploration, architecture tracing, parallel evidence collection, and lightweight verification.",
                "high",
            ),
            (
                &pro,
                "deepseek-v4-pro",
                "DeepSeek V4 Pro worker for complex debugging, cross-module reasoning, architecture decisions, high-risk review, and complex implementation.",
                "high",
            ),
        ] {
            let expected_instructions = format!(
                "You are a CCSwitchMulti managed Codex subagent pinned to `{model}`.\nStay within the delegated task, report concrete file paths and verification results, and escalate risky decisions to the parent agent.\nDo not change unrelated files or override user-owned worktree changes.\n{expected_shared_guidance}\n{}\n",
                subagent_governance_instructions(),
            );
            assert_eq!(role.get("model").and_then(toml::Value::as_str), Some(model));
            assert_eq!(
                role.get("description").and_then(toml::Value::as_str),
                Some(description)
            );
            assert_eq!(
                role.get("model_reasoning_effort")
                    .and_then(toml::Value::as_str),
                Some(reasoning_effort)
            );
            assert_eq!(
                role.get("developer_instructions")
                    .and_then(toml::Value::as_str),
                Some(expected_instructions.as_str())
            );
        }

        let expected_spark_instructions = format!(
            "You are a CCSwitchMulti managed Codex subagent pinned to `codex-spark`.\nStay within the delegated task, report concrete file paths and verification results, and escalate risky decisions to the parent agent.\nDo not change unrelated files or override user-owned worktree changes.\n\n{}\n",
            subagent_governance_instructions(),
        );
        assert_eq!(
            spark.get("description").and_then(toml::Value::as_str),
            Some("Codex Spark worker for fast, focused edits, formatting, and quick verification.")
        );
        assert_eq!(
            spark.get("model").and_then(toml::Value::as_str),
            Some("codex-spark")
        );
        assert_eq!(
            spark.get("model_provider").and_then(toml::Value::as_str),
            Some("codex_model_router_v2")
        );
        assert_eq!(
            spark
                .get("model_reasoning_effort")
                .and_then(toml::Value::as_str),
            Some("low")
        );
        assert_eq!(
            spark
                .get("developer_instructions")
                .and_then(toml::Value::as_str),
            Some(expected_spark_instructions.as_str()),
            "DeepSeek-only Windows guidance must not alter Spark managed roles"
        );
    }

    #[test]
    #[serial]
    fn managed_agent_files_prune_stale_cc_switch_roles() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let stale_path = agents_dir.join("deepseek-flash.toml");
        let user_path = agents_dir.join("user-agent.toml");
        std::fs::write(
            &stale_path,
            format!(
                r#"{CC_SWITCH_MANAGED_AGENT_MARKER}
name = "deepseek-flash"
model = "deepseek-v4-flash"
model_provider = "codex_model_router_v2"
"#
            ),
        )
        .expect("seed stale managed role");
        std::fs::write(
            &user_path,
            r#"name = "user-agent"
model = "handwritten"
"#,
        )
        .expect("seed user role");
        let specs = vec![CodexCatalogModelSpec {
            model: "qwen3.6".to_string(),
            upstream_model: None,
            display_name: "Qwen 3.6".to_string(),
            context_window: 262_144,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];

        sync_codex_managed_agent_files(&specs, CodexSubagentVersion::V2)
            .expect("sync managed agents");

        assert!(
            !stale_path.exists(),
            "CCSwitchMulti-managed roles outside the current first-five window should be removed"
        );
        assert!(
            agents_dir.join("qwen-local.toml").exists(),
            "current managed role should be written"
        );
        assert!(
            user_path.exists(),
            "user-authored agent files without the managed marker must be preserved"
        );
    }

    #[test]
    #[serial]
    fn removing_model_catalog_prunes_managed_agents() {
        let _guard = TestHomeGuard::new();
        let agents_dir = get_codex_agents_dir();
        std::fs::create_dir_all(&agents_dir).expect("create agents dir");
        let managed_path = agents_dir.join("qwen-local.toml");
        std::fs::write(
            &managed_path,
            format!(
                r#"{CC_SWITCH_MANAGED_AGENT_MARKER}
name = "qwen-local"
model = "qwen3.6"
model_provider = "codex_model_router_v2"
"#
            ),
        )
        .expect("seed managed role");

        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &json!({}),
            r#"model_provider = "custom""#,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare empty catalog config");

        assert!(!prepared.contains("model_catalog_json"));
        assert!(
            !managed_path.exists(),
            "clearing the model catalog should remove old CCSwitchMulti-managed agents"
        );
    }

    #[test]
    fn codex_model_catalog_preserves_visible_alias_and_upstream_model() {
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.5-thirdparty",
                        "upstreamModel": "gpt-5.5",
                        "displayName": "Third-party GPT",
                        "contextWindow": 272000
                    }
                ]
            }
        });
        let specs = codex_catalog_model_specs(&settings, r#"model = "gpt-5.5-thirdparty""#);

        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model, "gpt-5.5-thirdparty");
        assert_eq!(specs[0].upstream_model.as_deref(), Some("gpt-5.5"));

        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000
        });
        let entry = codex_catalog_model_entry(
            &template,
            &specs[0],
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );

        assert_eq!(
            entry.get("slug").and_then(|value| value.as_str()),
            Some("gpt-5.5-thirdparty")
        );
        assert_eq!(
            entry.get("model").and_then(|value| value.as_str()),
            Some("gpt-5.5-thirdparty")
        );
        assert_eq!(
            entry.get("id").and_then(|value| value.as_str()),
            Some("gpt-5.5-thirdparty")
        );
        assert_eq!(
            entry.get("displayName").and_then(|value| value.as_str()),
            Some("Third-party GPT")
        );
        assert_eq!(
            entry.get("upstreamModel").and_then(|value| value.as_str()),
            Some("gpt-5.5")
        );
        assert_eq!(
            entry.get("upstream_model").and_then(|value| value.as_str()),
            Some("gpt-5.5")
        );
    }

    #[test]
    fn codex_model_catalog_preserves_openai_gpt_speed_tiers() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "additional_speed_tiers": ["fast"],
            "service_tiers": [
                {
                    "id": "priority",
                    "name": "Fast",
                    "description": "1.5x speed, increased usage"
                }
            ],
            "availability_nux": {
                "message": "GPT-5.5 is now available."
            },
            "upgrade": {
                "target": "gpt-5.5"
            }
        });
        let spec = CodexCatalogModelSpec {
            model: "gpt-5.4".to_string(),
            upstream_model: None,
            display_name: "GPT-5.4".to_string(),
            context_window: 272_000,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };
        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );

        assert_eq!(
            entry.get("additional_speed_tiers"),
            Some(&json!(["fast"])),
            "OpenAI official GPT entries must keep Codex speed choices"
        );
        assert_eq!(
            entry.get("service_tiers"),
            template.get("service_tiers"),
            "OpenAI official GPT entries must keep Codex service tiers"
        );
        assert!(
            entry
                .get("availability_nux")
                .is_some_and(|value| value.is_null()),
            "generated entries should still drop template launch messaging"
        );
    }

    #[test]
    fn codex_model_catalog_clears_non_priority_gpt_speed_tiers() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "additional_speed_tiers": ["fast"],
            "service_tiers": [
                {
                    "id": "priority",
                    "name": "Fast",
                    "description": "1.5x speed, increased usage"
                }
            ]
        });
        let spec = CodexCatalogModelSpec {
            model: "gpt-5.4-mini".to_string(),
            upstream_model: None,
            display_name: "GPT-5.4 Mini".to_string(),
            context_window: 128_000,
            text_only: false,
            is_default: false,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        };
        let entry = codex_catalog_model_entry(
            &template,
            &spec,
            0,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );

        assert_eq!(
            entry.get("additional_speed_tiers"),
            Some(&json!([])),
            "GPT mini entries should not inherit GPT-5.5 speed choices"
        );
        assert_eq!(
            entry.get("service_tiers"),
            Some(&json!([])),
            "GPT mini entries should not inherit GPT-5.5 service tiers"
        );
    }

    #[test]
    fn codex_catalog_text_only_capabilities_override_hardcoded_name() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "supports_image_detail_original": true,
            "input_modalities": ["text", "image"],
            "web_search_tool_type": "text_and_image",
            "model_messages": []
        });
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "deepseek-v4-flash",
                        "displayName": "DeepSeek Flash"
                    }
                ]
            },
            "codexRouting": {
                "routes": [{
                    "id": "openai",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "capabilities": {
                        "inputModalities": ["text"]
                    }
                }]
            }
        });
        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 64000"#);
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model, "deepseek-v4-flash");
        assert!(specs[0].text_only);

        let catalog = codex_model_catalog_from_specs(
            &specs,
            &template,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let models = catalog
            .get("models")
            .and_then(|value| value.as_array())
            .expect("models should be an array");
        assert_eq!(
            models[0].get("slug").and_then(|value| value.as_str()),
            Some("deepseek-v4-flash")
        );
        assert_eq!(models[0].get("input_modalities"), Some(&json!(["text"])));

        let settings_without_capability = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "gpt-5.3-codex-spark",
                        "displayName": "Codex Spark"
                    }
                ]
            }
        });
        let fallback = codex_catalog_model_specs(
            &settings_without_capability,
            r#"model_context_window = 64000"#,
        );
        assert_eq!(fallback.len(), 1);
        assert!(fallback[0].text_only);
    }

    #[test]
    fn codex_model_catalog_marks_deepseekv4_aliases_text_only() {
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "DeepSeek V4 Pro",
                        "displayName": "DeepSeek V4 Pro"
                    }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 64000"#);

        assert_eq!(specs.len(), 1);
        assert!(specs[0].text_only);
    }

    #[test]
    fn codex_model_catalog_uses_model_catalog_declared_modalities() {
        let settings = json!({
            "modelCatalog": {
                "models": [
                    {
                        "model": "vendor/custom-text-model",
                        "displayName": "Custom Text Model",
                        "inputModalities": ["text"]
                    }
                ]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 64000"#);

        assert_eq!(specs.len(), 1);
        assert!(
            specs[0].text_only,
            "catalog-declared text-only models should not need a route capability or hardcoded model name"
        );
    }

    #[test]
    fn model_catalog_user_image_override_reaches_generated_catalog() {
        let template = json!({
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "context_window": 272000,
            "max_context_window": 272000,
            "supports_image_detail_original": true,
            "input_modalities": ["text", "image"],
            "model_messages": []
        });
        let settings = json!({
            "modelCatalog": {
                "models": [{
                    "model": "deepseek-v4-flash",
                    "inputModalities": ["text", "image"],
                    "supportsImage": true,
                    "textOnly": false
                }]
            }
        });

        let specs = codex_catalog_model_specs(&settings, r#"model_context_window = 64000"#);
        assert_eq!(specs.len(), 1);
        assert!(
            !specs[0].text_only,
            "an explicit user image capability must override the text-model fallback"
        );

        let catalog = codex_model_catalog_from_specs(
            &specs,
            &template,
            CodexCatalogToolProfile::ProxyChat,
            128_000,
        );
        let model = &catalog["models"][0];
        assert_eq!(
            model.get("input_modalities"),
            Some(&json!(["text", "image"]))
        );
        assert_eq!(
            model.get("inputModalities"),
            Some(&json!(["text", "image"]))
        );
    }

    #[test]
    fn model_catalog_json_field_writes_absolute_path_required_by_codex() {
        let input = r#"model_provider = "any"

[model_providers.any]
name = "any"
"#;
        let catalog_path = get_codex_model_catalog_path();

        let result = set_codex_model_catalog_json_field(input, Some(&catalog_path)).unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();
        let written = parsed
            .get("model_catalog_json")
            .and_then(|value| value.as_str())
            .expect("model_catalog_json should be written");
        assert_eq!(written, catalog_path.to_string_lossy());
        assert!(
            Path::new(written).is_absolute(),
            "Codex AbsolutePathBuf rejects a relative model_catalog_json: {written}"
        );
        assert!(
            parsed
                .get("model_providers")
                .and_then(|value| value.get("any"))
                .and_then(|value| value.get("model_catalog_json"))
                .is_none(),
            "model_catalog_json should stay top-level"
        );
    }

    #[test]
    fn catalog_projection_canonicalizes_agent_thread_aliases() {
        let input = r#"model_provider = "codex_model_router_v2"

[agents]
max_threads = 10
max_concurrent_threads_per_session = 8
max_depth = 2
"#;
        let specs = vec![CodexCatalogModelSpec {
            model: "gpt-5.6-sol".to_string(),
            upstream_model: None,
            display_name: "GPT-5.6-Sol".to_string(),
            context_window: 1_000_000,
            text_only: false,
            is_default: true,
            supports_parallel_tool_calls: None,
            input_modalities: None,
            base_instructions: None,
            reasoning: None,
            reasoning_fingerprint: String::new(),
            reasoning_source: "unknown".to_string(),
            sort_index: None,
        }];
        let catalog_path = get_codex_model_catalog_path();

        let projected = set_codex_model_catalog_projection_fields(
            input,
            Some(&catalog_path),
            Some(&specs),
            None,
            true,
        )
        .expect("project catalog fields");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        let agents = parsed.get("agents").expect("agents table");

        assert_eq!(
            agents
                .get("max_concurrent_threads_per_session")
                .and_then(|value| value.as_integer()),
            Some(8),
            "canonical user value must win"
        );
        assert!(
            agents.get("max_threads").is_none(),
            "serde treats max_threads as an alias of max_concurrent_threads_per_session; both keys make Codex reject the config"
        );
        assert_eq!(
            agents.get("max_depth").and_then(|value| value.as_integer()),
            Some(2)
        );
    }

    #[test]
    fn force_repair_canonicalizes_agent_aliases_and_preserves_user_config() {
        let input = r#"model_provider = "codex_model_router_v2"

[agents]
max_threads = 10
max_concurrent_threads_per_session = 8
max_depth = 2

[mcp_servers.user_owned]
command = "example-mcp"

[projects.'C:\Users\example\repo']
trust_level = "trusted"
"#;

        let outcome = repair_codex_live_config_text_for_force_switch(input)
            .expect("force repair should accept valid legacy TOML");
        let parsed: toml::Value =
            toml::from_str(&outcome.config_text).expect("repaired config should remain valid TOML");
        let agents = parsed.get("agents").expect("agents table");

        assert_eq!(
            agents
                .get("max_concurrent_threads_per_session")
                .and_then(toml::Value::as_integer),
            Some(8),
            "canonical value must win when both spellings exist"
        );
        assert!(agents.get("max_threads").is_none());
        assert_eq!(
            agents.get("max_depth").and_then(toml::Value::as_integer),
            Some(2)
        );
        assert_eq!(
            parsed["mcp_servers"]["user_owned"]["command"].as_str(),
            Some("example-mcp"),
            "force repair must preserve user-owned MCP config"
        );
        assert_eq!(
            parsed["projects"][r"C:\Users\example\repo"]["trust_level"].as_str(),
            Some("trusted"),
            "force repair must preserve user-owned project config"
        );
        assert!(outcome
            .repaired_fields
            .iter()
            .any(|field| field == "agents.max_threads"));
    }

    #[test]
    fn resolve_catalog_path_returns_none_when_config_missing_field() {
        let base = PathBuf::from("/tmp/.codex");
        assert!(resolve_cc_switch_catalog_path("", &base).is_none());
        assert!(
            resolve_cc_switch_catalog_path("model = \"gpt-5\"", &base).is_none(),
            "no model_catalog_json field should yield None"
        );
    }

    #[test]
    fn resolve_catalog_path_accepts_cc_switch_owned_file() {
        let base = PathBuf::from("/tmp/.codex");
        let config = r#"model_catalog_json = "/tmp/.codex/cc-switch-model-catalog.json"
"#;
        let resolved = resolve_cc_switch_catalog_path(config, &base).expect("path resolves");
        assert_eq!(resolved, base.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME));
    }

    #[test]
    fn resolve_catalog_path_rejects_user_owned_external_file() {
        let base = PathBuf::from("/tmp/.codex");
        let config = r#"model_catalog_json = "/Users/me/.codex/my-handwritten-catalog.json"
"#;
        assert!(
            resolve_cc_switch_catalog_path(config, &base).is_none(),
            "external catalog files should be left alone"
        );
    }

    #[test]
    fn build_simplified_catalog_round_trips_user_input() {
        let config = "";
        let catalog = r#"{
            "models": [
                { "slug": "deepseek-v4-pro", "display_name": "deepseek-v4-pro", "context_window": 1000000 },
                { "slug": "deepseek-v4-flash", "display_name": "DeepSeek Flash", "context_window": 1000000 }
            ]
        }"#;
        let result = build_simplified_catalog_from_texts(config, catalog).expect("entries found");
        let models = result
            .get("models")
            .and_then(|m| m.as_array())
            .expect("models array");
        assert_eq!(models.len(), 2);

        // First entry: display_name == slug → displayName squashed; explicit
        // context_window != default 128_000 → preserved.
        assert_eq!(
            models[0].get("model").and_then(|v| v.as_str()),
            Some("deepseek-v4-pro")
        );
        assert!(models[0].get("displayName").is_none());
        assert_eq!(
            models[0].get("contextWindow").and_then(|v| v.as_u64()),
            Some(1_000_000)
        );

        // Second entry: display_name distinct from slug → preserved.
        assert_eq!(
            models[1].get("displayName").and_then(|v| v.as_str()),
            Some("DeepSeek Flash")
        );
    }

    #[test]
    fn build_simplified_catalog_squashes_default_context_window() {
        // Default fallback is 128_000 when config.toml has no model_context_window.
        let catalog = r#"{
            "models": [{ "slug": "kimi", "display_name": "kimi", "context_window": 128000 }]
        }"#;
        let result = build_simplified_catalog_from_texts("", catalog).expect("entry");
        let entry = &result.get("models").unwrap().as_array().unwrap()[0];
        assert!(
            entry.get("contextWindow").is_none(),
            "default 128_000 should be squashed so the form shows blank, matching the user's blank input"
        );
    }

    #[test]
    fn build_simplified_catalog_respects_explicit_model_context_window() {
        // When config.toml sets model_context_window, that becomes the default fallback.
        let config = r#"model_context_window = 200000
"#;
        let catalog = r#"{
            "models": [
                { "slug": "a", "display_name": "a", "context_window": 200000 },
                { "slug": "b", "display_name": "b", "context_window": 500000 }
            ]
        }"#;
        let result = build_simplified_catalog_from_texts(config, catalog).expect("entries");
        let models = result.get("models").unwrap().as_array().unwrap();
        // Matches default → squashed.
        assert!(models[0].get("contextWindow").is_none());
        // Different from default → preserved.
        assert_eq!(
            models[1].get("contextWindow").and_then(|v| v.as_u64()),
            Some(500_000)
        );
    }

    #[test]
    fn build_simplified_catalog_squashes_inferred_modalities_and_keeps_overrides() {
        let catalog = r#"{
            "models": [
                { "slug": "gpt-5.4", "input_modalities": ["text", "image"] },
                { "slug": "deepseek-v4-pro", "input_modalities": ["text"] },
                { "slug": "gpt-text-override", "input_modalities": ["text"] },
                { "slug": "deepseek-v4-flash", "input_modalities": ["text", "image"] }
            ]
        }"#;

        let result = build_simplified_catalog_from_texts("", catalog).expect("entries");
        let models = result.get("models").unwrap().as_array().unwrap();

        assert!(
            models[0].get("inputModalities").is_none(),
            "GPT text+image is inferred and must not become a sticky hidden override"
        );
        assert!(
            models[1].get("inputModalities").is_none(),
            "confirmed text-only capability is inferred and must remain registry-driven"
        );
        assert_eq!(
            models[2].get("inputModalities"),
            Some(&json!(["text"])),
            "an unknown model explicitly forced to text-only must round-trip"
        );
        assert_eq!(
            models[3].get("inputModalities"),
            Some(&json!(["text", "image"])),
            "an explicit image override for a registered text-only model must round-trip"
        );
    }

    #[test]
    fn build_simplified_catalog_returns_none_when_unparseable() {
        assert!(build_simplified_catalog_from_texts("", "not json").is_none());
        assert!(build_simplified_catalog_from_texts("", "{}").is_none());
        assert_eq!(
            build_simplified_catalog_from_texts("", r#"{"models": []}"#),
            Some(json!({"models": []})),
            "valid empty inventory is still authoritative"
        );
        assert!(
            build_simplified_catalog_from_texts(
                "",
                r#"{"models": [{"display_name": "no slug"}]}"#,
            )
            .is_none(),
            "entries lacking slug are skipped; a fully-skipped catalog yields None"
        );
    }

    #[test]
    fn codex_cli_candidates_are_non_empty() {
        let candidates = discovered_codex_cli_candidates();
        assert!(
            candidates
                .iter()
                .any(|candidate| candidate == Path::new("codex")),
            "codex CLI candidates must include the PATH entry"
        );
    }

    #[test]
    fn codex_bundled_models_command_uses_expected_program_and_args() {
        let command = codex_bundled_models_command(Path::new("codex"));
        assert_eq!(command.get_program(), "codex");
        assert_eq!(
            command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["debug", "models", "--bundled"]
        );
    }

    #[test]
    fn consumer_compatibility_bundle_beats_another_client_cache() {
        let template = preferred_codex_model_template(
            Some(json!({"slug": "gpt-5.5", "source": "other-client-cache"})),
            || {
                Ok(Some(
                    json!({"slug": "gpt-5.5", "source": "selected-consumer"}),
                ))
            },
        )
        .expect("select template")
        .expect("template");
        assert_eq!(template["source"], "selected-consumer");
    }

    #[test]
    fn consumer_compatibility_template_observes_changed_source() {
        let first = assemble_codex_model_catalog_template(
            None,
            Some(json!({"slug": "gpt-5.5", "source": "consumer-a"})),
        )
        .expect("first template");
        let second = assemble_codex_model_catalog_template(
            None,
            Some(json!({"slug": "gpt-5.5", "source": "consumer-b"})),
        )
        .expect("changed consumer template");
        assert_ne!(
            first, second,
            "a process-lifetime template must not hide a changed consumer/source"
        );
    }

    #[test]
    #[serial]
    fn consumer_compatibility_explicit_cli_blocks_unrelated_discovery() {
        let _home = TestHomeGuard::new();
        let path = get_home_dir().join("missing-runtime").join("codex.exe");
        let _restore = TestCodexCliPathGuard::new(Some(&path));
        assert!(
            codex_cli_candidates().is_empty(),
            "invalid explicit runtime must not expose a relative or unrelated candidate"
        );
    }

    struct TestCodexCliPathGuard(Option<std::ffi::OsString>);

    impl TestCodexCliPathGuard {
        fn new(path: Option<&Path>) -> Self {
            let previous = Self(std::env::var_os("CODEX_CLI_PATH"));
            match path {
                Some(path) => std::env::set_var("CODEX_CLI_PATH", path),
                None => std::env::remove_var("CODEX_CLI_PATH"),
            }
            previous
        }
    }

    impl Drop for TestCodexCliPathGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(value) => std::env::set_var("CODEX_CLI_PATH", value),
                None => std::env::remove_var("CODEX_CLI_PATH"),
            }
        }
    }

    #[test]
    #[serial]
    fn consumer_compatibility_snapshot_gate_controls_actual_projection_writer() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let executable = get_home_dir().join("declared-runtime/codex.exe");
        write_test_codex_executable(&executable, "offline-fixture-never-executed");
        let config_for = |version: &str| {
            toml::to_string(&json!({
                "model": "private-model",
                "model_provider": "custom",
                "model_providers": {"custom": {
                    "base_url": "https://example.invalid/v1",
                    "models": [{"model": "stale-model"}]
                }},
                "mcp_servers": {"node_repl": {"env": {
                    "CODEX_CLI_PATH": executable.to_string_lossy(),
                    "BROWSER_USE_CODEX_APP_VERSION": version
                }}}
            }))
            .unwrap()
        };
        let legacy = config_for("26.911.0");
        fs::create_dir_all(get_codex_config_dir()).unwrap();
        fs::write(get_codex_config_path(), &legacy).unwrap();
        let settings = json!({"modelCatalog": {"models": [{"model": "private-model"}]}});
        // The in-flight snapshot differs from the active file. A current
        // strict runtime must clean stale inline models without a CLI probe.
        let strict = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            &config_for("26.1029.61003"),
            CodexCatalogToolProfile::NativeResponses,
        )
        .unwrap();
        let strict: toml::Value = toml::from_str(&strict).unwrap();
        assert!(
            strict["model_providers"]["custom"].get("models").is_none(),
            "matching strict runtime must not retain private inline models"
        );
        assert!(strict.get("model_catalog_json").is_some());
        assert_eq!(
            strict["model_providers"]["custom"]["base_url"].as_str(),
            Some("https://example.invalid/v1")
        );
        let legacy_projected =
            prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings,
                &legacy,
                CodexCatalogToolProfile::NativeResponses,
            )
            .unwrap();
        let legacy_projected: toml::Value = toml::from_str(&legacy_projected).unwrap();
        assert!(
            legacy_projected["model_providers"]["custom"]["models"]
                .as_array()
                .is_some(),
            "legacy matching runtime must keep the inline projection"
        );
        let mut without_declaration: DocumentMut = legacy.parse().unwrap();
        without_declaration.remove("mcp_servers");
        for config in [
            without_declaration.to_string(),
            config_for("0.173.0"),
            config_for("invalid"),
        ] {
            let result = prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings,
                &config,
                CodexCatalogToolProfile::NativeResponses,
            )
            .unwrap();
            let result: toml::Value = toml::from_str(&result).unwrap();
            assert!(result["model_providers"]["custom"].get("models").is_none());
            assert!(result.get("model_catalog_json").is_some());
        }
        let override_executable = get_home_dir().join("terminal-runtime/codex.exe");
        write_test_codex_executable(&override_executable, "another-offline-runtime");
        std::env::set_var("CODEX_CLI_PATH", &override_executable);
        let overridden = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            &legacy,
            CodexCatalogToolProfile::NativeResponses,
        )
        .unwrap();
        let overridden: toml::Value = toml::from_str(&overridden).unwrap();
        assert!(
            overridden["model_providers"]["custom"]
                .get("models")
                .is_none(),
            "a different explicit CLI must not inherit the legacy Desktop exception"
        );
        assert!(overridden.get("model_catalog_json").is_some());
    }

    fn write_test_codex_executable(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn with_legacy_desktop_declaration(config: &str) -> String {
        let executable = get_home_dir().join("legacy-desktop-fixture/codex.exe");
        write_test_codex_executable(&executable, "offline-fixture-never-executed");
        let mut config: DocumentMut = config.parse().expect("valid test fixture config");
        let env = &mut config["mcp_servers"]["node_repl"]["env"];
        env["CODEX_CLI_PATH"] = toml_edit::value(executable.to_string_lossy().as_ref());
        env["BROWSER_USE_CODEX_APP_VERSION"] = toml_edit::value("26.911.0");
        config.to_string()
    }

    fn test_codex_consumer_key(name: &str) -> CodexConsumerKey {
        CodexConsumerKey {
            executable: PathBuf::from(name),
            executable_stamp: CodexExecutableStamp {
                length: 1,
                modified: Some(std::time::SystemTime::UNIX_EPOCH),
                revision: None,
            },
            package_stamps: Vec::new(),
            home: PathBuf::from("test-home"),
            codex_home: PathBuf::from("test-codex-home"),
            environment_codex_home: None,
            declared_desktop_version: None,
        }
    }

    #[test]
    fn consumer_compatibility_successful_profile_is_cached_for_unchanged_key() {
        use std::cell::Cell;
        let cache = Mutex::new(None);
        let calls = Cell::new(0);
        let key = test_codex_consumer_key("consumer-a");
        let now = std::time::Instant::now();
        let first = get_or_load_codex_consumer_profile(&cache, &key, now, || {
            calls.set(calls.get() + 1);
            Ok(Some(vec![json!({ "slug": "first" })]))
        })
        .expect("first profile load");
        let second = get_or_load_codex_consumer_profile(&cache, &key, now, || {
            calls.set(calls.get() + 1);
            Ok(Some(vec![json!({ "slug": "second" })]))
        })
        .expect("cached profile load");
        assert_eq!(first, Some(vec![json!({ "slug": "first" })]));
        assert_eq!(second, first);
        assert_eq!(calls.get(), 1, "unchanged consumer should load only once");
    }

    #[test]
    fn consumer_runtime_declaration_tracks_file_creation_replacement_and_removal() {
        let dir = tempfile::tempdir().expect("test config directory");
        let path = dir.path().join("config.toml");
        assert!(current_codex_runtime_declaration(&path).unwrap().is_none());

        let config =
            |value: &str| format!("[mcp_servers.node_repl.env]\nCODEX_CLI_PATH = '{value}'\n");
        fs::write(&path, config("first")).expect("first declaration");
        let first = current_codex_runtime_declaration(&path).unwrap().unwrap();
        assert_eq!(first.executable, Path::new("first"));

        // Allocate the replacement before removing the original so the
        // filesystem cannot reuse its identity within the same clock tick.
        let replacement = dir.path().join("replacement.toml");
        fs::write(&replacement, config("other")).expect("replacement declaration");
        fs::rename(&replacement, &path).expect("replace declaration");
        let second = current_codex_runtime_declaration(&path).unwrap().unwrap();
        assert_eq!(second.executable, Path::new("other"));

        fs::remove_file(&path).expect("remove declaration");
        assert!(current_codex_runtime_declaration(&path).unwrap().is_none());
    }

    #[test]
    fn consumer_profile_revision_expires_failed_probe_at_its_retry_boundary() {
        let cache = Mutex::new(None);
        let key = test_codex_consumer_key("consumer");
        let now = std::time::Instant::now();
        assert!(
            get_or_load_codex_consumer_profile(&cache, &key, now, || Ok(None))
                .unwrap()
                .is_none()
        );
        let entry = cache.lock().unwrap();
        let profile = entry.as_ref().unwrap();
        assert!(profile.is_current(&key, now));
        assert!(!profile.is_current(&key, now + CODEX_CONSUMER_FAILURE_RETRY_DELAY));
    }

    #[test]
    fn consumer_compatibility_failed_profile_load_can_retry() {
        use std::cell::Cell;
        let cache = Mutex::new(None);
        let calls = Cell::new(0);
        let key = test_codex_consumer_key("consumer-a");
        let now = std::time::Instant::now();
        let first = get_or_load_codex_consumer_profile(&cache, &key, now, || {
            calls.set(calls.get() + 1);
            Err(AppError::Message("temporary failure".to_string()))
        });
        assert!(first.is_err());
        let second = get_or_load_codex_consumer_profile(&cache, &key, now, || {
            calls.set(calls.get() + 1);
            Ok(Some(vec![json!({ "slug": "recovered" })]))
        })
        .expect("retry profile load");
        assert_eq!(second, Some(vec![json!({ "slug": "recovered" })]));
        assert_eq!(calls.get(), 2, "failed loads must not poison the cache");
    }

    #[test]
    fn consumer_compatibility_profile_changes_with_consumer_and_home() {
        let cache = Mutex::new(None);
        let now = std::time::Instant::now();
        let mut key = test_codex_consumer_key("consumer-a");
        for (index, change) in [
            "first",
            "path",
            "binary",
            "home",
            "codex-home",
            "environment-codex-home",
            "app-hint",
        ]
        .iter()
        .enumerate()
        {
            match *change {
                "path" => key.executable = PathBuf::from("consumer-b"),
                "binary" => key.executable_stamp.length += 1,
                "home" => key.home = PathBuf::from("another-home"),
                "codex-home" => key.codex_home = PathBuf::from("another-codex-home"),
                "environment-codex-home" => {
                    key.environment_codex_home = Some(PathBuf::from("process-codex-home"))
                }
                "app-hint" => key.declared_desktop_version = Some(vec![27, 101, 0]),
                _ => {}
            }
            let profile = get_or_load_codex_consumer_profile(&cache, &key, now, || {
                Ok(Some(vec![json!({"source": index})]))
            })
            .expect("changed source")
            .expect("profile");
            assert_eq!(
                profile[0]["source"], index,
                "{change} must invalidate the profile"
            );
        }
    }

    #[test]
    fn consumer_compatibility_failed_bundle_does_not_pin_static_template() {
        let cache = Mutex::new(None);
        let key = test_codex_consumer_key("consumer-a");
        let now = std::time::Instant::now();
        let failed = get_or_load_codex_consumer_profile(&cache, &key, now, || Ok(None)).unwrap();
        let fallback = assemble_codex_model_catalog_template(
            None,
            failed.as_deref().and_then(codex_consumer_model_template),
        )
        .unwrap();
        let recovered = get_or_load_codex_consumer_profile(
            &cache,
            &key,
            now + CODEX_CONSUMER_FAILURE_RETRY_DELAY,
            || {
                Ok(Some(vec![
                    json!({"slug": "gpt-5.5", "base_instructions": "Native runtime instructions", "source": "recovered-runtime"}),
                ]))
            },
        )
        .unwrap();
        let template = assemble_codex_model_catalog_template(
            None,
            recovered.as_deref().and_then(codex_consumer_model_template),
        )
        .unwrap();
        assert_ne!(template, fallback);
        assert_eq!(template["source"], "recovered-runtime");
    }

    #[test]
    fn consumer_compatibility_negative_probe_has_bounded_cooldown() {
        let cache = Mutex::new(None);
        let key = test_codex_consumer_key("consumer-a");
        let now = std::time::Instant::now();
        assert_eq!(
            get_or_load_codex_consumer_profile(&cache, &key, now, || Ok(None)).unwrap(),
            None
        );
        let repeated = get_or_load_codex_consumer_profile(&cache, &key, now, || {
            panic!("cooldown must avoid a repeated subprocess")
        });
        assert_eq!(repeated.unwrap(), None);
        let mut changed = key.clone();
        changed.executable_stamp.length += 1;
        let updated = get_or_load_codex_consumer_profile(&cache, &changed, now, || {
            Ok(Some(vec![json!({"source": "updated"})]))
        })
        .unwrap();
        assert_eq!(
            updated.unwrap()[0]["source"],
            "updated",
            "same-path upgrades invalidate negative entries too"
        );
    }

    #[test]
    fn consumer_compatibility_explicit_selection_is_fail_closed_and_paired() {
        let directory = tempfile::tempdir().unwrap();
        let desktop = directory.path().join("desktop-codex.exe");
        let terminal = directory.path().join("terminal-codex.exe");
        write_test_codex_executable(&desktop, "desktop-runtime");
        write_test_codex_executable(&terminal, "terminal-runtime");
        let hint = DeclaredCodexRuntime {
            executable: desktop.clone(),
            desktop_version: Some(vec![26, 1029, 61003]),
        };
        let context = |explicit, declared| {
            codex_consumer_context_from_inputs(
                explicit,
                declared,
                || panic!("declared consumers must bypass fallback discovery"),
                directory.path().to_path_buf(),
                directory.path().join("codex-home"),
            )
        };
        let selected = context(None, Some(hint.clone()));
        assert_eq!(
            selected.key.as_ref().unwrap().executable,
            fs::canonicalize(&desktop).unwrap()
        );
        assert_eq!(
            codex_desktop_version_for_consumer(&selected),
            hint.desktop_version
        );
        let same_override = context(Some(desktop.clone()), Some(hint.clone()));
        assert_eq!(
            codex_desktop_version_for_consumer(&same_override),
            hint.desktop_version
        );
        let terminal_override = context(Some(terminal.clone()), Some(hint.clone()));
        assert_eq!(
            codex_desktop_version_for_consumer(&terminal_override),
            None,
            "another terminal CLI cannot inherit Desktop compatibility"
        );
        for invalid in [
            directory.path().join("missing.exe"),
            PathBuf::from("codex"),
            PathBuf::new(),
        ] {
            let rejected = context(Some(invalid), Some(hint.clone()));
            assert!(rejected.explicitly_declared);
            assert!(
                rejected.key.is_none(),
                "invalid explicit declaration must have an unresolved consumer"
            );
            assert!(!codex_consumer_allows_shared_cache_template(&rejected));
        }
        // Even an existing selected file whose metadata probe fails cannot use
        // another installation's shared-cache shape or a second executable.
        assert!(!codex_consumer_allows_shared_cache_template(&selected));
        assert_eq!(
            selected.key.unwrap().executable,
            fs::canonicalize(desktop).unwrap()
        );
    }

    #[test]
    fn consumer_compatibility_same_path_and_npm_package_replacement_invalidate() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("codex.cmd");
        write_test_codex_executable(&executable, "old");
        let context = || {
            codex_consumer_context_from_inputs(
                Some(executable.clone()),
                None,
                || None,
                directory.path().to_path_buf(),
                directory.path().join("codex-home"),
            )
        };
        let first = context().key.unwrap();
        fs::write(&executable, "new-consumer").unwrap();
        let replaced = context().key.unwrap();
        assert_ne!(
            first, replaced,
            "same-path binary replacement must change the key"
        );
        let manifest = directory
            .path()
            .join("node_modules/@openai/codex/package.json");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(&manifest, r#"{"version":"0.166.0"}"#).unwrap();
        let installed = context().key.unwrap();
        assert_ne!(
            replaced, installed,
            "npm package installation must invalidate an unchanged wrapper"
        );
        fs::write(&manifest, r#"{"version":"0.167.0-alpha.1"}"#).unwrap();
        assert_ne!(
            installed,
            context().key.unwrap(),
            "npm package update must invalidate an unchanged wrapper"
        );
    }

    #[test]
    fn consumer_compatibility_canonical_npm_bin_package_replacement_invalidates() {
        let directory = tempfile::tempdir().unwrap();
        let package = directory.path().join("lib/node_modules/@openai/codex");
        let executable = package.join("bin/codex.js");
        write_test_codex_executable(&executable, "unchanged-npm-wrapper");
        let manifest = package.join("package.json");
        fs::write(&manifest, r#"{"version":"0.166.0"}"#).unwrap();
        let context = || {
            codex_consumer_context_from_inputs(
                Some(executable.clone()),
                None,
                || None,
                directory.path().to_path_buf(),
                directory.path().join("codex-home"),
            )
        };
        let before = context().key.unwrap();
        assert!(before
            .package_stamps
            .iter()
            .any(|(path, stamp)| path == &fs::canonicalize(&manifest).unwrap() && stamp.is_some()));
        fs::write(&manifest, r#"{"version":"0.167.0-alpha.1"}"#).unwrap();
        assert_ne!(
            before,
            context().key.unwrap(),
            "canonical POSIX npm bin layout must stamp its actual ancestor manifest"
        );
    }

    #[test]
    fn consumer_compatibility_failed_explicit_probe_never_tries_another_binary() {
        let directory = tempfile::tempdir().unwrap();
        let explicit = directory.path().join("declared-codex.exe");
        let unrelated = directory.path().join("other-codex.exe");
        write_test_codex_executable(&explicit, "declared-runtime");
        write_test_codex_executable(&unrelated, "unrelated-runtime");
        let context = codex_consumer_context_from_inputs(
            Some(explicit.clone()),
            None,
            || resolve_codex_cli_candidate(&unrelated, true),
            directory.path().to_path_buf(),
            directory.path().join("codex-home"),
        );
        let cache = Mutex::new(None);
        let mut probed = Vec::new();
        let result = load_codex_consumer_profile_with(
            &context,
            &cache,
            std::time::Instant::now(),
            |executable| {
                probed.push(executable.to_path_buf());
                Ok(None)
            },
        )
        .unwrap();
        assert_eq!(result, None);
        assert_eq!(probed, vec![fs::canonicalize(&explicit).unwrap()]);
        assert!(!codex_consumer_allows_shared_cache_template(&context));
        let missing = codex_consumer_context_from_inputs(
            Some(directory.path().join("missing.exe")),
            None,
            || panic!("invalid explicit consumers must bypass fallback discovery"),
            directory.path().to_path_buf(),
            directory.path().join("codex-home"),
        );
        assert_eq!(
            load_codex_consumer_profile_with(
                &missing,
                &cache,
                std::time::Instant::now(),
                |_| panic!("missing explicit paths must never execute")
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn consumer_compatibility_windows_store_fallback_selects_registered_bundled_cli() {
        let directory = tempfile::tempdir().unwrap();
        let installed = |name: &str, layout: &str| {
            let executable = directory.path().join(name).join(layout);
            write_test_codex_executable(&executable, "offline-fixture-never-executed");
            executable
        };
        let older = "OpenAI.Codex_26.900.0.0_x64__publisher";
        let newer = "openai.codex_26.1000.0.0_x64__publisher";
        let missing = "OpenAI.Codex_26.1100.0.0_x64__publisher";
        let unrelated = "OpenAI.CodexPrimaryRuntime_99.0.0.0_x64__publisher";
        let legacy_layout = "app/resources/codex-cli/bin/codex.exe";
        let current_layout = "app/resources/codex.exe";
        let old_cli = installed(older, legacy_layout);
        let new_cli = installed(newer, current_layout);
        installed(unrelated, current_layout);
        fs::create_dir_all(directory.path().join(missing).join(legacy_layout)).unwrap();

        let packages = [older, missing, newer, unrelated]
            .into_iter()
            .filter_map(|name| {
                Some((
                    windows_store_codex_package_version(name)?,
                    directory.path().join(name),
                ))
            })
            .collect::<Vec<_>>();
        assert_eq!(packages.len(), 3);
        assert!(
            windows_store_codex_package_version("OpenAI.Codex_26.1100_x64__publisher").is_none()
        );
        let context = codex_consumer_context_from_inputs(
            None,
            None,
            || resolve_windows_store_codex_cli(packages.clone()),
            directory.path().to_path_buf(),
            directory.path().join("codex-home"),
        );
        assert!(!context.explicitly_declared);
        let canonical_executable = fs::canonicalize(new_cli).unwrap();
        assert_eq!(
            context.key.as_ref().unwrap().executable,
            canonical_executable
        );
        assert_eq!(codex_desktop_version_for_consumer(&context), None);

        // Old installs can put the CLI under resources/codex-cli/bin.
        assert_eq!(
            resolve_windows_store_codex_cli(vec![packages[0].clone()]),
            Some(fs::canonicalize(old_cli).unwrap())
        );
    }

    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn write_compatibility_native_fixture(path: &Path) {
        write_test_codex_executable(path, "fixture");
        let header = if cfg!(windows) {
            b"MZ00"
        } else if cfg!(target_os = "macos") {
            b"\xcf\xfa\xed\xfe"
        } else {
            b"\x7fELF"
        };
        fs::write(path, header).unwrap();
    }

    #[test]
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn compatibility_monitor_skips_wrappers_and_the_already_selected_desktop_bundle() {
        let temp = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "codex.exe" } else { "codex" };
        let wrapper = temp.path().join("wrapper").join(name);
        let desktop = temp.path().join("desktop").join(name);
        let standalone = temp.path().join("cli").join(name);
        write_test_codex_executable(&wrapper, "#!/bin/sh\nexit 1\n");
        write_compatibility_native_fixture(&desktop);
        write_compatibility_native_fixture(&standalone);

        let desktop = fs::canonicalize(desktop).unwrap();
        assert!(standalone_codex_compatibility_executable(
            [wrapper.clone(), desktop.clone()],
            std::slice::from_ref(&desktop)
        )
        .is_none());
        assert_eq!(
            standalone_codex_compatibility_executable(
                [wrapper, desktop.clone(), standalone.clone()],
                &[desktop],
            ),
            Some(fs::canonicalize(standalone).unwrap()),
        );
    }

    #[test]
    #[cfg(windows)]
    fn compatibility_monitor_prefers_running_desktop_and_skips_staged_bundles_on_path() {
        let temp = tempfile::tempdir().unwrap();
        let native = |layout: &str| {
            let path = temp.path().join(layout).join("codex.exe");
            write_compatibility_native_fixture(&path);
            fs::canonicalize(path).unwrap()
        };
        let old_running = native("desktop-old");
        let current_running = native("desktop-current");
        let staged = native("desktop-staged");
        let standalone = native("cli");
        let wrapper = temp.path().join("wrapper/codex.exe");
        write_test_codex_executable(&wrapper, "#!/bin/sh\nexit 1\n");
        let shell = temp.path().join("desktop-shell/Codex.exe");
        let unified_shell = temp.path().join("unified-shell/ChatGPT.exe");
        write_compatibility_native_fixture(&shell);
        write_compatibility_native_fixture(&unified_shell);
        let process = |pid: u32, path: &Path, started_at: &str, is_app_server: bool| {
            crate::commands::CodexAppServerProcessDiagnostics {
                pid,
                name: Some("codex.exe".to_owned()),
                executable_path: Some(path.to_string_lossy().into_owned()),
                command_line: None,
                started_at: Some(started_at.to_owned()),
                is_app_server,
            }
        };
        let running = desktop_codex_compatibility_executables(
            vec![
                process(20, &old_running, "2026-12-07T12:00:00+08:00", true),
                process(10, &current_running, "2026-12-07T05:00:00Z", true),
                process(30, &standalone, "2026-12-07T06:00:00Z", false),
                process(40, &wrapper, "2026-12-07T07:00:00Z", true),
                process(50, Path::new("codex.exe"), "2026-12-07T08:00:00Z", true),
                process(60, &shell, "2026-12-07T09:00:00Z", true),
                process(70, &unified_shell, "2026-12-07T10:00:00Z", true),
            ],
            Some(staged.clone()),
        );
        assert_eq!(running, vec![current_running, old_running, staged.clone()]);
        assert_eq!(
            standalone_codex_compatibility_executable(
                running
                    .iter()
                    .cloned()
                    .chain([shell, unified_shell, standalone.clone()]),
                &running,
            ),
            Some(standalone),
        );
        assert_eq!(
            desktop_codex_compatibility_executables(Vec::new(), Some(staged.clone())),
            vec![staged],
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn compatibility_monitor_resolves_official_npm_launchers_to_native_binaries() {
        let Some((platform_package, target, binary_name)) = codex_npm_platform_layout() else {
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path();
        let package = prefix.join("node_modules/@openai/codex");
        let launcher = if cfg!(windows) {
            prefix.join("codex.cmd")
        } else {
            package.join("bin/codex.js")
        };
        write_test_codex_executable(&launcher, "fixture launcher");
        let legacy = package
            .join("vendor")
            .join(target)
            .join("bin")
            .join(binary_name);
        let hoisted = prefix
            .join("node_modules/@openai")
            .join(platform_package)
            .join("vendor")
            .join(target)
            .join("bin")
            .join(binary_name);
        let nested = package
            .join("node_modules/@openai")
            .join(platform_package)
            .join("vendor")
            .join(target)
            .join("bin")
            .join(binary_name);

        write_compatibility_native_fixture(&legacy);
        assert!(codex_compatibility_executable_from_npm_launcher(&launcher).is_none());
        fs::write(package.join("package.json"), "{}").unwrap();
        assert_eq!(
            codex_compatibility_executable_from_npm_launcher(&launcher),
            Some(fs::canonicalize(legacy).unwrap()),
        );
        write_compatibility_native_fixture(&hoisted);
        assert_eq!(
            codex_compatibility_executable_from_npm_launcher(&launcher),
            Some(fs::canonicalize(hoisted).unwrap()),
        );
        write_compatibility_native_fixture(&nested);
        assert_eq!(
            codex_compatibility_executable_from_npm_launcher(&launcher),
            Some(fs::canonicalize(nested).unwrap()),
        );
    }

    #[test]
    #[cfg(windows)]
    fn consumer_compatibility_windows_path_skips_execution_aliases_before_cli_shims() {
        let directory = tempfile::tempdir().unwrap();
        let aliases = directory.path().join("Microsoft/WindowsApps");
        let npm = directory.path().join("npm");
        write_test_codex_executable(&aliases.join("codex.exe"), "execution-alias-fixture");
        let shell_shim = npm.join("codex.cmd");
        write_test_codex_executable(&shell_shim, "npm-cli-shim-fixture");
        assert_eq!(
            resolve_codex_cli_on_paths(Path::new("codex"), [aliases.clone(), npm]),
            Some(fs::canonicalize(shell_shim).unwrap())
        );
        assert!(resolve_codex_cli_on_paths(Path::new("codex"), [aliases]).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn consumer_compatibility_path_skips_non_executable_codex_files() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let stale = directory.path().join("stale/codex");
        let executable = directory.path().join("actual/codex");
        write_test_codex_executable(&stale, "not-executable");
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();
        write_test_codex_executable(&executable, "actual-runtime");
        assert_eq!(
            resolve_codex_cli_on_paths(
                Path::new("codex"),
                [
                    stale.parent().unwrap().to_path_buf(),
                    executable.parent().unwrap().to_path_buf()
                ]
            ),
            Some(fs::canonicalize(&executable).unwrap())
        );
        assert!(resolve_codex_cli_candidate(&stale, true).is_none());
    }

    #[test]
    fn consumer_compatibility_declaration_does_not_confuse_cli_and_app_versions() {
        let parsed = declared_codex_runtime(
            r#"
[mcp_servers.node_repl.env]
CODEX_CLI_PATH = 'C:\runtime\codex.exe'
BROWSER_USE_CODEX_APP_VERSION = '26.1029.61003'
"#,
        )
        .unwrap();
        assert_eq!(parsed.desktop_version, Some(vec![26, 1029, 61003]));
        for unknown in [
            "0.166.0",
            "26",
            "123",
            "26.1029",
            "26.1029.61003-alpha.1",
            "malformed",
        ] {
            assert_eq!(parse_codex_desktop_version(unknown), None, "{unknown}");
        }
        assert_eq!(
            parse_codex_desktop_version("27.101.0"),
            Some(vec![27, 101, 0])
        );
    }

    #[test]
    fn consumer_compatibility_older_bundle_supplies_its_own_template_shape() {
        let models = vec![
            json!({"slug": "gpt-5.4", "base_instructions": "Native older runtime instructions", "source": "older-consumer"}),
        ];
        let template = codex_consumer_model_template(&models).unwrap();
        assert_eq!(template["source"], "older-consumer");
        assert_eq!(template["slug"], "gpt-5.4");
        assert!(codex_consumer_model_template(&[json!({"slug": "invalid"})]).is_none());
    }

    #[test]
    fn codex_cli_candidates_include_user_node_manager_bins() {
        let temp_home = tempfile::tempdir().expect("create temp home");
        let home = temp_home.path();
        let expected = [
            home.join(".nvm/versions/node/v22.14.0/bin/codex"),
            home.join(".volta/bin/codex"),
            home.join(".asdf/shims/codex"),
            home.join(".local/share/mise/shims/codex"),
            home.join(".local/share/fnm/node-versions/v22.14.0/installation/bin/codex"),
        ];

        for candidate in &expected {
            std::fs::create_dir_all(candidate.parent().expect("candidate parent"))
                .expect("create candidate parent");
            std::fs::write(candidate, "").expect("create candidate");
        }

        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        push_home_codex_cli_candidates(&mut candidates, &mut seen, home);

        for candidate in expected {
            assert!(
                candidates.contains(&candidate),
                "user-level Codex CLI candidate should be discovered: {}",
                candidate.display()
            );
        }
    }

    #[test]
    fn codex_cli_candidates_deduplicate_entries() {
        let temp_home = tempfile::tempdir().expect("create temp home");
        let home = temp_home.path();
        let candidate = home.join(".volta/bin/codex");
        std::fs::create_dir_all(candidate.parent().expect("candidate parent"))
            .expect("create candidate parent");
        std::fs::write(&candidate, "").expect("create candidate");

        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        push_existing_codex_cli_candidate(&mut candidates, &mut seen, candidate.clone());
        push_home_codex_cli_candidates(&mut candidates, &mut seen, home);

        assert_eq!(
            candidates.iter().filter(|path| **path == candidate).count(),
            1,
            "duplicate candidates should be removed"
        );
    }

    #[test]
    fn static_template_is_valid_json_with_slug() {
        let template =
            load_codex_model_template_static().expect("static template must parse as valid JSON");
        assert_eq!(
            template.get("slug").and_then(|v| v.as_str()),
            Some("gpt-5.5"),
            "static template slug must be gpt-5.5"
        );
    }

    #[test]
    fn static_template_has_required_keys() {
        let template =
            load_codex_model_template_static().expect("static template must parse as valid JSON");
        for key in &[
            "model_messages",
            "base_instructions",
            "context_window",
            "display_name",
        ] {
            assert!(
                template.get(key).is_some(),
                "static template must contain key '{key}'"
            );
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn set_catalog_json_field_preserves_absolute_unc_path() {
        let input = r#"model_provider = "custom"
model = "glm-5"
"#;
        // Simulate a WSL UNC path as cc-switch would see it on Windows. Codex's
        // AbsolutePathBuf requires the full absolute path; UNC remains portable
        // between the Windows process and its WSL-backed config directory.
        let unc_path =
            Path::new(r"\\wsl.localhost\Ubuntu\home\user\.codex\cc-switch-model-catalog.json");

        let result = set_codex_model_catalog_json_field(input, Some(unc_path)).unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        let written_path = parsed
            .get("model_catalog_json")
            .and_then(|v| v.as_str())
            .expect("model_catalog_json should be set");
        assert_eq!(
            written_path,
            unc_path.to_string_lossy(),
            "should preserve the absolute UNC path"
        );
        assert!(Path::new(written_path).is_absolute());
    }

    #[test]
    fn set_catalog_json_field_preserves_absolute_path() {
        let input = r#"model_provider = "custom"
model = "glm-5"
"#;
        let regular_path = Path::new("/home/user/.codex/cc-switch-model-catalog.json");

        let result = set_codex_model_catalog_json_field(input, Some(regular_path)).unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();

        assert_eq!(
            parsed.get("model_catalog_json").and_then(|v| v.as_str()),
            Some(regular_path.to_string_lossy().as_ref()),
            "should preserve the full path required by Codex AbsolutePathBuf"
        );
    }

    #[test]
    fn set_catalog_json_none_removes_cc_switch_owned_by_filename() {
        // After the WSL fix, TOML may contain a Linux-style path.
        // The None arm must still remove it (file_name match catches any format).
        let input = r#"model_catalog_json = "/home/user/.codex/cc-switch-model-catalog.json"
"#;
        let result = set_codex_model_catalog_json_field(input, None).unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();
        assert!(
            parsed.get("model_catalog_json").is_none(),
            "None arm should remove cc-switch-owned field regardless of path format"
        );
    }

    #[test]
    fn set_catalog_json_none_preserves_user_owned_catalog() {
        let input = r#"model_catalog_json = "/Users/me/.codex/my-custom-catalog.json"
"#;
        let result = set_codex_model_catalog_json_field(input, None).unwrap();
        let parsed: toml::Value = toml::from_str(&result).unwrap();
        assert_eq!(
            parsed.get("model_catalog_json").and_then(|v| v.as_str()),
            Some("/Users/me/.codex/my-custom-catalog.json"),
            "None arm should NOT remove user-owned catalog"
        );
    }

    #[test]
    fn no_catalog_projection_clears_standalone_empty_catalog_marker() {
        let revision = "sha256-0000000000000000000000000000000000000000000000000000000000000000";
        let input = format!(
            "model_provider = \"custom\"\nmodel_catalog_json = \"user-catalog.json\"\n{CODEX_EMPTY_CATALOG_REVISION_COMMENT} {revision}\n"
        );
        let projected = set_codex_model_catalog_projection_fields(&input, None, None, None, false)
            .expect("direct no-catalog projection");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        assert_eq!(
            parsed
                .get("model_catalog_json")
                .and_then(toml::Value::as_str),
            Some("user-catalog.json"),
            "user-owned external pointer must remain intact"
        );
        assert!(
            codex_empty_catalog_revision_from_config(&projected).is_none(),
            "CCSwitch-owned empty-catalog marker must not survive ownership release"
        );
    }

    #[test]
    fn no_catalog_projection_removes_stale_inline_models_but_preserves_external_pointer() {
        let input = r#"model_provider = "custom"
model_catalog_json = "user-catalog.json"

[model_providers.custom]
base_url = "https://user-provider.example.invalid/v1"
models = [{ model = "stale-ccswitch-model" }]
"#;
        let projected = set_codex_model_catalog_projection_fields(&input, None, None, None, false)
            .expect("direct no-catalog projection");
        let parsed: toml::Value = toml::from_str(&projected).expect("parse projected config");
        assert_eq!(
            parsed
                .get("model_catalog_json")
                .and_then(toml::Value::as_str),
            Some("user-catalog.json"),
            "user-owned external pointer must remain intact"
        );
        assert!(
            parsed["model_providers"]["custom"].get("models").is_none(),
            "CCSwitch inline projection must not survive catalog ownership release"
        );
    }

    #[test]
    #[serial]
    fn restore_marker_only_empty_catalog_uses_managed_path_and_preserves_external_pointer() {
        let _home = TestHomeGuard::new();
        let mut catalog = json!({
            "models": [],
            "ccSwitchModelProvider": "custom"
        });
        let revision = bind_codex_catalog_revision(&mut catalog, Some("custom"));
        let config = format!(
            "model_provider = \"custom\"\nmodel_catalog_json = \"user-catalog.json\"\n{CODEX_EMPTY_CATALOG_REVISION_COMMENT} {revision}\n"
        );
        write_codex_live_config_atomic(Some(&config)).expect("seed marker-only config");

        restore_codex_model_catalog_snapshot(&catalog, &config, None)
            .expect("restore marker-only empty catalog");

        let restored = read_codex_config_text().expect("read restored config");
        assert_eq!(restored, config);
        assert!(get_codex_model_catalog_path().exists());
        let written: Value =
            read_json_file(&get_codex_model_catalog_path()).expect("read restored managed catalog");
        assert_eq!(written, catalog);
    }

    #[test]
    #[serial]
    fn restore_marker_only_catalog_rejects_non_empty_snapshot() {
        let _home = TestHomeGuard::new();
        let mut catalog = json!({
            "models": [{"slug": "must-not-restore"}],
            "ccSwitchModelProvider": "custom"
        });
        let revision = bind_codex_catalog_revision(&mut catalog, Some("custom"));
        let config = format!(
            "model_provider = \"custom\"\nmodel_catalog_json = \"user-catalog.json\"\n{CODEX_EMPTY_CATALOG_REVISION_COMMENT} {revision}\n"
        );
        write_codex_live_config_atomic(Some(&config)).expect("seed marker-only config");

        let error = restore_codex_model_catalog_snapshot(&catalog, &config, None)
            .expect_err("marker-only restore must require an empty models array");
        assert!(error.to_string().contains("does not match"));
        assert!(!get_codex_model_catalog_path().exists());
    }

    #[test]
    fn resolve_catalog_finds_relative_filename() {
        let config_text = r#"model_provider = "custom"
model_catalog_json = "cc-switch-model-catalog.json"
"#;
        let base_dir = PathBuf::from("/home/user/.codex");
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        assert_eq!(
            result,
            Some(base_dir.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)),
            "relative filename should resolve under base_dir for file I/O"
        );
    }

    #[test]
    fn resolve_catalog_rejects_absolute_path_outside_config_dir() {
        let config_text = r#"model_catalog_json = "/tmp/secret/cc-switch-model-catalog.json"
"#;
        let base_dir = PathBuf::from("/home/user/.codex");
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        assert_eq!(
            result, None,
            "absolute path outside ~/.codex must not be accepted"
        );
    }

    #[test]
    fn resolve_catalog_accepts_absolute_path_inside_config_dir() {
        let config_text = r#"model_catalog_json = "/home/user/.codex/cc-switch-model-catalog.json"
"#;
        let base_dir = PathBuf::from("/home/user/.codex");
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        assert_eq!(
            result,
            Some(base_dir.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)),
            "absolute path inside ~/.codex should be accepted"
        );
    }

    #[test]
    fn resolve_catalog_rejects_traversal_to_parent_directory() {
        let config_text = r#"model_catalog_json = "../cc-switch-model-catalog.json"
"#;
        let base_dir = PathBuf::from("/home/user/.codex");
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        assert_eq!(
            result, None,
            "relative traversal outside ~/.codex must not be accepted"
        );
    }

    #[test]
    fn resolve_catalog_rejects_symlink_escaping_config_dir() {
        // 词法包含可被符号链接绕过：~/.codex/link -> 外部目录，
        // "link/cc-switch-model-catalog.json" 词法上在 base 内，真实读取却落到
        // base 外。canonicalize 之后的二次校验必须拒绝。
        let temp = tempfile::tempdir().expect("tempdir");
        let base_dir = temp.path().join("codex");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&base_dir).expect("create base");
        fs::create_dir_all(&outside_dir).expect("create outside");
        let escaped_file = outside_dir.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
        fs::write(&escaped_file, r#"{"models":[]}"#).expect("write escaped catalog");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_dir, base_dir.join("link")).expect("symlink");
        #[cfg(windows)]
        if let Err(error) = std::os::windows::fs::symlink_dir(&outside_dir, base_dir.join("link")) {
            if error.raw_os_error() == Some(1314) {
                return;
            }
            panic!("symlink: {error}");
        }

        let config_text = r#"model_catalog_json = "link/cc-switch-model-catalog.json"
"#;
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        assert_eq!(
            result, None,
            "symlink escaping the config dir must be rejected after canonicalization"
        );
    }

    #[test]
    fn resolve_catalog_accepts_real_file_inside_config_dir() {
        // 存在于 base 内的真实文件：canonical 校验通过后仍应接受
        let temp = tempfile::tempdir().expect("tempdir");
        let base_dir = temp.path().join("codex");
        fs::create_dir_all(&base_dir).expect("create base");
        let catalog_file = base_dir.join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME);
        fs::write(&catalog_file, r#"{"models":[]}"#).expect("write catalog");

        let config_text = r#"model_catalog_json = "cc-switch-model-catalog.json"
"#;
        let result = resolve_cc_switch_catalog_path(config_text, &base_dir);
        let resolved = result.expect("real file inside config dir should be accepted");
        assert_eq!(
            resolved.file_name().and_then(|n| n.to_str()),
            Some(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
        );
    }

    #[test]
    fn read_limited_string_rejects_oversized_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("huge.json");
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(MAX_CODEX_CATALOG_BYTES + 1).expect("set_len");

        let result = read_limited_string(&path, MAX_CODEX_CATALOG_BYTES);
        assert!(
            result.is_err(),
            "file larger than MAX_CODEX_CATALOG_BYTES must be rejected"
        );
    }

    #[test]
    /// 模型合并应保持 CCSM 路由边界，并为同 slug 模型保留官方扩展元数据。
    fn merge_codex_models_preserves_official_metadata_without_native_only_models() {
        let official_models = json!([
            {
                "slug": "gpt-5.5",
                "display_name": "Official GPT-5.5",
                "native_capability": { "app_personality": true }
            },
            {
                "slug": "gpt-5.6-sol",
                "display_name": "GPT-5.6 Sol",
                "native_capability": { "app_personality": true }
            }
        ]);
        let routed_models = json!([
            { "model": "qwen3.6", "display_name": "Qwen 3.6" },
            { "model": "gpt-5.5", "display_name": "Routed GPT-5.5" }
        ]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let ids = merged
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["qwen3.6", "gpt-5.5"]);
        assert_eq!(
            merged[1].get("display_name").and_then(Value::as_str),
            Some("Official GPT-5.5"),
            "official picker metadata should override the routed representation"
        );
        assert_eq!(
            merged[1].get("native_capability"),
            Some(&json!({ "app_personality": true })),
            "official-only metadata must survive a same-slug merge"
        );
    }

    #[test]
    /// GPT-5.6 同 slug 合并必须保留官方 max/ultra 推理档、速度档和展示名，
    /// 但 picker priority 必须使用路由目录的最终顺序，否则用户选择的前五会被官方优先级覆盖。
    fn merge_codex_models_preserves_official_gpt56_picker_metadata() {
        let official_models = json!([{
            "slug": "gpt-5.6-sol",
            "priority": 1,
            "display_name": "GPT-5.6-Sol",
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                { "effort": "low", "description": "Low" },
                { "effort": "medium", "description": "Medium" },
                { "effort": "high", "description": "High" },
                { "effort": "xhigh", "description": "Extra High" },
                { "effort": "max", "description": "Max" },
                { "effort": "ultra", "description": "Ultra" }
            ],
            "additional_speed_tiers": ["fast"],
            "service_tiers": [{ "id": "priority", "name": "Fast" }]
        }]);
        let routed_models = json!([{
            "model": "gpt-5.6-sol",
            "priority": 1004,
            "display_name": "gpt-5.6-sol",
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                { "effort": "low" },
                { "effort": "medium" },
                { "effort": "high" },
                { "effort": "xhigh" }
            ],
            "additional_speed_tiers": [],
            "service_tiers": []
        }]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let model = merged.first().expect("merged model");
        let efforts = model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .expect("official reasoning levels")
            .iter()
            .filter_map(|level| level.get("effort").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(
            model.get("display_name").and_then(Value::as_str),
            Some("GPT-5.6-Sol")
        );
        assert_eq!(
            model.get("priority").and_then(Value::as_u64),
            Some(1004),
            "routed picker priority must override the official same-slug priority"
        );
        assert_eq!(
            efforts,
            vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(model.get("additional_speed_tiers"), Some(&json!(["fast"])));
        assert_eq!(
            model
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(6)
        );
    }

    #[test]
    fn official_reasoning_aliases_project_the_same_choices_in_json_and_inline_toml() {
        let specs = [review_codex_catalog_spec("gpt-6.2-sol")];
        let routed = [json!({
            "model": "gpt-6.2-sol",
            "supported_reasoning_levels": [{"effort": "medium"}]
        })];
        for (official, expected_levels, expected_default) in [
            (
                json!({
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "max"}, {"reasoningEffort": "ultra"}
                    ],
                    "defaultReasoningEffort": "max"
                }),
                vec!["max", "ultra"],
                Some("max"),
            ),
            (
                json!({
                    "supported_reasoning_levels": null,
                    "supported_reasoning_efforts": [{"reasoning_effort": "max"}],
                    "supportedReasoningEfforts": [{"reasoningEffort": "ultra"}],
                    "supportedReasoningLevels": [{"effort": "low"}],
                    "default_reasoning_effort": "max",
                    "defaultReasoningEffort": "ultra",
                    "defaultReasoningLevel": "low"
                }),
                vec!["max"],
                Some("max"),
            ),
            (
                json!({
                    "supported_reasoning_levels": [],
                    "supported_reasoning_efforts": [{"reasoning_effort": "high"}],
                    "supportedReasoningEfforts": [{"reasoningEffort": "max"}],
                    "supportedReasoningLevels": [{"effort": "low"}],
                    "default_reasoning_level": "max",
                    "default_reasoning_effort": "high",
                    "defaultReasoningEffort": "max",
                    "defaultReasoningLevel": "low"
                }),
                vec![],
                None,
            ),
        ] {
            let mut official = official;
            official["slug"] = json!("gpt-6.2-sol");
            let models = merge_codex_models(std::slice::from_ref(&official), &routed);
            for (field, effort_field) in CODEX_PICKER_REASONING_LEVEL_FIELDS
                .into_iter()
                .zip(CODEX_PICKER_REASONING_ENTRY_FIELDS)
                .filter(|(field, _)| {
                    matches!(
                        *field,
                        "supported_reasoning_levels" | "supportedReasoningEfforts"
                    ) || official.get(*field).is_some()
                })
            {
                let levels = models[0][field]
                    .as_array()
                    .expect("projected JSON array")
                    .iter()
                    .map(|level| level[effort_field].as_str().expect("projected JSON effort"))
                    .collect::<Vec<_>>();
                assert_eq!(levels, expected_levels, "JSON field {field}");
            }
            for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS {
                if field != "defaultReasoningLevel" || official.get(field).is_some() {
                    assert_eq!(
                        models[0][field].as_str(),
                        expected_default,
                        "JSON field {field}"
                    );
                }
            }

            for models in [models, vec![official]] {
                let catalog = json!({ "models": models });
                let inline_entry = codex_provider_models_toml_array(&specs, Some(&catalog));
                let inline = inline_entry
                    .as_value()
                    .and_then(toml_edit::Value::as_array)
                    .and_then(|models| models.get(0))
                    .and_then(toml_edit::Value::as_inline_table)
                    .expect("inline model");
                for (field, effort_field) in [
                    ("supported_reasoning_levels", "effort"),
                    ("supported_reasoning_efforts", "reasoning_effort"),
                    ("supportedReasoningEfforts", "reasoningEffort"),
                ] {
                    let levels = inline
                        .get(field)
                        .and_then(toml_edit::Value::as_array)
                        .expect("projected inline array")
                        .iter()
                        .map(|level| {
                            level
                                .as_inline_table()
                                .and_then(|level| level.get(effort_field))
                                .and_then(toml_edit::Value::as_str)
                                .expect("projected inline effort")
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(levels, expected_levels, "TOML field {field}");
                }
                assert_eq!(
                    inline
                        .get("defaultReasoningEffort")
                        .and_then(toml_edit::Value::as_str),
                    expected_default
                );
            }
        }
    }

    #[test]
    fn official_reasoning_aliases_keep_native_level_metadata_and_default_only_models() {
        let native = json!([{"effort": "max", "description": "Native max", "future": true}]);
        let official = [
            json!({"slug": "with-levels", "supported_reasoning_levels": native.clone()}),
            json!({"slug": "default-only", "defaultReasoningLevel": " max "}),
        ];
        let routed = [
            json!({"slug": "with-levels"}),
            json!({"slug": "default-only"}),
        ];
        let models = merge_codex_models(&official, &routed);
        assert_eq!(models[0]["supported_reasoning_levels"], native);
        for field in CODEX_PICKER_DEFAULT_REASONING_FIELDS {
            assert_eq!(models[1][field], "max", "default-only field {field}");
        }
        assert!(models[1].get("supported_reasoning_levels").is_none());

        let mut config = DocumentMut::new();
        config["models"] = codex_provider_models_toml_array(
            &[review_codex_catalog_spec("default-only")],
            Some(&json!({"models": models})),
        );
        let config: toml::Value = toml::from_str(&config.to_string()).expect("inline config");
        let inline = &config["models"][0];
        assert_eq!(inline["defaultReasoningEffort"].as_str(), Some("max"));
        for field in CODEX_PICKER_REASONING_LEVEL_FIELDS {
            assert!(
                inline.get(field).is_none(),
                "default-only inline field {field}"
            );
        }
    }

    #[test]
    fn invalid_picker_default_uses_first_recognized_effort_in_catalog_cache_and_inline() {
        let official = [json!({
            "slug": "invalid-default",
            "supported_reasoning_levels": ["provider-private", "low", "max"],
            "default_reasoning_level": "high",
            "defaultReasoningEffort": "max"
        })];
        let routed = [json!({"slug": "invalid-default"})];
        let catalog = json!({
            "ccSwitchModelProvider": "custom",
            "models": merge_codex_models(&official, &routed)
        });
        let cache = projected_codex_models_cache_entries(&catalog, &official, &HashSet::new())
            .expect("cache models");
        for row in [&catalog["models"][0], &cache[0]] {
            for field in &CODEX_PICKER_DEFAULT_REASONING_FIELDS[..3] {
                assert_eq!(row[*field].as_str(), Some("low"), "default field {field}");
            }
        }

        for raw_catalog in [catalog, json!({"models": official})] {
            let mut config = DocumentMut::new();
            config["models"] = codex_provider_models_toml_array(
                &[review_codex_catalog_spec("invalid-default")],
                Some(&raw_catalog),
            );
            let config: toml::Value = toml::from_str(&config.to_string()).expect("inline config");
            for field in &CODEX_PICKER_DEFAULT_REASONING_FIELDS[..3] {
                assert_eq!(
                    config["models"][0][*field].as_str(),
                    Some("low"),
                    "inline field {field}"
                );
            }
        }
    }

    #[test]
    fn merge_codex_models_preserves_official_reasoning_summary_format_aliases() {
        let official_models = json!([{
            "slug": "deepseek-flash",
            "reasoning_summary_format": "experimental"
        }]);
        let routed_models = json!([{
            "model": "deepseek-flash",
            "reasoningSummaryFormat": "concise"
        }]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let model = merged.first().expect("merged model");

        assert_eq!(
            model.get("reasoning_summary_format"),
            Some(&json!("experimental"))
        );
        assert_eq!(
            model.get("reasoningSummaryFormat"),
            Some(&json!("experimental")),
            "official snake_case metadata must project to the renderer alias"
        );
    }

    #[test]
    #[serial]
    fn canonical_reasoning_survives_catalog_and_cache_official_merges() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "provider-declared-model",
            "display_name": "Provider Declared Model",
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                {"effort": "low"},
                {"effort": "medium"},
                {"effort": "high"},
                {"effort": "xhigh"},
                {"effort": "max"},
                {"effort": "ultra"}
            ],
            "use_responses_lite": true,
            "tool_mode": "direct",
            "apply_patch_tool_type": "freeform"
        }]));
        let _cli = TestCodexCliPathGuard::new(None);
        let config = with_legacy_desktop_declaration(
            r#"model_provider = "custom"

[model_providers.custom]
base_url = "https://provider.example/v1"
"#,
        );
        for (mut reasoning, expected_efforts, expected_default) in [
            (
                json!({
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["high"],
                    "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"},
                    "source": "user"
                }),
                vec!["high"],
                None,
            ),
            (
                json!({
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_unsupported",
                    "controlKind": "none",
                    "supportedEfforts": [],
                    "disableAllowed": false,
                    "upstream": {"format": "none", "parameter": ""},
                    "source": "user"
                }),
                Vec::new(),
                None,
            ),
            (
                json!({
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "high", "max"],
                    "defaultEffort": "high",
                    "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"},
                    "source": "detection"
                }),
                vec!["low", "high", "max"],
                Some("high"),
            ),
        ] {
            if reasoning["source"] == "detection" {
                // Automatic metadata must belong to this test's current endpoint
                // and wire model; explicit user fixtures remain unscoped.
                reasoning["evidenceScope"] = serde_json::to_value(
                    crate::reasoning_capabilities::reasoning_evidence_scope(
                        "https://provider.example/v1",
                        "provider-declared-model",
                    )
                    .expect("fixture has a safe current transport and wire model"),
                )
                .expect("serialize fixture reasoning scope");
            }
            let settings = json!({
                "modelCatalog": {"models": [{
                    "model": "provider-declared-model",
                    "reasoning": reasoning,
                    "codexUltra": {"enabled": false}
                }]}
            });
            for _ in 0..2 {
                let prepared =
                    prepare_codex_config_text_with_model_catalog_without_provider_context(
                        &settings,
                        &config,
                        CodexCatalogToolProfile::ProxyChat,
                    )
                    .expect("publish provider reasoning without restoring stale official efforts");
                let inline: toml::Value = toml::from_str(&prepared).expect("prepared config");
                let inline =
                    serde_json::to_value(&inline["model_providers"]["custom"]["models"][0])
                        .expect("inline projection");
                let catalog: Value =
                    read_json_file(&get_codex_model_catalog_path()).expect("catalog projection");
                let cache: Value =
                    read_json_file(&get_codex_models_cache_path()).expect("cache projection");
                for model in [&catalog["models"][0], &cache["models"][0], &inline] {
                    for field in ["supported_reasoning_levels", "supportedReasoningEfforts"] {
                        let efforts = model
                            .get(field)
                            .and_then(Value::as_array)
                            .map(|levels| {
                                levels
                                    .iter()
                                    .filter_map(codex_reasoning_effort_name)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        assert_eq!(
                            efforts, expected_efforts,
                            "{field} must follow the canonical capability, not the official snapshot"
                        );
                    }
                    for field in ["default_reasoning_level", "defaultReasoningEffort"] {
                        assert_eq!(
                            model.get(field).and_then(Value::as_str),
                            expected_default,
                            "absent canonical defaults must not be restored from official metadata"
                        );
                    }
                    if model.get("default_reasoning_effort").is_some() {
                        assert_eq!(
                            model
                                .get("default_reasoning_effort")
                                .and_then(Value::as_str),
                            expected_default
                        );
                    }
                }
                for model in [&catalog["models"][0], &cache["models"][0]] {
                    assert_eq!(model["use_responses_lite"], true);
                    assert_eq!(model["tool_mode"], "direct");
                    assert_eq!(model["apply_patch_tool_type"], "freeform");
                }
            }
        }
    }

    #[test]
    fn vendor_catalog_reasoning_follows_canonical_override() {
        let vendor = json!({
            "slug": "vendor-model",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "max"}],
            "base_instructions": "Vendor instructions",
            "apply_patch_tool_type": "freeform"
        });
        let mut spec = review_codex_catalog_spec("vendor-model");
        spec.reasoning = Some(
            serde_json::from_value(json!({
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "graded",
                "supportedEfforts": ["high"],
                "defaultEffort": "high",
                "disableAllowed": false,
                "upstream": {
                    "format": "string",
                    "parameter": "reasoning_effort",
                    "effortMap": {"high": "high"}
                },
                "source": "user"
            }))
            .expect("canonical provider override"),
        );

        let projected = codex_vendor_catalog_model_entry(&[vendor], &spec, 0);

        assert_eq!(projected["default_reasoning_level"], "high");
        assert_eq!(projected["defaultReasoningEffort"], "high");
        assert_eq!(
            projected["supported_reasoning_levels"]
                .as_array()
                .expect("canonical vendor reasoning")
                .iter()
                .filter_map(codex_reasoning_effort_name)
                .collect::<Vec<_>>(),
            vec!["high"]
        );
        assert_eq!(projected["base_instructions"], "Vendor instructions");
        assert_eq!(projected["apply_patch_tool_type"], "freeform");
    }

    #[test]
    fn official_models_use_bundled_catalog_when_backup_is_empty() {
        let owned_cache = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": []
        });
        let empty_backup = json!({ "models": [] });
        let bundled = json!([{
            "slug": "gpt-5.6-terra",
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                { "effort": "low" },
                { "effort": "medium" },
                { "effort": "high" },
                { "effort": "xhigh" },
                { "effort": "max" }
            ],
            "additional_speed_tiers": ["fast"],
            "service_tiers": [{ "id": "priority", "name": "Fast" }]
        }]);

        let models = official_models_with_bundled_fallback(
            Some(&owned_cache),
            Some(&empty_backup),
            None,
            None,
            bundled.as_array().map(Vec::as_slice),
        )
        .expect("bundled official models must be used when the local backup is empty");
        assert_eq!(
            models[0].get("slug").and_then(Value::as_str),
            Some("gpt-5.6-terra")
        );
        assert_eq!(
            models[0].get("service_tiers"),
            Some(&json!([{ "id": "priority", "name": "Fast" }]))
        );
        assert!(
            codex_catalog_has_instruction_source(&models[0]),
            "legacy official rows must be parser-valid before reuse"
        );
    }

    #[test]
    fn official_models_backfill_instruction_source_for_legacy_cache_rows() {
        let legacy_cache = json!({
            "models": [
                {"slug": "gpt-6-astra", "default_reasoning_level": "low"}
            ]
        });

        let models =
            official_models_with_bundled_fallback(Some(&legacy_cache), None, None, None, None)
                .expect("legacy official cache should remain usable");

        assert_eq!(
            models[0].get("slug").and_then(Value::as_str),
            Some("gpt-6-astra")
        );
        assert!(
            codex_catalog_has_instruction_source(&models[0]),
            "legacy cache rows must gain a compatible instruction source"
        );
        assert!(
            models[0]
                .get("base_instructions")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty()),
            "the static instruction template should be used as the fallback"
        );
    }

    #[test]
    fn official_models_never_reuse_cc_switch_owned_cache_without_backup() {
        let owned_cache = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [
                {"slug": "qwen3.8", "provider": "qwen"},
                {"slug": "deepseek-v4-pro", "provider": "deepseek"}
            ]
        });
        let packaged = json!([{"slug": "gpt-6-astra"}]);

        let models = official_models_with_bundled_fallback(
            Some(&owned_cache),
            None,
            packaged.as_array().map(Vec::as_slice),
            None,
            None,
        )
        .expect("packaged official baseline");
        let ids = models
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["gpt-6-astra"]);
    }

    #[test]
    fn official_models_reject_cc_switch_owned_backup_from_older_releases() {
        let owned_cache = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [{"slug": "qwen3.8"}]
        });
        let poisoned_backup = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [{"slug": "deepseek-v4-pro"}]
        });
        let packaged = json!([{"slug": "gpt-6-astra"}]);

        let models = official_models_with_bundled_fallback(
            Some(&owned_cache),
            Some(&poisoned_backup),
            packaged.as_array().map(Vec::as_slice),
            None,
            None,
        )
        .expect("packaged official baseline");
        let ids = models
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["gpt-6-astra"]);
    }

    #[test]
    fn official_models_overlay_bundled_catalog_over_stale_backup() {
        let owned_cache = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [{"slug": "gpt-5.4", "service_tiers": []}]
        });
        let backup = json!({
            "models": [{"slug": "gpt-5.4", "service_tiers": [{ "id": "priority" }]}]
        });
        let bundled = json!([
            {"slug": "gpt-5.4", "service_tiers": [{ "id": "new_tier" }]},
            {"slug": "gpt-5.6-terra", "service_tiers": [{ "id": "priority" }]}
        ]);

        let models = official_models_with_bundled_fallback(
            Some(&owned_cache),
            Some(&backup),
            None,
            None,
            bundled.as_array().map(Vec::as_slice),
        )
        .expect("bundled models must overlay a stale backup");
        let ids = models
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["gpt-5.4", "gpt-5.6-terra"]);
        assert_eq!(
            models[0].get("service_tiers"),
            Some(&json!([{ "id": "new_tier" }])),
            "the current bundled official entry must override the stale backup field"
        );
    }

    #[test]
    fn refreshed_public_catalog_replaces_stale_same_slug_reasoning_metadata() {
        let stale_backup = json!({
            "models": [{
                "slug": "gpt-6-sol",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "xhigh"}]
            }]
        });
        let public = json!([
            {
                "slug": "gpt-6-sol",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"}]
            },
            {
                "slug": "gpt-6-luna",
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "high"}, {"effort": "xhigh"}, {"effort": "max"}]
            }
        ]);

        let models = official_models_with_bundled_fallback(
            Some(&json!({"etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG, "models": []})),
            Some(&stale_backup),
            None,
            public.as_array().map(Vec::as_slice),
            None,
        )
        .expect("refreshed public catalog");
        let efforts = |slug: &str| {
            models
                .iter()
                .find(|model| codex_model_stable_id(model).as_deref() == Some(slug))
                .expect("official model")["supported_reasoning_levels"]
                .as_array()
                .expect("levels")
                .iter()
                .filter_map(|level| level["effort"].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            efforts("gpt-6-sol"),
            vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(
            efforts("gpt-6-luna"),
            vec!["low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn public_catalog_overlay_preserves_local_picker_metadata_when_the_official_entry_omits_it() {
        let local = json!({
            "slug": "gpt-5.5",
            "model_specialty": "coding",
            "supported_reasoning_levels": [{"effort": "low"}]
        });
        let public = json!({
            "slug": "gpt-5.5",
            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]
        });

        let merged = merge_public_official_model_metadata(&local, &public);
        assert_eq!(merged["model_specialty"], "coding");
        assert_eq!(
            merged["supported_reasoning_levels"]
                .as_array()
                .expect("public capability")
                .len(),
            2,
            "an explicitly supplied official capability wins over a stale local value"
        );

        let explicitly_updated = json!({
            "slug": "gpt-5.5",
            "model_specialty": "general"
        });
        assert_eq!(
            merge_public_official_model_metadata(&local, &explicitly_updated)["model_specialty"],
            "general",
            "an explicitly supplied official picker field wins over a stale local value"
        );
        assert_eq!(
            merge_public_official_model_metadata(
                &local,
                &json!({"slug": "gpt-5.5", "model_specialty": null})
            )["model_specialty"],
            "coding",
            "the official optional null marker is not a destructive metadata claim"
        );
    }

    #[test]
    fn packaged_official_catalog_keeps_astra_available_without_new_codex_cli() {
        let models = load_codex_packaged_official_models()
            .expect("CCSM must ship an official fallback catalog");
        let astra = models
            .iter()
            .find(|model| codex_model_stable_id(model).as_deref() == Some("gpt-6-astra"))
            .expect("packaged official catalog must include Astra");
        let efforts = astra["supported_reasoning_levels"]
            .as_array()
            .expect("Astra reasoning levels")
            .iter()
            .filter_map(|level| level.get("effort").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert_eq!(
            efforts,
            vec!["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(
            astra.get("default_reasoning_level").and_then(Value::as_str),
            Some("low")
        );
    }

    #[test]
    fn packaged_official_catalog_never_overwrites_a_newer_cached_model() {
        let cache = json!({
            "models": [{
                "slug": "gpt-6-astra",
                "default_reasoning_level": "high",
                "source_marker": "newer-cache"
            }]
        });
        let packaged = json!([{
            "slug": "gpt-6-astra",
            "default_reasoning_level": "low",
            "source_marker": "packaged-fallback"
        }]);

        let models = official_models_with_bundled_fallback(
            Some(&cache),
            None,
            packaged.as_array().map(Vec::as_slice),
            None,
            None,
        )
        .expect("merged official models");

        assert_eq!(
            models[0].get("source_marker").and_then(Value::as_str),
            Some("newer-cache")
        );
    }

    #[test]
    fn public_official_catalog_adds_future_ids_without_overriding_local_bundled_metadata() {
        let public = json!([
            {"slug": "aurora-code", "source_marker": "public"},
            {"slug": "gpt-6-astra", "source_marker": "public"}
        ]);
        let bundled = json!([
            {"slug": "gpt-6-astra", "source_marker": "bundled"}
        ]);

        let models = official_models_with_bundled_fallback(
            None,
            None,
            None,
            public.as_array().map(Vec::as_slice),
            bundled.as_array().map(Vec::as_slice),
        )
        .expect("merged official models");
        let ids = models
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["aurora-code", "gpt-6-astra"]);
        assert_eq!(
            models[1].get("source_marker").and_then(Value::as_str),
            Some("bundled")
        );
    }

    #[test]
    /// `prefer_websockets` 仅表示传输偏好，HTTP 回退可用时不能隐藏路由模型。
    fn merge_codex_models_keeps_websocket_preferred_models_for_http_fallback() {
        let official_models = json!([
            { "slug": "gpt-5.6-luna", "prefer_websockets": true },
            { "slug": "gpt-5.6-terra", "prefer_websockets": false }
        ]);
        let routed_models = json!([
            { "model": "gpt-5.6-luna" },
            { "model": "gpt-5.6-terra" }
        ]);

        let merged = merge_codex_models(
            official_models.as_array().expect("official models"),
            routed_models.as_array().expect("routed models"),
        );
        let ids = merged
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();

        assert_eq!(ids, vec!["gpt-5.6-luna", "gpt-5.6-terra"]);
    }

    #[test]
    #[serial]
    fn all_excluded_provider_catalog_publishes_empty_picker_models() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let official_models = json!([{
            "slug": "official-only",
            "base_instructions": "Native official instructions"
        }]);
        seed_codex_models_cache(official_models.clone());
        let settings = json!({
            "modelCatalog": {"models": [{"model": "hidden", "enabled": false}]}
        });
        let config = with_legacy_desktop_declaration(
            r#"model_provider = "custom"
[model_providers.custom]
base_url = "https://example.org/v1"
models = [{ model = "stale-model" }]
"#,
        );

        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            &config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("publish explicitly empty included list");
        let document: toml::Value = toml::from_str(&prepared).expect("prepared config");
        assert!(
            document.get("model_catalog_json").is_none(),
            "recent Codex rejects a native pointer to an empty catalog"
        );
        assert!(
            codex_empty_catalog_revision_from_config(&prepared).is_some(),
            "empty catalog projection must retain its CCSwitch revision marker"
        );
        assert_eq!(
            document["model_providers"]["custom"]["models"].as_array(),
            Some(&Vec::new())
        );
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
        let cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
        assert_eq!(catalog["models"], json!([]));
        assert_eq!(cache["models"], json!([]));
        assert!(codex_models_cache_is_cc_switch_owned(&cache));
        let backup: Value = read_json_file(&get_codex_models_cache_backup_path()).unwrap();
        assert_eq!(backup["models"], official_models);
    }

    #[test]
    #[serial]
    fn explicit_empty_catalog_keeps_managed_picker_ownership_without_router_fingerprint() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let official_models = json!([{
            "slug": "official-only",
            "base_instructions": "Native official instructions"
        }]);
        seed_codex_models_cache(official_models.clone());
        let config = with_legacy_desktop_declaration(
            "model_provider = \"custom\"\n\
             [model_providers.custom]\nbase_url = \"https://example.org/v1\"\n",
        );
        let previous = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &json!({
                "modelCatalog": {"models": [{"model": "previous"}]},
                "codexRoutingProjection": {"dependencyFingerprint": "previous-dependencies"}
            }),
            &config,
            CodexCatalogToolProfile::NativeResponses,
        )
        .expect("publish previous inventory");

        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &json!({
                "modelCatalog": {"models": []},
                "model_catalog": {"models": [{"model": "stale-legacy"}]}
            }),
            &previous,
            CodexCatalogToolProfile::NativeResponses,
        )
        .expect("publish authoritative empty inventory");
        let document: toml::Value = toml::from_str(&prepared).expect("prepared config");
        assert!(
            document.get("model_catalog_json").is_none(),
            "empty canonical catalogs must omit the CCSwitch-owned native pointer"
        );
        assert!(codex_empty_catalog_revision_from_config(&prepared).is_some());
        assert_eq!(
            document["model_providers"]["custom"]["models"].as_array(),
            Some(&Vec::new())
        );
        for path in [
            get_codex_model_catalog_path(),
            get_codex_models_cache_path(),
        ] {
            let output: Value = read_json_file(&path).expect("managed picker projection");
            assert_eq!(output["models"], json!([]));
            assert_eq!(output["ccSwitchModelProvider"], "custom");
        }
        let cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
        assert!(codex_models_cache_is_cc_switch_owned(&cache));
        assert!(cache.get("ccSwitchRoutingDependencyFingerprint").is_none());
        let backup: Value = read_json_file(&get_codex_models_cache_backup_path()).unwrap();
        assert_eq!(backup["models"], official_models);
    }

    #[test]
    #[serial]
    fn empty_catalog_preserves_user_owned_external_pointer_and_marks_revision() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let config = with_legacy_desktop_declaration(
            "model_provider = \"custom\"\nmodel_catalog_json = \"user-catalog.json\"\n[model_providers.custom]\nbase_url = \"https://example.org/v1\"\n",
        );
        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &json!({"modelCatalog": {"models": []}}),
            &config,
            CodexCatalogToolProfile::NativeResponses,
        )
        .expect("prepare empty catalog with external pointer");
        let document: toml::Value = toml::from_str(&prepared).expect("parse prepared config");
        assert_eq!(
            document
                .get("model_catalog_json")
                .and_then(|value| value.as_str()),
            Some("user-catalog.json"),
            "user-owned catalog pointers must not be overwritten"
        );
        assert!(codex_empty_catalog_revision_from_config(&prepared).is_some());
    }

    #[test]
    #[serial]
    /// custom MultiRouter 应同步 models_cache，让运行中的 Codex 菜单能看到 Qwen/DeepSeek。
    fn model_catalog_syncs_codex_models_cache_for_custom_provider_picker() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "priority": 1,
            "display_name": "GPT-5.5",
            "model_messages": { "instructions_template": "template" },
            "context_window": 128000,
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [
                { "effort": "low", "description": "Fast" },
                { "effort": "medium", "description": "Balanced" },
                { "effort": "high", "description": "Deep" },
                { "effort": "xhigh", "description": "Extra deep" }
            ],
            "additional_speed_tiers": ["fast"],
            "service_tiers": [{
                "id": "priority",
                "name": "Fast",
                "description": "1.5x speed, increased usage"
            }],
            "supports_personality": true,
            "model_specialty": "coding"
        }]));
        let settings = json!({
            "modelCatalog": {
                "spawnAgentModels": ["qwen3.6", "deepseek-v4-flash", "gpt-5.5"],
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "qwen3.6", "displayName": "Qwen 3.6" },
                    { "model": "deepseek-v4-flash", "displayName": "DeepSeek V4 Flash" }
                ]
            },
            "codexRouting": {
                "enabled": true,
                "routes": [
                    { "id": "qwen", "enabled": true, "match": { "models": ["qwen3.6"] } },
                    { "id": "deepseek", "enabled": true, "match": { "models": ["deepseek-v4-flash"] } }
                ]
            }
        });
        let config = with_legacy_desktop_declaration(
            r#"model_provider = "custom"
model_context_window = 128000
model_auto_compact_token_limit = 96000

[model_providers.custom]
base_url = "http://127.0.0.1:15721/v1"
"#,
        );

        let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            &config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare config");
        assert!(prepared.contains("model_catalog_json"));
        let prepared_toml: toml::Value = toml::from_str(&prepared).expect("parse prepared config");
        assert!(
            prepared_toml.get("model_context_window").is_none(),
            "MultiRouter must expose each catalog model window instead of one global override"
        );
        assert!(
            prepared_toml
                .get("model_auto_compact_token_limit")
                .is_none(),
            "a fixed compact limit would mask the selected model's own budget"
        );
        let provider_models = prepared_toml
            .get("model_providers")
            .and_then(|providers| providers.get("custom"))
            .and_then(|provider| provider.get("models"))
            .and_then(|models| models.as_array())
            .expect("custom provider should expose inline models for Codex Desktop");
        let provider_model_ids: Vec<_> = provider_models
            .iter()
            .filter_map(|model| model.get("model").and_then(|value| value.as_str()))
            .collect();
        assert!(
            provider_model_ids.contains(&"qwen3.6"),
            "inline provider models must include Qwen so the Desktop menu is not just 自定义"
        );
        assert!(
            provider_model_ids.contains(&"deepseek-v4-flash"),
            "inline provider models must include DeepSeek so the Desktop menu can enumerate it"
        );
        let inline_official_model = provider_models
            .iter()
            .find(|model| model.get("model").and_then(|value| value.as_str()) == Some("gpt-5.5"))
            .expect("inline provider models should include the routed official model");
        assert_eq!(
            inline_official_model
                .get("supported_reasoning_levels")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(4),
            "inline official models must retain the same reasoning choices as the merged catalog"
        );
        assert_eq!(
            inline_official_model
                .get("additional_speed_tiers")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(1),
            "inline official models must retain speed tiers when Desktop reloads provider models"
        );
        assert_eq!(
            inline_official_model
                .get("service_tiers")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(1),
            "inline official models must retain service tiers together with reasoning levels"
        );
        assert_eq!(
            inline_official_model
                .get("supportsPersonality")
                .and_then(toml::Value::as_bool),
            Some(true),
            "inline official models must retain personality support"
        );
        assert_eq!(
            inline_official_model
                .get("modelSpecialty")
                .and_then(toml::Value::as_str),
            Some("coding"),
            "inline official models must retain picker specialty"
        );
        let inline_qwen_model = provider_models
            .iter()
            .find(|model| model.get("model").and_then(|value| value.as_str()) == Some("qwen3.6"))
            .expect("inline provider models should include Qwen");
        assert_eq!(
            inline_qwen_model
                .get("service_tiers")
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0),
            "third-party models must not inherit OpenAI service tiers from the template"
        );

        let inline_qwen_modalities = inline_qwen_model
            .get("input_modalities")
            .expect("inline provider models must retain explicit input modalities");
        assert_eq!(
            inline_qwen_model.get("inputModalities"),
            Some(inline_qwen_modalities),
            "inline snake/camel modality aliases must stay equivalent"
        );
        assert_eq!(
            inline_qwen_model
                .get("multi_agent_version")
                .and_then(toml::Value::as_str),
            Some("v2"),
            "inline models must retain the active Sub-Agent transport version"
        );
        assert_eq!(
            inline_qwen_model.get("multiAgentVersion"),
            inline_qwen_model.get("multi_agent_version"),
            "inline snake/camel multi-agent aliases must stay equivalent"
        );

        let cache: Value = read_json_file(&get_codex_models_cache_path()).expect("read cache");
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).expect("read catalog");
        let inline_official_efforts = inline_official_model["supported_reasoning_levels"]
            .as_array()
            .expect("inline reasoning levels")
            .iter()
            .filter_map(|level| level["effort"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            inline_official_efforts,
            vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            inline_official_model["default_reasoning_level"].as_str(),
            Some("medium")
        );
        for projection in [&catalog, &cache] {
            let official_model = projection["models"]
                .as_array()
                .expect("projected models")
                .iter()
                .find(|model| model["slug"].as_str() == Some("gpt-5.5"))
                .expect("projected official model");
            let efforts = official_model["supported_reasoning_levels"]
                .as_array()
                .expect("projected reasoning levels")
                .iter()
                .filter_map(|level| level["effort"].as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                efforts, inline_official_efforts,
                "catalog, cache, and inline models must preserve identical official effort choices"
            );
            assert_eq!(
                official_model["default_reasoning_level"].as_str(),
                inline_official_model["default_reasoning_level"].as_str(),
                "catalog, cache, and inline models must preserve the official default effort"
            );
        }
        let slugs = cache
            .get("models")
            .and_then(|models| models.as_array())
            .expect("models array")
            .iter()
            .filter_map(|model| model.get("slug").and_then(|slug| slug.as_str()))
            .collect::<Vec<_>>();
        let model_fields = cache
            .get("models")
            .and_then(|models| models.as_array())
            .expect("models array")
            .iter()
            .filter_map(|model| model.get("model").and_then(|model| model.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            cache.get("etag").and_then(|etag| etag.as_str()),
            Some(CC_SWITCH_CODEX_MODELS_CACHE_ETAG)
        );
        assert_eq!(
            cache
                .get("client_version")
                .and_then(|version| version.as_str()),
            Some("0.140.0")
        );
        assert!(slugs.contains(&"qwen3.6"));
        assert!(slugs.contains(&"deepseek-v4-flash"));
        assert!(model_fields.contains(&"qwen3.6"));
        assert!(model_fields.contains(&"deepseek-v4-flash"));
        assert_eq!(
            &slugs[..3],
            ["qwen3.6", "deepseek-v4-flash", "gpt-5.5"],
            "cache order must follow the configured spawn_agent promotion order"
        );
        let priorities = cache["models"]
            .as_array()
            .expect("models array")
            .iter()
            .take(3)
            .filter_map(|model| model.get("priority").and_then(Value::as_u64))
            .collect::<Vec<_>>();
        assert_eq!(
            priorities,
            vec![1000, 1001, 1002],
            "official same-slug priority must not jump ahead of routed Qwen/DeepSeek"
        );
    }

    #[test]
    #[serial]
    fn model_cache_sync_applies_selected_subagent_transport_over_official_metadata() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.6-luna",
            "display_name": "GPT-5.6 Luna",
            "context_window": 256000,
            "multi_agent_version": "v1"
        }]));
        let settings = json!({
            "modelCatalog": {
                "models": [{ "model": "gpt-5.6-luna", "displayName": "GPT-5.6 Luna" }]
            },
            "codexRouting": {
                "enabled": true,
                "subagentVersion": "v2",
                "routes": [{
                    "id": "official",
                    "match": { "models": ["gpt-5.6-luna"] },
                    "upstream": { "auth": { "source": "managed_codex_oauth" } }
                }]
            }
        });
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
"#;

        prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare V2 catalog and cache");

        let cache: Value = read_json_file(&get_codex_models_cache_path()).expect("read cache");
        let model = cache["models"]
            .as_array()
            .and_then(|models| models.first())
            .expect("cached model");
        assert_eq!(model["multi_agent_version"], "v2");
        assert_eq!(model["multiAgentVersion"], "v2");
    }

    #[test]
    #[serial]
    /// 重复同步只从接管前备份恢复同 slug 元数据，不能恢复未路由的官方独有模型。
    fn repeated_model_catalog_sync_keeps_same_slug_metadata_from_backup() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([
            {
                "slug": "gpt-5.5",
                "display_name": "GPT-5.5",
                "model_messages": { "instructions_template": "template" },
                "native_capability": { "personality": "default" },
                "context_window": 128000
            },
            {
                "slug": "gpt-5.6-sol",
                "display_name": "GPT-5.6 Sol",
                "native_capability": { "personality": "sol" },
                "context_window": 256000
            }
        ]));
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "qwen3.6", "displayName": "Qwen 3.6" }
                ]
            }
        });
        let config = r#"model_provider = "custom"

[model_providers.custom]
base_url = "http://127.0.0.1:15721/v1"
"#;

        prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("first cache sync");

        // 模拟当前接管缓存和 catalog 丢失部分官方扩展字段；原始备份仍完整。
        let cache_path = get_codex_models_cache_path();
        let mut owned_cache: Value = read_json_file(&cache_path).expect("read owned cache");
        owned_cache
            .get_mut("models")
            .and_then(Value::as_array_mut)
            .expect("owned models")
            .retain(|model| codex_model_stable_id(model).as_deref() != Some("gpt-5.6-sol"));
        write_json_file(&cache_path, &owned_cache).expect("simulate stale owned cache");

        let mut catalog: Value =
            read_json_file(&get_codex_model_catalog_path()).expect("read catalog");
        if let Some(routed_model) = catalog
            .get_mut("models")
            .and_then(Value::as_array_mut)
            .and_then(|models| {
                models
                    .iter_mut()
                    .find(|model| codex_model_stable_id(model).as_deref() == Some("gpt-5.5"))
            })
            .and_then(Value::as_object_mut)
        {
            routed_model.remove("native_capability");
        }
        sync_codex_models_cache_with_cc_switch_catalog(&catalog).expect("repeat cache sync");

        let resynced_cache: Value = read_json_file(&cache_path).expect("read resynced cache");
        let resynced_models = resynced_cache
            .get("models")
            .and_then(Value::as_array)
            .expect("resynced models");
        let routed_model = resynced_models
            .iter()
            .find(|model| codex_model_stable_id(model).as_deref() == Some("gpt-5.5"))
            .expect("routed GPT-5.5 model");
        assert_eq!(
            routed_model.get("native_capability"),
            Some(&json!({ "personality": "default" })),
            "same-slug official metadata should survive repeated synchronization"
        );
        assert!(
            !resynced_models
                .iter()
                .any(|model| codex_model_stable_id(model).as_deref() == Some("gpt-5.6-sol")),
            "official-only models must not cross the routed catalog boundary"
        );
    }

    #[test]
    #[serial]
    /// 退出 MultiRouter 后只恢复 CC Switch 接管过的缓存，避免污染 official backup。
    fn removing_model_catalog_restores_previous_codex_models_cache() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-5.5",
            "display_name": "GPT-5.5",
            "model_messages": { "instructions_template": "template" },
            "context_window": 128000
        }]));
        let original_cache =
            fs::read(get_codex_models_cache_path()).expect("read original official cache");
        let settings = json!({
            "modelCatalog": {
                "models": [
                    { "model": "gpt-5.5", "displayName": "GPT-5.5" },
                    { "model": "qwen3.6", "displayName": "Qwen 3.6" }
                ]
            }
        });
        let config = r#"model_provider = "custom"

[model_providers.custom]
base_url = "http://127.0.0.1:15721/v1"
"#;
        prepare_codex_config_text_with_model_catalog_without_provider_context(
            &settings,
            config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .expect("prepare config");

        let official_config = r#"model_provider = "openai"
model_catalog_json = "cc-switch-model-catalog.json"
"#;
        let restored = prepare_codex_config_text_with_model_catalog_without_provider_context(
            &json!({}),
            official_config,
            CodexCatalogToolProfile::ProxyChat,
        )
        .unwrap();
        assert!(!restored.contains("model_catalog_json"));

        let cache: Value =
            read_json_file(&get_codex_models_cache_path()).expect("read restored cache");
        assert_eq!(
            cache.get("etag").and_then(|etag| etag.as_str()),
            Some("official-cache")
        );
        let slugs = cache
            .get("models")
            .and_then(|models| models.as_array())
            .expect("models array")
            .iter()
            .filter_map(|model| model.get("slug").and_then(|slug| slug.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(slugs, vec!["gpt-5.5"]);
        assert_eq!(
            fs::read(get_codex_models_cache_path()).expect("read restored cache bytes"),
            original_cache,
            "valid official caches must be restored without rewriting"
        );
    }

    #[test]
    #[serial]
    fn legacy_cache_takeover_and_immediate_release_preserve_compatible_official_backup() {
        let _home = TestHomeGuard::new();
        seed_codex_models_cache(json!([{
            "slug": "gpt-6-astra",
            "display_name": "Custom official display",
            "native_metadata": {"preserve": true},
            "supported_reasoning_levels": [{"effort": "max", "description": "Native max"}]
        }]));

        sync_codex_models_cache_with_cc_switch_catalog(&json!({
            "models": [{"model": "managed-model"}]
        }))
        .expect("take over legacy cache");

        let backup: Value =
            read_json_file(&get_codex_models_cache_backup_path()).expect("read first backup");
        assert!(
            codex_catalog_has_instruction_source(&backup["models"][0]),
            "the first backup must already be safe to restore"
        );

        restore_codex_models_cache_if_cc_switch_owned().expect("release without a second sync");
        let restored: Value =
            read_json_file(&get_codex_models_cache_path()).expect("read restored legacy cache");
        assert!(codex_catalog_has_instruction_source(&restored["models"][0]));
        assert_eq!(restored["etag"], json!("official-cache"));
        assert_eq!(restored["models"][0]["slug"], json!("gpt-6-astra"));
        assert_eq!(
            restored["models"][0]["display_name"],
            json!("Custom official display")
        );
        assert_eq!(
            restored["models"][0]["native_metadata"],
            json!({"preserve": true})
        );
        assert_eq!(
            restored["models"][0]["supported_reasoning_levels"],
            json!([{"effort": "max", "description": "Native max"}])
        );
        assert!(!get_codex_models_cache_backup_path().exists());
    }

    #[test]
    #[serial]
    fn releasing_catalog_repairs_legacy_backup_without_a_prior_sync() {
        let _home = TestHomeGuard::new();
        write_json_file(
            &get_codex_models_cache_path(),
            &json!({
                "client_version": "0.153.0",
                "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
                "models": [{"slug": "managed-model"}]
            }),
        )
        .expect("write owned cache");
        write_json_file(
            &get_codex_models_cache_backup_path(),
            &json!({
                "client_version": "0.150.1",
                "etag": "official-cache",
                "native_top_level": true,
                "models": [{"slug": "gpt-6-astra", "default_reasoning_level": "low"}]
            }),
        )
        .expect("write legacy official backup");

        restore_codex_models_cache_if_cc_switch_owned().expect("restore old backup directly");

        let restored: Value =
            read_json_file(&get_codex_models_cache_path()).expect("read repaired official cache");
        assert!(
            codex_catalog_has_instruction_source(&restored["models"][0]),
            "release must not recreate the old model parser failure"
        );
        assert_eq!(restored["client_version"], json!("0.150.1"));
        assert_eq!(restored["etag"], json!("official-cache"));
        assert_eq!(restored["native_top_level"], json!(true));
        assert_eq!(
            restored["models"][0]["default_reasoning_level"],
            json!("low")
        );
        assert!(!get_codex_models_cache_backup_path().exists());
    }

    #[test]
    #[serial]
    fn cache_sync_rebuilds_cc_switch_owned_backup_from_trusted_official_sources() {
        let _home = TestHomeGuard::new();
        let owned = json!({
            "client_version": "0.153.0",
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [{"slug": "qwen3.8"}]
        });
        write_json_file(&get_codex_models_cache_path(), &owned).expect("write owned cache");
        write_json_file(&get_codex_models_cache_backup_path(), &owned)
            .expect("write poisoned backup");

        sync_codex_models_cache_with_cc_switch_catalog(&json!({
            "models": [{"model": "gpt-6-astra"}]
        }))
        .expect("sync cache");

        let backup: Value =
            read_json_file(&get_codex_models_cache_backup_path()).expect("read rebuilt backup");
        assert_ne!(
            backup.get("etag").and_then(Value::as_str),
            Some(CC_SWITCH_CODEX_MODELS_CACHE_ETAG)
        );
        let ids = backup["models"]
            .as_array()
            .expect("backup models")
            .iter()
            .filter_map(codex_model_stable_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["gpt-6-astra"]);
    }

    #[test]
    #[serial]
    fn removing_model_catalog_discards_cc_switch_owned_backup_from_older_releases() {
        let _home = TestHomeGuard::new();
        let owned = json!({
            "client_version": "0.153.0",
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "models": [{"slug": "qwen3.8"}]
        });
        write_json_file(&get_codex_models_cache_path(), &owned).expect("write owned cache");
        write_json_file(&get_codex_models_cache_backup_path(), &owned)
            .expect("write poisoned backup");

        restore_codex_models_cache_if_cc_switch_owned().expect("restore cache");

        assert!(!get_codex_models_cache_path().exists());
        assert!(!get_codex_models_cache_backup_path().exists());
    }

    #[test]
    fn subagent_v2_hydration_does_not_persist_catalog_modalities_and_preserves_explicit_overrides()
    {
        let settings = json!({
            "modelCatalog": { "models": [
                {
                    "model": "deepseek-v4-flash",
                    "inputModalities": ["text"],
                    "textOnly": true,
                    "supportsImage": false
                },
                {
                    "model": "gpt-vision",
                    "inputModalities": ["text", "image"],
                    "supportsImage": true
                }
            ] }
        });
        let raw = json!({
            "schemaVersion": 1,
            "profiles": {
                "deepseek-v4-flash": {
                    "model": "deepseek-v4-flash",
                    "enabled": true,
                    "questionnaire": {}
                },
                "gpt-vision": {
                    "model": "gpt-vision",
                    "enabled": true,
                    "questionnaire": {}
                },
                "manual": {
                    "model": "gpt-vision",
                    "enabled": true,
                    "inputModalities": ["text"],
                    "questionnaire": {}
                }
            }
        });

        let hydrated = hydrate_codex_subagent_v2_input_modalities(&settings, &raw);

        assert!(hydrated["profiles"]["deepseek-v4-flash"]
            .get("inputModalities")
            .is_none());
        assert!(hydrated["profiles"]["gpt-vision"]
            .get("inputModalities")
            .is_none());
        assert_eq!(
            hydrated["profiles"]["manual"]["inputModalities"],
            json!(["text"]),
            "an explicit per-profile override must remain authoritative"
        );
    }

    #[test]
    #[serial]
    fn multirouter_projection_publish_writes_and_reads_back_dependency_fingerprint() {
        let _guard = TestHomeGuard::new();
        write_text_file(
            &get_codex_config_path(),
            r#"model_provider = "codex_model_router_v2"
disable_response_storage = true

[history]
persistence = "save-all"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        )
        .expect("seed live config");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{
                "model": "qwen3.8",
                "upstreamModel": "qwen3.8",
                "contextWindow": 262144,
                "inputModalities": ["text"]
            }]},
            "codexRouting": {
                "schemaVersion": 2,
                "enabled": true,
                "routes": []
            },
            "codexRoutingProjection": {
                "dependencyFingerprint": "fingerprint-v2"
            }
        });

        let read_back = publish_codex_multirouter_projection(&settings)
            .expect("publish projection with read-back");

        assert_eq!(read_back.dependency_fingerprint, "fingerprint-v2");
        assert!(read_back.catalog_verified);
        assert!(read_back.config_verified);
        assert!(read_back.cache_verified);
        assert!(read_back.agent_files_verified);
        let published: DocumentMut = read_codex_config_text().unwrap().parse().unwrap();
        assert!(!published.contains_key(RETIRED_CODEX_RESPONSE_STORAGE_KEY));
        assert!(codex_router_facade_is_installed(&published));
        assert!(codex_catalog_revision_in_document(&published).is_some());
        assert_eq!(
            published["history"]["persistence"].as_str(),
            Some("save-all")
        );
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).expect("read catalog");
        assert_eq!(
            catalog["ccSwitchRoutingDependencyFingerprint"],
            "fingerprint-v2"
        );
        assert_eq!(catalog["ccSwitchModelProvider"], "codex_model_router_v2");
        let cache: Value = read_json_file(&get_codex_models_cache_path()).expect("read cache");
        assert_eq!(cache["ccSwitchModelProvider"], "codex_model_router_v2");
        assert_eq!(
            cache["ccSwitchRoutingDependencyFingerprint"],
            "fingerprint-v2"
        );
    }

    #[test]
    #[serial]
    fn multirouter_projection_only_clears_private_models_from_a_managed_history_alias() {
        let _guard = TestHomeGuard::new();
        let settings = json!({
            "modelCatalog": {"models": [{"model": "qwen3.8"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "history-alias"}
        });
        let config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"

[model_providers.custom]
base_url = "https://user-provider.example.invalid/v1"
models = [{ model = "stale-model" }]
"#;
        write_codex_live_config_atomic(Some(config)).unwrap();
        let unmarked = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(unmarked.config_verified);
        let observed: DocumentMut = read_codex_config_text().unwrap().parse().unwrap();
        let observed_alias = &observed["model_providers"]["custom"];
        assert!(observed_alias.get("models").is_some());
        assert!(!codex_provider_table_has_custom_history_alias_marker(
            observed_alias
        ));

        let mut document = observed;
        let alias = &mut document["model_providers"]["custom"];
        alias["base_url"] = toml_edit::value("http://127.0.0.1:15721/v1");
        mark_codex_custom_history_proxy_alias(alias).unwrap();
        write_codex_live_config_atomic(Some(&document.to_string())).unwrap();
        let drifted = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
        assert!(drifted.catalog_verified);
        assert!(!drifted.config_verified);

        let repaired = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(repaired.config_verified);
        let observed: DocumentMut = read_codex_config_text().unwrap().parse().unwrap();
        let observed_alias = &observed["model_providers"]["custom"];
        assert!(observed_alias.get("models").is_none());
        assert!(codex_provider_table_has_custom_history_alias_marker(
            observed_alias
        ));
        assert_eq!(
            observed_alias["base_url"].as_str(),
            Some("http://127.0.0.1:15721/v1")
        );
    }

    #[test]
    #[serial]
    fn multirouter_publication_preserves_all_outputs_without_an_installed_facade() {
        let _home = TestHomeGuard::new();
        let router_config = r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;
        write_codex_live_config_atomic(Some(router_config)).expect("seed live router config");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{"model": "worker"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "installed-router"}
        });
        let baseline = publish_codex_multirouter_projection(&settings).expect("publish baseline");
        assert!(baseline.config_verified && baseline.catalog_verified && baseline.cache_verified);

        let paths = [
            get_codex_config_path(),
            get_codex_model_catalog_path(),
            get_codex_models_cache_path(),
            get_codex_models_cache_backup_path(),
        ];
        let mut settings = settings;
        settings["codexRoutingProjection"]["dependencyFingerprint"] = json!("refreshed-router");
        for broken in [
            router_config.replace(
                "model_provider = \"codex_model_router_v2\"",
                "model_provider = \"openai\"",
            ),
            router_config.replace("http://127.0.0.1:15721/v1", ""),
        ] {
            write_codex_live_config_atomic(Some(&broken)).expect("seed incomplete live router");
            let before = paths
                .each_ref()
                .map(|path| fs::read(path).expect("read baseline artifact"));
            let publications = codex_catalog_publication_count();
            let error = publish_codex_multirouter_projection(&settings)
                .expect_err("require the installed router endpoint");
            assert!(error.to_string().contains("Activate the Codex Router"));
            assert_eq!(codex_catalog_publication_count(), publications);
            assert_eq!(
                paths
                    .each_ref()
                    .map(|path| fs::read(path).expect("read unchanged artifact")),
                before
            );
        }
    }

    #[test]
    #[serial]
    fn multirouter_projection_only_requires_cache_readback_when_applicable() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"worker\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed live router config");
        let settings = json!({
            "modelCatalog": {"models": [{"model": "worker", "contextWindow": 262144}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "router-dependencies"}
        });
        let cache_path = get_codex_models_cache_path();
        let unmanaged_cache = json!({"models": [{"slug": "official"}]});
        write_json_file(&cache_path, &unmanaged_cache).expect("seed unversioned cache");

        let readback = publish_codex_multirouter_projection(&settings)
            .expect("publish TOML catalog with no versioned cache");
        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        assert_eq!(
            read_json_file::<Value>(&cache_path).unwrap(),
            unmanaged_cache
        );

        let incomplete_cache = json!({
            "etag": CC_SWITCH_CODEX_MODELS_CACHE_ETAG,
            "ccSwitchModelProvider": "codex_model_router_v2",
            "ccSwitchRoutingDependencyFingerprint": "router-dependencies",
            "models": []
        });
        write_json_file(&cache_path, &incomplete_cache).expect("seed incomplete managed cache");
        let readback = read_back_codex_multirouter_projection_impl(&settings, None)
            .expect("read back the incomplete managed cache");
        assert!(readback.catalog_verified && readback.config_verified);
        assert!(!readback.cache_verified);

        let readback = publish_codex_multirouter_projection(&settings)
            .expect("publish after discarding the incomplete cache");
        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        assert!(!cache_path.exists());

        let backup_path = get_codex_models_cache_backup_path();
        let mut official_backup = json!({
            "etag": "official-cache",
            "models": [{"slug": "worker", "base_instructions": "Official instructions"}]
        });
        write_json_file(&backup_path, &official_backup).expect("seed unversioned official backup");
        write_json_file(&cache_path, &incomplete_cache).expect("seed incomplete managed cache");
        let readback = publish_codex_multirouter_projection(&settings)
            .expect("publish after restoring the unversioned official cache");
        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        assert_eq!(
            read_json_file::<Value>(&cache_path).unwrap(),
            official_backup
        );
        assert_eq!(
            read_json_file::<Value>(&backup_path).unwrap(),
            official_backup
        );

        official_backup["client_version"] = json!("0.153.0");
        write_json_file(&backup_path, &official_backup).expect("seed versioned official backup");
        write_json_file(&cache_path, &incomplete_cache).expect("seed incomplete managed cache");
        let readback = publish_codex_multirouter_projection(&settings)
            .expect("publish with the client version from the official backup");
        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        let repaired_cache: Value = read_json_file(&cache_path).unwrap();
        assert!(codex_models_cache_is_cc_switch_owned(&repaired_cache));
        assert_eq!(
            repaired_cache["client_version"],
            official_backup["client_version"]
        );
        assert_eq!(
            read_json_file::<Value>(&backup_path).unwrap(),
            official_backup
        );

        fs::remove_file(&cache_path).expect("simulate a deleted picker cache");
        let readback = read_back_codex_multirouter_projection_impl(&settings, None)
            .expect("verify live projection with its picker cache missing");
        assert!(readback.catalog_verified && readback.config_verified);
        assert!(!readback.cache_verified);

        let readback = publish_codex_multirouter_projection(&settings)
            .expect("restore the picker cache from its official backup");
        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        let restored_cache: Value = read_json_file(&cache_path).unwrap();
        assert!(codex_models_cache_is_cc_switch_owned(&restored_cache));
        assert_eq!(
            restored_cache["client_version"],
            repaired_cache["client_version"]
        );
        assert_eq!(restored_cache["models"], repaired_cache["models"]);
        assert_eq!(
            read_json_file::<Value>(&backup_path).unwrap(),
            official_backup
        );
    }

    #[test]
    #[serial]
    fn multirouter_projection_preserves_new_official_cache_after_takeover() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"worker\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed live router config");
        let settings = json!({
            "modelCatalog": {"models": [{"model": "worker", "contextWindow": 262144}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "router-dependencies"}
        });
        let cache_path = get_codex_models_cache_path();
        let backup_path = get_codex_models_cache_backup_path();
        seed_codex_models_cache(json!([{
            "slug": "worker",
            "base_instructions": "Original official instructions",
            "official_metadata": "original"
        }]));
        publish_codex_multirouter_projection(&settings).expect("publish original projection");
        assert!(backup_path.exists());

        let new_official_cache: &[u8] = br#"{
    "client_version": "0.153.0",
    "etag": "new-official-cache",
    "models": [{
        "slug": "worker",
        "base_instructions": "New official instructions",
        "official_metadata": "new"
    }]
}"#;
        fs::write(&cache_path, new_official_cache).expect("seed newer official cache");
        let publications = codex_catalog_publication_count();
        let readback =
            publish_codex_multirouter_projection(&settings).expect("publish once after takeover");

        assert!(readback.catalog_verified && readback.config_verified && readback.cache_verified);
        assert_eq!(codex_catalog_publication_count(), publications + 1);
        assert_eq!(
            fs::read(&backup_path).unwrap().as_slice(),
            new_official_cache
        );
        let managed_cache: Value = read_json_file(&cache_path).unwrap();
        assert_eq!(
            managed_cache["models"][0]["official_metadata"],
            json!("new")
        );

        restore_codex_models_cache_if_cc_switch_owned().expect("release managed cache");
        assert_eq!(
            fs::read(&cache_path).unwrap().as_slice(),
            new_official_cache
        );
        assert!(!backup_path.exists());
    }

    #[test]
    #[serial]
    fn multirouter_resync_uses_same_contract_across_catalog_writer_profiles() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel = \"worker\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed live router config");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{"model": "worker", "contextWindow": 262144}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "same-router-dependencies"}
        });
        let baseline = publish_codex_multirouter_projection(&settings).expect("manual resync");
        assert!(baseline.catalog_verified && baseline.config_verified && baseline.cache_verified);
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
        let cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
        let config: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();

        for profile in [
            CodexCatalogToolProfile::ProxyChat,
            CodexCatalogToolProfile::Anthropic,
            CodexCatalogToolProfile::NativeResponses,
        ] {
            let live = read_codex_config_text().unwrap();
            let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings, &live, profile,
            )
            .expect("normal live writer projection");
            write_codex_live_config_atomic(Some(&prepared)).expect("write projected config");
            let readback = read_back_codex_multirouter_projection_impl(&settings, None)
                .expect("inspect after normal writer");

            assert!(
                readback.catalog_verified
                    && readback.config_verified
                    && readback.cache_verified
                    && readback.agent_files_verified,
                "writer profile {profile:?} must not invalidate the same router: {readback:?}"
            );
            let actual_catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
            let actual_cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
            assert_eq!(actual_catalog, catalog);
            assert_eq!(actual_cache["models"], cache["models"]);
            assert_eq!(toml::from_str::<toml::Value>(&prepared).unwrap(), config);
        }
    }

    #[test]
    #[serial]
    fn multirouter_projection_readback_rejects_drift_with_unchanged_ownership_markers() {
        let _guard = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed live config");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [
                {"model": "first", "contextWindow": 262144, "inputModalities": ["text"]},
                {"model": "second", "inputModalities": ["text"]}
            ]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "current-dependencies"}
        });
        publish_codex_multirouter_projection(&settings).expect("publish projection");
        let baseline_catalog: Value =
            read_json_file(&get_codex_model_catalog_path()).expect("catalog");
        let baseline_cache: Value = read_json_file(&get_codex_models_cache_path()).expect("cache");
        let baseline_config = read_codex_config_text().expect("config");

        for target in [
            get_codex_model_catalog_path(),
            get_codex_models_cache_path(),
        ] {
            let baseline = if target == get_codex_model_catalog_path() {
                &baseline_catalog
            } else {
                &baseline_cache
            };
            for mutation in [
                "order",
                "missing",
                "extra",
                "context",
                "context-default",
                "display",
                "reasoning",
                "provider",
                "fingerprint",
            ] {
                let mut drifted = baseline.clone();
                match mutation {
                    "order" => drifted["models"].as_array_mut().unwrap().reverse(),
                    "missing" => {
                        drifted["models"].as_array_mut().unwrap().pop();
                    }
                    "extra" => drifted["models"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({"slug": "unrouted"})),
                    "context" => drifted["models"][0]["context_window"] = json!(42),
                    "context-default" => drifted["models"][1]["context_window"] = json!(42),
                    "display" => drifted["models"][0]["display_name"] = json!("stale label"),
                    "reasoning" => {
                        drifted["models"][0]["default_reasoning_level"] = json!("stale-effort")
                    }
                    "provider" => drifted["ccSwitchModelProvider"] = json!("other-provider"),
                    "fingerprint" => {
                        drifted["ccSwitchRoutingDependencyFingerprint"] =
                            json!("stale-dependencies")
                    }
                    _ => unreachable!(),
                }
                write_json_file(&target, &drifted).expect("write drifted projection");
                let readback = read_back_codex_multirouter_projection_impl(&settings, None)
                    .expect("read drifted projection");
                if target == get_codex_model_catalog_path() {
                    assert!(!readback.catalog_verified, "catalog mutation {mutation}");
                } else {
                    assert!(!readback.cache_verified, "cache mutation {mutation}");
                }
                write_json_file(&target, baseline).expect("restore projection");
            }
        }

        for mutation in ["pointer", "provider", "inline", "context", "compact"] {
            let mut document = baseline_config.parse::<DocumentMut>().unwrap();
            match mutation {
                "pointer" => {
                    document["model_catalog_json"] = toml_edit::value(
                        get_codex_config_dir()
                            .join("stale")
                            .join(CC_SWITCH_CODEX_MODEL_CATALOG_FILENAME)
                            .to_string_lossy()
                            .as_ref(),
                    )
                }
                "provider" => document["model_provider"] = toml_edit::value("other-provider"),
                "inline" => {
                    document["model_providers"]["codex_model_router_v2"]["models"] =
                        toml_edit::value(Array::default())
                }
                "context" => document["model_context_window"] = toml_edit::value(64000),
                "compact" => document["model_auto_compact_token_limit"] = toml_edit::value(32000),
                _ => unreachable!(),
            }
            write_codex_live_config_atomic(Some(&document.to_string()))
                .expect("write config drift");
            let readback = read_back_codex_multirouter_projection_impl(&settings, None)
                .expect("read config drift");
            assert!(!readback.config_verified, "config mutation {mutation}");
        }
        write_codex_live_config_atomic(Some(&baseline_config)).expect("restore config");
        let readback = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
        assert!(readback.catalog_verified && readback.cache_verified && readback.config_verified);
    }

    #[test]
    fn codex_catalog_revision_uses_content_and_picker_order() {
        let mut original = json!({
            "models": [
                {"slug": "first", "context_window": 128000, "picker": {"default": "low", "visible": true}},
                {"slug": "second"}
            ],
            "projection": "current"
        });
        let mut reordered_fields = json!({
            "projection": "current",
            "models": [
                {"picker": {"visible": true, "default": "low"}, "context_window": 128000, "slug": "first"},
                {"slug": "second"}
            ]
        });
        let mut reordered_models = original.clone();
        reordered_models["models"].as_array_mut().unwrap().reverse();
        let mut changed_context = original.clone();
        changed_context["models"][0]["context_window"] = json!(272000);
        let mut other_provider = original.clone();

        let revision = bind_codex_catalog_revision(&mut original, Some("router"));
        assert_eq!(
            bind_codex_catalog_revision(&mut reordered_fields, Some("router")),
            revision
        );
        assert_eq!(
            bind_codex_catalog_revision(&mut original, Some("router")),
            revision
        );
        for mut changed in [reordered_models, changed_context] {
            assert_ne!(
                bind_codex_catalog_revision(&mut changed, Some("router")),
                revision
            );
        }
        assert_ne!(
            bind_codex_catalog_revision(&mut other_provider, Some("other-router")),
            revision
        );
    }

    #[test]
    #[serial]
    fn multirouter_projection_requires_matching_revisions_even_for_an_empty_catalog() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .unwrap();
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": []},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {
                "dependencyFingerprint": "current-dependencies",
                "routerProviderId": "logical-router"
            }
        });
        let verified = publish_codex_multirouter_projection(&settings).unwrap();
        assert!(verified.config_verified && verified.catalog_verified && verified.cache_verified);
        let config = read_codex_config_text().unwrap();
        let revision = codex_empty_catalog_revision_from_config(&config).unwrap();
        let wrong_revision = format!("sha256-{}", "0".repeat(64));
        for replacement in [None, Some(wrong_revision.as_str())] {
            let drifted = replace_codex_empty_catalog_revision_marker(&config, replacement);
            assert_eq!(
                codex_model_catalog_revision_from_config(&drifted).as_deref(),
                replacement
            );
            write_codex_live_config_atomic(Some(&drifted)).unwrap();
            let readback = read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
            assert!(!readback.config_verified);
            assert!(!readback.catalog_verified);
            assert!(!readback.cache_verified);
        }
        write_codex_live_config_atomic(Some(&config)).unwrap();
        for path in [
            get_codex_model_catalog_path(),
            get_codex_models_cache_path(),
        ] {
            let original: Value = read_json_file(&path).unwrap();
            assert_eq!(original["models"], json!([]));
            assert_eq!(original[CODEX_CATALOG_REVISION_FIELD], revision);
            let mut drifted = original.clone();
            drifted
                .as_object_mut()
                .unwrap()
                .remove(CODEX_CATALOG_REVISION_FIELD);
            for replace_revision in [false, true] {
                if replace_revision {
                    drifted[CODEX_CATALOG_REVISION_FIELD] = json!(&wrong_revision);
                }
                write_json_file(&path, &drifted).unwrap();
                let readback =
                    read_back_codex_multirouter_projection_impl(&settings, None).unwrap();
                assert!(readback.config_verified);
                if path == get_codex_model_catalog_path() {
                    assert!(!readback.catalog_verified && readback.cache_verified);
                } else {
                    assert!(readback.catalog_verified && !readback.cache_verified);
                }
            }
            write_json_file(&path, &original).unwrap();
        }
    }

    #[test]
    #[serial]
    fn multirouter_projection_readback_uses_normalized_context_defaults() {
        let _home = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model_provider = \"codex_model_router_v2\"\nmodel_context_window = 64000\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed router with obsolete global context");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{"model": "unknown-new-model"}]},
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "normalized-context"}
        });

        let readback = publish_codex_multirouter_projection(&settings).expect("publish projection");

        assert!(readback.catalog_verified && readback.cache_verified && readback.config_verified);
        let config: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();
        assert!(config.get("model_context_window").is_none());
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
        assert_eq!(catalog["models"][0]["context_window"], 128000);
    }

    #[test]
    #[serial]
    fn multirouter_projection_readback_remains_verified_after_official_backup_rebuild() {
        for (initially_owned, backup_models, legacy_context) in [
            (false, None, 128_000),
            (true, None, 128_000),
            (
                true,
                Some(json!([{"slug": "legacy", "context_window": 64000}])),
                64_000,
            ),
            (
                true,
                Some(json!({"legacy": {"context_window": 64000}})),
                64_000,
            ),
        ] {
            let _home = TestHomeGuard::new();
            write_codex_live_config_atomic(Some(
                "model_provider = \"codex_model_router_v2\"\n\
                 [model_providers.codex_model_router_v2]\n\
                 base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
            ))
            .expect("seed live router config");
            seed_codex_models_cache(json!([]));
            if initially_owned {
                let mut cache: Value = read_json_file(&get_codex_models_cache_path()).unwrap();
                cache["etag"] = json!(CC_SWITCH_CODEX_MODELS_CACHE_ETAG);
                cache["models"] = json!([{"slug": "gpt-6-astra", "context_window": 42}]);
                write_json_file(&get_codex_models_cache_path(), &cache).unwrap();
            }
            if let Some(backup_models) = backup_models {
                write_json_file(
                    &get_codex_models_cache_backup_path(),
                    &json!({
                        "etag": "official-cache",
                        "client_version": "0.140.0",
                        "models": backup_models
                    }),
                )
                .unwrap();
            }
            let official_context = codex_official_models_cache()
                .unwrap()
                .iter()
                .find(|model| codex_model_stable_id(model).as_deref() == Some("gpt-6-astra"))
                .and_then(|model| parse_codex_positive_u64(model.get("context_window")))
                .expect("packaged official context");
            let settings = json!({
                "modelCatalog": {"models": [{"model": "gpt-6-astra"}, {"model": "legacy"}]},
                "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
                "codexRoutingProjection": {"dependencyFingerprint": "official-context"}
            });

            for _ in 0..3 {
                let readback = publish_codex_multirouter_projection(&settings).unwrap();
                let catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
                assert_eq!(catalog["models"][0]["context_window"], official_context);
                assert_eq!(catalog["models"][1]["context_window"], legacy_context);
                assert!(
                    readback.catalog_verified
                        && readback.cache_verified
                        && readback.config_verified,
                    "owned seed: {initially_owned}, legacy context: {legacy_context}"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn orchestration_save_projects_and_removes_models_from_every_codex_picker_file() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let db = crate::database::Database::memory().expect("memory database");
        let mut source = Provider::with_id(
            "source".into(),
            "Worker".into(),
            json!({"modelCatalog": {"models": [{"model": "worker"}]}}),
            None,
        );
        source.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".into()),
            ..Default::default()
        });
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2, "enabled": true, "defaultRouteId": "worker",
                "routes": [{"id": "worker", "enabled": true, "targetProviderId": "source",
                    "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}}]
            }}),
            None,
        );
        db.save_provider("codex", &source).unwrap();
        db.save_provider("codex", &router).unwrap();
        write_codex_live_config_atomic(Some(&with_legacy_desktop_declaration(
            "model_provider = \"codex_model_router_v2\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        )))
        .unwrap();
        seed_codex_models_cache(json!([]));
        let mut settings = crate::orchestration::fixture();
        settings.profiles[0].worker.provider_id = "source".into();
        db.save_provider(
            "claude",
            &Provider::with_id("same".into(), "Planner".into(), json!({}), None),
        )
        .unwrap();
        for enabled in [true, false, true] {
            settings.enabled = enabled;
            db.save_orchestration_settings(&settings).unwrap();
            let artifact =
                crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                    .unwrap();
            let compiled_reasoning =
                compiled_reasoning_for_projection(&artifact.projection_settings, &artifact)
                    .expect("compiler and sanctioned orchestration identities validate together");
            assert_eq!(compiled_reasoning.contains_key("ccsm-orch/test"), enabled);
            if enabled {
                assert_eq!(compiled_reasoning.get("ccsm-orch/test"), Some(&None));
                assert_eq!(compiled_reasoning.get("ccsm-role/test/worker"), Some(&None));
                let mut forged = artifact.clone();
                let derived = forged.projection_settings["modelCatalog"]["models"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|row| row["model"] == "ccsm-orch/test")
                    .unwrap();
                derived["reasoning"] = json!({"supportedEfforts": ["high"]});
                assert!(
                    compiled_reasoning_for_projection(&forged.projection_settings, &forged)
                        .is_err(),
                    "editing a sanctioned alias cannot grant a native reasoning capability"
                );
            }
            let mut forged = artifact.clone();
            forged.projection_settings["modelCatalog"]["models"]
                .as_array_mut()
                .unwrap()
                .push(json!({"model": "ccsm-orch/forged", "orchestrationProfileId": "forged"}));
            assert!(compiled_reasoning_for_projection(&forged.projection_settings, &forged).is_err(),
                "a reserved prefix is not proof that an extra row was derived from a valid orchestration profile");
            let readback =
                publish_codex_multirouter_projection_for_database(&db, &artifact).unwrap();
            assert!(
                readback.catalog_verified && readback.cache_verified && readback.config_verified
            );
            for path in [
                get_codex_model_catalog_path(),
                get_codex_models_cache_path(),
            ] {
                let catalog: Value = read_json_file(&path).unwrap();
                let ids = catalog["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(codex_model_stable_id)
                    .collect::<Vec<_>>();
                assert!(ids.iter().any(|id| id == "worker"));
                assert_eq!(ids.iter().any(|id| id == "ccsm-orch/test"), enabled);
                assert_eq!(ids.iter().any(|id| id == "ccsm-role/test/worker"), enabled);
            }
            let config: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();
            let inline = config["model_providers"]["codex_model_router_v2"]["models"]
                .as_array()
                .unwrap();
            assert_eq!(
                inline
                    .iter()
                    .any(|row| row.get("model").and_then(toml::Value::as_str)
                        == Some("ccsm-orch/test")),
                enabled
            );
            assert_eq!(
                db.get_provider_by_id("source", "codex")
                    .unwrap()
                    .unwrap()
                    .settings_config,
                source.settings_config
            );
        }
    }

    #[test]
    #[serial]
    fn multirouter_included_models_reach_every_picker_projection_without_inventory_loss() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let db = crate::database::Database::memory().expect("memory database");
        let mut source = Provider::with_id(
            "curated-source".to_string(),
            "Curated Source".to_string(),
            json!({
                "base_url": "https://example.org/v1",
                "auth": {"OPENAI_API_KEY": "test-key"},
                "modelCatalog": {"models": [
                    {"model": "kept", "upstreamModel": "wire-kept", "enabled": true},
                    {"model": "legacy"},
                    {"model": "hidden", "enabled": false}
                ]}
            }),
            None,
        );
        source.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        let router = Provider::with_id(
            "curated-router".to_string(),
            "Curated Router".to_string(),
            json!({
                "modelCatalog": {"models": [{"model": "stale-router-model"}]},
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "defaultRouteId": "curated-route",
                    "spawnAgentModels": ["hidden", "legacy", "kept", "official-only"],
                    "routes": [{
                        "id": "curated-route",
                        "enabled": true,
                        "targetProviderId": "curated-source",
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        write_codex_live_config_atomic(Some(&with_legacy_desktop_declaration(
            "model_provider = \"codex_model_router_v2\"\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        )))
        .expect("seed live config");
        seed_codex_models_cache(json!([
            {"slug": "official-only"},
            {"slug": "hidden"},
            {"slug": "kept"}
        ]));
        let mut previous_fingerprint = None;

        for (inclusions, expected) in [
            ([Some(true), None, Some(false)], vec!["kept", "legacy"]),
            ([Some(false), Some(false), Some(false)], vec![]),
            ([Some(false), Some(false), Some(true)], vec!["hidden"]),
            ([Some(true), Some(false), Some(false)], vec!["kept"]),
        ] {
            let models = source.settings_config["modelCatalog"]["models"]
                .as_array_mut()
                .expect("provider inventory");
            for (model, enabled) in models.iter_mut().zip(inclusions) {
                if let Some(enabled) = enabled {
                    model["enabled"] = json!(enabled);
                } else {
                    model.as_object_mut().unwrap().remove("enabled");
                }
            }
            db.save_provider("codex", &source).expect("save inclusion");
            let artifact =
                crate::codex_multirouter::projection::build_projection_artifact(&db, &router.id)
                    .expect("compile current provider inclusion");
            assert_eq!(artifact.compiled.visible_models, expected);
            assert!(artifact
                .compiled
                .spawn_agent_models
                .iter()
                .all(|model| expected.contains(&model.as_str())));
            assert_ne!(
                previous_fingerprint.as_ref(),
                Some(&artifact.dependency_fingerprint)
            );
            previous_fingerprint = Some(artifact.dependency_fingerprint.clone());
            let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
                .expect("publish included-only picker projection");
            assert_eq!(
                read_back.dependency_fingerprint,
                artifact.dependency_fingerprint
            );
            assert!(read_back.catalog_verified);
            assert!(read_back.config_verified);
            assert!(read_back.cache_verified);
            assert!(read_back.agent_files_verified);

            for path in [
                get_codex_model_catalog_path(),
                get_codex_models_cache_path(),
            ] {
                let published: Value = read_json_file(&path).expect("published picker models");
                let ids = published["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(codex_model_stable_id)
                    .collect::<Vec<_>>();
                assert_eq!(ids, expected, "picker models in {}", path.display());
            }
            let live: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();
            let inline_ids = live["model_providers"]["codex_model_router_v2"]["models"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|model| model.get("model").and_then(toml::Value::as_str))
                .collect::<Vec<_>>();
            assert_eq!(inline_ids, expected, "inline Desktop picker models");
            let saved = db.get_provider_by_id(&source.id, "codex").unwrap().unwrap();
            assert_eq!(saved.settings_config, source.settings_config);
            assert_eq!(
                saved.settings_config["modelCatalog"]["models"]
                    .as_array()
                    .unwrap()
                    .len(),
                3
            );
        }
    }

    #[test]
    fn generic_gpt_picker_fallback_preserves_an_exact_max_only_cache_contract() {
        let settings = json!({"baseUrl": "https://relay.example/v1", "modelCatalog": {"models": [
            {"model": "gpt-6.1-sol"}
        ]}});
        let resolved = crate::reasoning_capabilities::resolve_codex_model_capability_core(
            &settings,
            None,
            "gpt-6.1-sol",
            None,
            None,
            &[
                json!({"slug": "gpt-6.1-sol", "supported_reasoning_levels": ["max"],
                "default_reasoning_level": "max"}),
            ],
        );
        let capability = resolved
            .capability
            .expect("explicit official cache fallback");
        assert_eq!(capability.supported_efforts, vec!["max"]);
        assert_eq!(capability.default_effort.as_deref(), Some("max"));
        let mut model = serde_json::Map::new();
        apply_codex_model_reasoning_capability(&mut model, Some(&capability));
        assert_eq!(
            model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(codex_reasoning_effort_name)
                .collect::<Vec<_>>(),
            vec!["max"],
            "a GPT-looking name must not invent absent low/medium/high/xhigh or Ultra levels"
        );
        assert_eq!(model["default_reasoning_level"], "max");
    }

    #[test]
    #[serial]
    fn included_model_reasoning_fixture_reaches_all_picker_projections_without_cross_provider_leaks(
    ) {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/codexIncludedModelReasoning.json"
        ))
        .expect("included reasoning fixture");
        let fixture_providers = fixture["providers"].as_array().expect("fixture providers");
        for include_official in [false, true] {
            let db = crate::database::Database::memory().expect("memory database");
            let mut expected_models = HashMap::new();
            let mut provider_order = Vec::new();
            let mut source_settings = Vec::new();
            let mut routes = Vec::new();
            for source in fixture_providers {
                let source_models = source["models"].as_array().expect("fixture models");
                if source_models.is_empty()
                    || (!include_official && source["profile"] == "official")
                {
                    continue;
                }
                let provider_id = source["id"].as_str().expect("fixture provider id");
                let provider_name = source["name"].as_str().expect("fixture provider name");
                provider_order.push(provider_id.to_string());
                let mut models = Vec::new();
                for source_model in source_models {
                    let mut row = source_model["catalog"].clone();
                    let model = row["model"].as_str().expect("fixture model id").to_string();
                    if let Some(api_model) = source_model.get("apiModel") {
                        let reasoning = crate::reasoning_capabilities::provider_metadata::
                            openrouter_reasoning_capability_from_model_entry(api_model);
                        if let Some(mut reasoning) = reasoning {
                            let wire_model = row
                                .get("upstreamModel")
                                .and_then(Value::as_str)
                                .unwrap_or(&model);
                            reasoning.evidence_scope =
                                crate::reasoning_capabilities::reasoning_evidence_scope(
                                    source["baseUrl"].as_str().expect("fixture public endpoint"),
                                    wire_model,
                                );
                            row["reasoning"] = serde_json::to_value(reasoning).unwrap();
                        } else {
                            row.as_object_mut().unwrap().remove("reasoning");
                        }
                    }
                    expected_models.insert((provider_id.to_string(), model), source_model.clone());
                    models.push(row);
                }
                // Excluded inventory is deliberately present in every provider;
                // none of the producer/cache/inline paths may surface it.
                models.push(json!({"model": format!("hidden-{provider_id}"), "enabled": false}));
                let settings = json!({
                    "baseUrl": source["baseUrl"], "apiFormat": source["apiFormat"],
                    "modelCatalog": {"models": models}
                });
                let mut provider = Provider::with_id(
                    provider_id.into(),
                    provider_name.into(),
                    settings.clone(),
                    None,
                );
                provider.meta = Some(crate::provider::ProviderMeta {
                    api_format: source["apiFormat"].as_str().map(ToString::to_string),
                    ..Default::default()
                });
                if source["profile"] == "official" {
                    provider.category = Some("official".into());
                }
                db.save_provider("codex", &provider)
                    .expect("save fixture provider");
                source_settings.push((provider.id.clone(), settings));
                routes.push(json!({
                    "id": format!("route-{provider_id}"), "enabled": true,
                    "targetProviderId": provider_id, "modelSelection": {"mode": "all"},
                    "authPolicy": {"source": "provider_config"}
                }));
            }
            let expected_count = if include_official { 45 } else { 37 };
            assert_eq!(expected_models.len(), expected_count);
            let router = Provider::with_id(
                "fixture-router".into(),
                "Fixture Router".into(),
                json!({"codexRouting": {"subagentVersion": "v2",
                    "schemaVersion": 2, "enabled": true,
                    "defaultRouteId": routes[0]["id"], "routes": routes
                }}),
                None,
            );
            db.save_provider("codex", &router)
                .expect("save fixture router");
            write_codex_live_config_atomic(Some(&with_legacy_desktop_declaration(
                r#"model_provider = "codex_model_router_v2"
[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
            )))
            .expect("seed live config");
            // Generic OpenAI-compatible relays intentionally derive GPT facts
            // from the trusted official cache. Seed that source with the exact
            // independently declared fixture contracts, not an unrelated
            // max-only cache that contradicts the all-model expectations.
            let mut official_cache_models = fixture_providers
                .iter()
                .filter(|provider| provider["profile"] == "official")
                .flat_map(|provider| provider["models"].as_array().unwrap())
                .map(|model| {
                    let catalog = &model["catalog"];
                    let reasoning = &catalog["reasoning"];
                    let mut levels = reasoning["supportedEfforts"].as_array().unwrap().clone();
                    if reasoning
                        .pointer("/codexUltraOrchestration/enabled")
                        .and_then(Value::as_bool)
                        == Some(true)
                    {
                        levels.push(json!("ultra"));
                    }
                    json!({"slug": catalog["model"], "supported_reasoning_levels": levels,
                        "default_reasoning_level": reasoning["defaultEffort"]})
                })
                .collect::<Vec<_>>();
            // Neither a known non-OpenAI relay model nor an OpenRouter model
            // may acquire OpenAI controls merely from a same-slug cache row.
            official_cache_models.extend([
                json!({"slug": "xiaomi/mimo-v2.6-flash", "supported_reasoning_levels": [{"effort": "high"}]}),
                json!({"slug": "claude-fable-5-1", "supported_reasoning_levels": [{"effort": "high"}]}),
            ]);
            seed_codex_models_cache(Value::Array(official_cache_models));
            let artifact =
                crate::codex_multirouter::projection::build_projection_artifact(&db, &router.id)
                    .expect("compile all fixture model bindings");
            assert_eq!(artifact.compiled.model_catalog.len(), expected_count);
            assert_eq!(artifact.compiled.visible_models.len(), expected_count);
            assert_eq!(
                artifact
                    .compiled
                    .visible_models
                    .iter()
                    .map(|id| id.to_ascii_lowercase())
                    .collect::<HashSet<_>>()
                    .len(),
                expected_count
            );
            let mut actual_groups = Vec::new();
            let mut expected_native_controls = HashMap::new();
            for compiled in &artifact.compiled.model_catalog {
                if actual_groups.last() != Some(&compiled.target_provider_id) {
                    actual_groups.push(compiled.target_provider_id.clone());
                }
                let source = expected_models
                    .get(&(
                        compiled.target_provider_id.clone(),
                        compiled.canonical_model.clone(),
                    ))
                    .expect("every compiled model retains its provider/model owner");
                let expected = &source["expected"];
                let reasoning = compiled.capability_summary.reasoning.as_ref();
                let actual_kind = reasoning
                    .and_then(|reasoning| reasoning.get("controlKind"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                assert_eq!(
                    actual_kind,
                    expected["controlKind"].as_str().unwrap(),
                    "{}:{} control",
                    compiled.target_provider_id,
                    compiled.canonical_model
                );
                // Exercise provider metadata parsing -> canonical compiler
                // capability -> Desktop metadata, rather than constructing
                // the expected control from a self-fed picker descriptor.
                let capability = reasoning.map(|value| {
                    serde_json::from_value::<
                        crate::proxy::providers::codex_reasoning::CodexModelReasoningCapability,
                    >(value.clone())
                    .expect("compiled canonical reasoning capability")
                });
                let resolved =
                    crate::proxy::providers::codex_reasoning::resolve_subagent_reasoning_capability(
                        capability.as_ref(),
                    );
                let expected_control = if actual_kind == "boolean" {
                    assert_eq!(resolved.support_kind, ReasoningSupportKind::BooleanOnly);
                    assert!(!resolved.fingerprint.is_empty());
                    Some(json!({
                        "kind": "boolean",
                        "disableAllowed": resolved.disable_allowed,
                        "fingerprint": resolved.fingerprint
                    }))
                } else {
                    assert_ne!(resolved.support_kind, ReasoningSupportKind::BooleanOnly);
                    None
                };
                expected_native_controls.insert(compiled.visible_model.clone(), expected_control);
                let mut native = reasoning
                    .and_then(|reasoning| reasoning.get("supportedEfforts"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                let mut expected_native = expected["nativeEfforts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                native.sort();
                expected_native.sort();
                assert_eq!(
                    native, expected_native,
                    "{}:{} native efforts",
                    compiled.target_provider_id, compiled.canonical_model
                );
                assert_eq!(
                    reasoning
                        .and_then(|reasoning| reasoning.get("defaultEffort"))
                        .filter(|default| !default.is_null()),
                    expected
                        .get("defaultEffort")
                        .filter(|default| !default.is_null()),
                    "{}:{} native default",
                    compiled.target_provider_id,
                    compiled.canonical_model
                );
                assert_eq!(
                    reasoning
                        .and_then(|reasoning| reasoning.get("disableAllowed"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    expected["disableAllowed"].as_bool().unwrap_or(false),
                    "{}:{} disable control",
                    compiled.target_provider_id,
                    compiled.canonical_model
                );
            }
            assert_eq!(
                actual_groups, provider_order,
                "all providers remain contiguous in route order"
            );
            let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
                .expect("publish fixture picker projections");
            assert!(
                read_back.catalog_verified && read_back.cache_verified && read_back.config_verified
            );
            for path in [
                get_codex_model_catalog_path(),
                get_codex_models_cache_path(),
            ] {
                let published: Value = read_json_file(&path).expect("published fixture models");
                let models = published["models"].as_array().unwrap();
                assert_eq!(
                    models
                        .iter()
                        .filter_map(codex_model_stable_id)
                        .collect::<Vec<_>>(),
                    artifact.compiled.visible_models
                );
                for (index, (model, compiled)) in models
                    .iter()
                    .zip(&artifact.compiled.model_catalog)
                    .enumerate()
                {
                    let source = &expected_models[&(
                        compiled.target_provider_id.clone(),
                        compiled.canonical_model.clone(),
                    )];
                    let expected_efforts = source["expected"]["pickerEfforts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    for field in ["supported_reasoning_levels", "supportedReasoningEfforts"] {
                        let efforts = model
                            .get(field)
                            .and_then(Value::as_array)
                            .map(|levels| {
                                levels
                                    .iter()
                                    .filter_map(codex_reasoning_effort_name)
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        assert_eq!(
                            efforts,
                            expected_efforts,
                            "{}:{} picker {field} in {}",
                            compiled.target_provider_id,
                            compiled.canonical_model,
                            path.display()
                        );
                    }
                    for field in [
                        "default_reasoning_level",
                        "default_reasoning_effort",
                        "defaultReasoningEffort",
                    ] {
                        assert_eq!(
                            model.get(field),
                            source["expected"].get("defaultEffort"),
                            "{}:{} picker {field} in {}",
                            compiled.target_provider_id,
                            compiled.canonical_model,
                            path.display()
                        );
                    }
                    assert_eq!(
                        model.get("ccSwitchReasoningControl"),
                        expected_native_controls[&compiled.visible_model].as_ref(),
                        "{}:{} native Boolean control in {}",
                        compiled.target_provider_id,
                        compiled.canonical_model,
                        path.display()
                    );
                    assert_eq!(model["priority"], json!(1000 + index));
                    let expected_display = format!(
                        "[{}] {}",
                        compact_codex_router_provider_label(&compiled.target_provider_name),
                        source["catalog"]
                            .get("displayName")
                            .and_then(Value::as_str)
                            .unwrap_or(&compiled.canonical_model)
                    );
                    for field in ["display_name", "displayName", "description"] {
                        assert_eq!(
                            model[field].as_str(),
                            Some(expected_display.as_str()),
                            "{}:{} picker label {field} in {}",
                            compiled.target_provider_id,
                            compiled.canonical_model,
                            path.display()
                        );
                    }
                }
            }
            let live: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();
            let inline = live["model_providers"]["codex_model_router_v2"]["models"]
                .as_array()
                .unwrap();
            assert_eq!(inline.len(), expected_count);
            for (model, compiled) in inline.iter().zip(&artifact.compiled.model_catalog) {
                let source = &expected_models[&(
                    compiled.target_provider_id.clone(),
                    compiled.canonical_model.clone(),
                )];
                assert_eq!(
                    model["model"].as_str(),
                    Some(compiled.visible_model.as_str())
                );
                let expected_display = format!(
                    "[{}] {}",
                    compact_codex_router_provider_label(&compiled.target_provider_name),
                    source["catalog"]
                        .get("displayName")
                        .and_then(Value::as_str)
                        .unwrap_or(&compiled.canonical_model)
                );
                for field in ["display_name", "displayName", "description"] {
                    assert_eq!(
                        model[field].as_str(),
                        Some(expected_display.as_str()),
                        "{}:{} inline label {field}",
                        compiled.target_provider_id,
                        compiled.canonical_model
                    );
                }
                for field in [
                    "default_reasoning_level",
                    "default_reasoning_effort",
                    "defaultReasoningEffort",
                ] {
                    assert_eq!(
                        model.get(field).and_then(toml::Value::as_str),
                        source["expected"]
                            .get("defaultEffort")
                            .and_then(Value::as_str),
                        "{}:{} inline {field}",
                        compiled.target_provider_id,
                        compiled.canonical_model
                    );
                }
                let inline_control = model
                    .get("ccSwitchReasoningControl")
                    .map(serde_json::to_value)
                    .transpose()
                    .expect("inline Boolean control JSON");
                assert_eq!(
                    inline_control.as_ref(),
                    expected_native_controls[&compiled.visible_model].as_ref(),
                    "{}:{} inline native Boolean control",
                    compiled.target_provider_id,
                    compiled.canonical_model
                );
                for field in [
                    "supported_reasoning_levels",
                    "supported_reasoning_efforts",
                    "supportedReasoningEfforts",
                ] {
                    let efforts = model[field]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|level| {
                            level
                                .get("effort")
                                .or_else(|| level.get("reasoning_effort"))
                                .or_else(|| level.get("reasoningEffort"))
                                .and_then(toml::Value::as_str)
                        })
                        .collect::<Vec<_>>();
                    let expected_efforts = source["expected"]["pickerEfforts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    assert_eq!(
                        efforts, expected_efforts,
                        "{}:{} inline {field}",
                        compiled.target_provider_id, compiled.canonical_model
                    );
                }
            }
            for (id, settings) in source_settings {
                assert_eq!(
                    db.get_provider_by_id(&id, "codex")
                        .unwrap()
                        .unwrap()
                        .settings_config,
                    settings,
                    "projection must not rewrite provider inclusion or reasoning facts"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn multirouter_provider_blocks_reach_every_picker_projection_with_stale_model_order() {
        let _home = TestHomeGuard::new();
        let _cli = TestCodexCliPathGuard::new(None);
        let db = crate::database::Database::memory().expect("memory database");
        for (id, name, models) in [
            (
                "alpha",
                "Alpha Provider",
                json!([
                    {"model": "alpha-first"}, {"model": "alpha-second"}, {"model": "alpha-new"}
                ]),
            ),
            (
                "beta",
                "Beta Provider",
                json!([
                    {"model": "beta-first"}, {"model": "beta-new"}, {"model": "beta-hidden", "enabled": false}
                ]),
            ),
        ] {
            let mut provider = Provider::with_id(
                id.into(),
                name.into(),
                json!({"baseUrl": format!("https://{id}.example/v1"), "modelCatalog": {"models": models}}),
                None,
            );
            provider.meta = Some(crate::provider::ProviderMeta {
                api_format: Some("openai_responses".into()),
                ..Default::default()
            });
            db.save_provider("codex", &provider).expect("save provider");
        }
        let router = Provider::with_id(
            "grouped-router".into(),
            "Grouped Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2, "enabled": true, "defaultRouteId": "alpha-route",
                "modelOrder": ["alpha-second", "beta-first", "alpha-first", "removed"],
                "spawnAgentModels": ["beta-first", "alpha-first"],
                "routes": [
                    {"id": "alpha-route", "enabled": true, "targetProviderId": "alpha",
                        "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}},
                    {"id": "beta-route", "enabled": true, "targetProviderId": "beta",
                        "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}}
                ]
            }}),
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        write_codex_live_config_atomic(Some(&with_legacy_desktop_declaration(
            r#"model_provider = "codex_model_router_v2"
[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        )))
        .expect("seed live config");
        seed_codex_models_cache(json!([
            {"slug": "beta-first", "priority": 0}, {"slug": "alpha-first", "priority": 1}
        ]));
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, &router.id)
                .expect("compile provider-owned order");
        let expected = vec![
            "alpha-second",
            "alpha-first",
            "alpha-new",
            "beta-first",
            "beta-new",
        ];
        assert_eq!(artifact.compiled.visible_models, expected);
        assert_eq!(
            artifact.compiled.model_catalog.iter().map(|row| row.target_provider_id.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "alpha", "alpha", "beta", "beta"],
            "provider grouping uses real target identities, not model-name heuristics or spawn priority"
        );
        let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
            .expect("publish grouped picker projection");
        assert!(
            read_back.catalog_verified && read_back.cache_verified && read_back.config_verified
        );
        for path in [
            get_codex_model_catalog_path(),
            get_codex_models_cache_path(),
        ] {
            let published: Value = read_json_file(&path).expect("published picker models");
            let models = published["models"].as_array().unwrap();
            assert_eq!(
                models
                    .iter()
                    .filter_map(codex_model_stable_id)
                    .collect::<Vec<_>>(),
                expected
            );
            for (index, model) in models.iter().enumerate() {
                assert_eq!(model["priority"], json!(1000 + index));
                let label = model["display_name"].as_str().expect("provider label");
                let provider_name = if index < 3 {
                    "Alpha Provider"
                } else {
                    "Beta Provider"
                };
                assert!(
                    label.starts_with(&format!(
                        "[{}] ",
                        compact_codex_router_provider_label(provider_name)
                    )),
                    "{label}"
                );
            }
        }
        let live: toml::Value = toml::from_str(&read_codex_config_text().unwrap()).unwrap();
        let inline = live["model_providers"]["codex_model_router_v2"]["models"]
            .as_array()
            .unwrap();
        assert_eq!(
            inline.iter().filter_map(|row| row.get("model").and_then(toml::Value::as_str)).collect::<Vec<_>>(),
            expected,
            "inline enumeration must agree with catalog and cache even if spawn/default prefer another model"
        );
    }

    #[test]
    #[serial]
    fn active_router_saved_web_search_toggle_updates_live_codex_config() {
        let _guard = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let mut target = Provider::with_id(
            "native-search".to_string(),
            "Native Search".to_string(),
            json!({
                "base_url": "https://example.org/v1",
                "api_key": "test-key",
                "modelCatalog": {"models": [{"model": "gpt-6.1-sol"}]}
            }),
            None,
        );
        target.meta = Some(crate::provider::ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target).expect("save target");
        let mut router = Provider::with_id(
            "search-router".to_string(),
            "Search Router".to_string(),
            json!({
                "auth": {},
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "routes": [{
                        "id": "native-search-route",
                        "enabled": true,
                        "targetProviderId": "native-search",
                        "modelSelection": {"mode": "all"},
                        "authPolicy": {"source": "provider_config"}
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        db.set_current_provider("codex", &router.id)
            .expect("activate router");
        write_codex_live_config_atomic(Some(
            "model = \"gpt-6.1-sol\"\nmodel_provider = \"codex_model_router_v2\"\n\
             web_search = \"cached\"\n\n[model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed live router config");
        seed_codex_models_cache(json!([]));

        for enabled in [false, true, false, true] {
            router.settings_config["hostedTools"] = json!({"webSearch": {"enabled": enabled}});
            crate::codex_multirouter::mutation::apply_codex_provider_mutation(&db, router.clone())
                .expect("save and publish active router toggle");
            let saved = db
                .get_provider_by_id(&router.id, "codex")
                .unwrap()
                .expect("saved router");
            assert_eq!(
                saved.settings_config["hostedTools"]["webSearch"]["enabled"],
                enabled
            );
            let config: toml::Value =
                toml::from_str(&read_codex_config_text().expect("live config")).unwrap();
            assert_eq!(
                config["web_search"].as_str(),
                Some(if enabled { "live" } else { "disabled" })
            );
        }
    }

    #[test]
    #[serial]
    fn router_presentation_and_declared_effort_survive_catalog_cache_republication() {
        let _guard = TestHomeGuard::new();
        write_codex_live_config_atomic(Some(
            "model = \"parity-model\"\nmodel_provider = \"codex_model_router_v2\"\n\
             model_reasoning_effort = \"low\"\n\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
        ))
        .expect("seed router config");
        seed_codex_models_cache(json!([{
            "slug": "parity-model", "display_name": "Original official",
            "default_reasoning_level": "low",
            "supported_reasoning_levels": [{"effort": "low"}, {"effort": "high"}]
        }]));
        let settings = json!({
            "modelCatalog": {
                "displayNameStyle": "model-provider", "defaultReasoningEffort": "high",
                "models": [{
                    "model": "parity-model", "providerName": "OpenRouter",
                    "displayName": "Friendly", "reasoning": {
                        "schemaVersion": 2, "supportStatus": "confirmed_supported",
                        "controlKind": "graded", "supportedEfforts": ["low", "high"],
                        "defaultEffort": "low", "disableAllowed": false,
                        "upstream": {"format": "string", "parameter": "reasoning_effort"}
                    }
                }]
            },
            "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
            "codexRoutingProjection": {"dependencyFingerprint": "presentation"}
        });
        for _ in 0..2 {
            let readback = publish_codex_multirouter_projection(&settings).expect("publish");
            assert!(
                readback.catalog_verified && readback.config_verified && readback.cache_verified
            );
            let catalog: Value = read_json_file(&get_codex_model_catalog_path()).expect("catalog");
            let cache: Value = read_json_file(&get_codex_models_cache_path()).expect("cache");
            for output in [catalog, cache] {
                let model = output["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|model| codex_model_stable_id(model).as_deref() == Some("parity-model"))
                    .expect("routed model");
                assert_eq!(model["display_name"], "Friendly · ORter");
                assert_eq!(model["default_reasoning_level"], "high");
                assert_eq!(
                    model["supported_reasoning_levels"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|level| level["effort"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    vec!["low", "high"],
                    "preference must not fabricate supported tiers"
                );
            }
            let config = read_codex_config_text()
                .expect("config")
                .parse::<DocumentMut>()
                .unwrap();
            assert_eq!(config["model"].as_str(), Some("parity-model"));
            assert_eq!(config["model_reasoning_effort"].as_str(), Some("high"));
        }
        let original: Value =
            read_json_file(&get_codex_models_cache_backup_path()).expect("official backup");
        assert_eq!(original["models"][0]["display_name"], "Original official");
        assert_eq!(original["models"][0]["default_reasoning_level"], "low");
    }

    #[test]
    #[serial]
    fn router_main_effort_does_not_replace_subagent_model_default() {
        let _home = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let model = "bounded-worker";
        let target = Provider::with_id(
            "source".into(),
            "OpenRouter".into(),
            json!({
                "baseUrl": "https://openrouter.ai/api/v1", "apiFormat": "openai_responses",
                "modelCatalog": {"models": [{"model": model, "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": "graded", "supportedEfforts": ["low", "high", "max"],
                    "defaultEffort": "low", "disableAllowed": false,
                    "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort"},
                    "source": "user"
                }}]}
            }),
            None,
        );
        let mut profile = codex_subagent_profile_status_profile(model, true);
        profile["reasoning"] = json!({"policy": "model_default"});
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2, "enabled": true, "subagentVersion": "v2",
                "defaultReasoningEffort": "high",
                "subagentReasoningEffort": "profile",
                "subagentV2": {"schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {
                    model: profile
                }},
                "routes": [{"id": "source-all", "enabled": true, "targetProviderId": "source",
                    "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}}]
            }}),
            None,
        );
        db.save_provider("codex", &target).expect("save source");
        db.save_provider("codex", &router).expect("save router");
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                .expect("compile main and Sub-Agent defaults independently");
        let settings = &artifact.projection_settings;
        assert_eq!(settings["modelCatalog"]["defaultReasoningEffort"], "high");
        assert_eq!(
            settings["modelCatalog"]["models"][0]["reasoning"]["defaultEffort"],
            "low"
        );
        let reasoning = compiled_reasoning_for_projection(settings, &artifact).unwrap();
        let config = format!(
            "model = \"{model}\"\nmodel_provider = \"codex_model_router_v2\"\n\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        );
        let source_models = CatalogModelIndex::new(settings);
        let specs = codex_catalog_model_specs_with_compiled_reasoning(
            settings,
            &source_models,
            &config,
            Some(&reasoning),
        );
        let context = codex_provider_classification_context(&db).unwrap();
        let compiled = compile_configured_codex_subagent_roles(
            settings,
            &specs,
            CodexSubagentVersion::V2,
            Some(&context),
        )
        .unwrap()
        .expect("configured Sub-Agent profile");
        assert_eq!(compiled.output.generated_roles.len(), 1);
        let role = &compiled.output.generated_roles[0];
        assert_eq!(role.effort, Some(SubagentReasoningEffort::Low));
        let prepared = prepare_codex_config_text_with_model_catalog_and_projection_artifact(
            settings,
            &config,
            CodexCatalogToolProfile::NativeResponses,
            Some(&context),
            &artifact,
        )
        .expect("materialize main high and Sub-Agent native low");
        let document = prepared.parse::<DocumentMut>().unwrap();
        assert_eq!(document["model_reasoning_effort"].as_str(), Some("high"));
        assert!(document["developer_instructions"]
            .as_str()
            .unwrap()
            .contains(&format!(
                "Reasoning for `{}` is pinned to `low`",
                role.effective_role_name
            )));
        let role_text = fs::read_to_string(
            get_codex_agents_dir().join(format!("{}.toml", role.effective_role_name)),
        )
        .expect("read generated Sub-Agent role");
        let role_document = role_text.parse::<DocumentMut>().unwrap();
        assert_eq!(
            role_document["model_reasoning_effort"].as_str(),
            Some("low")
        );
        let catalog: Value = read_json_file(&get_codex_model_catalog_path()).unwrap();
        assert_eq!(catalog["models"][0]["defaultReasoningEffort"], "high");
    }

    #[test]
    #[serial]
    fn codex_subagent_reasoning_override_projection_keeps_parent_and_native_defaults_independent() {
        let _home = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let model = "bounded-worker";
        let source = Provider::with_id(
            "source".into(),
            "Source".into(),
            json!({
                "baseUrl": "https://example.invalid/v1", "apiFormat": "openai_responses",
                "modelCatalog": {"models": [{"model": model, "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_supported",
                    "controlKind": "graded", "supportedEfforts": ["low", "high", "max"],
                    "defaultEffort": "low", "disableAllowed": false,
                    "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort"},
                    "source": "user"
                }}]}
            }),
            None,
        );
        let mut profile = codex_subagent_profile_status_profile(model, true);
        profile["reasoning"] = json!({"policy": "model_default"});
        let original_profile = profile.clone();
        let mut router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2, "enabled": true, "subagentVersion": "v2",
                "defaultReasoningEffort": "max",
                "subagentV2": {"schemaVersion": 2, "selectionPolicy": "balanced", "profiles": {model: profile}},
                "routes": [{"id": "source-all", "enabled": true, "targetProviderId": "source",
                    "modelSelection": {"mode": "all"}, "authPolicy": {"source": "provider_config"}}]
            }}),
            None,
        );
        db.save_provider("codex", &source).unwrap();
        let config = format!(
            "model = \"{model}\"\nmodel_provider = \"codex_model_router_v2\"\n\n\
             [model_providers.codex_model_router_v2]\n\
             base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
        );
        for (selection, expected) in [
            (None, "high"),
            (Some("high"), "high"),
            (Some("max"), "max"),
            (Some("profile"), "low"),
        ] {
            let routing = router.settings_config["codexRouting"]
                .as_object_mut()
                .unwrap();
            if let Some(selection) = selection {
                routing.insert("subagentReasoningEffort".into(), json!(selection));
            } else {
                routing.remove("subagentReasoningEffort");
            }
            db.save_provider("codex", &router).unwrap();
            let artifact =
                crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                    .unwrap();
            let settings = &artifact.projection_settings;
            assert_eq!(
                settings["modelCatalog"]["models"][0]["reasoning"]["defaultEffort"],
                "low"
            );
            let context = codex_provider_classification_context(&db).unwrap();
            let prepared = prepare_codex_config_text_with_model_catalog_and_projection_artifact(
                settings,
                &config,
                CodexCatalogToolProfile::NativeResponses,
                Some(&context),
                &artifact,
            )
            .unwrap();
            let document: toml::Value = prepared.parse().unwrap();
            assert_eq!(document["model_reasoning_effort"].as_str(), Some("max"));
            let verification = verify_codex_subagent_role_files(settings, Some(&context)).unwrap();
            assert_eq!(verification.len(), 1);
            assert!(verification[0].exists && verification[0].content_matches);
            let role_document: toml::Value = fs::read_to_string(&verification[0].path)
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(
                role_document["model_reasoning_effort"].as_str(),
                Some(expected)
            );
            assert_eq!(
                router.settings_config["codexRouting"]["subagentV2"]["profiles"][model],
                original_profile
            );
        }
    }

    #[test]
    #[serial]
    fn router_projection_clears_stale_top_model_effort_without_a_valid_override() {
        let _home = TestHomeGuard::new();
        let capability = serde_json::to_value(deepseek_reasoning_capability()).unwrap();
        for (requested, reasoning) in [
            (Value::Null, capability.clone()),
            (json!("xhigh"), capability),
            (
                json!("max"),
                json!({
                    "schemaVersion": 2, "supportStatus": "confirmed_unsupported",
                    "controlKind": "none", "supportedEfforts": [],
                    "disableAllowed": false,
                    "upstream": {"format": "string", "parameter": "reasoning_effort"}
                }),
            ),
        ] {
            let mut settings = json!({
                "modelCatalog": {"models": [{
                    "model": "bounded-top", "reasoning": reasoning
                }]},
                "codexRouting": {"schemaVersion": 2, "enabled": true, "routes": []},
                "codexRoutingProjection": {"dependencyFingerprint": "bounded-default"}
            });
            if !requested.is_null() {
                settings["modelCatalog"]["defaultReasoningEffort"] = requested.clone();
            }
            let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings,
                "model = \"bounded-top\"\nmodel_provider = \"codex_model_router_v2\"\n\
                 model_reasoning_effort = \"max\"\n\n\
                 [model_providers.codex_model_router_v2]\n\
                 base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n",
                CodexCatalogToolProfile::NativeResponses,
            )
            .expect("project current top model without a valid router effort override");
            let document = prepared.parse::<DocumentMut>().unwrap();
            assert!(
                document.get("model_reasoning_effort").is_none(),
                "stale max must not survive an absent/unsupported top-model override: {requested}"
            );
        }
    }

    #[test]
    #[serial]
    fn router_effort_cleanup_preserves_effort_outside_the_current_top_model() {
        let _home = TestHomeGuard::new();
        for (compiled_router, selected_model) in [(false, "bounded-top"), (true, "selected-second")]
        {
            let mut settings = json!({"modelCatalog": {"models": [
                {"model": "bounded-top"}, {"model": "selected-second"}
            ]}});
            if compiled_router {
                settings["codexRoutingProjection"] =
                    json!({"dependencyFingerprint": "bounded-default"});
                settings["codexRouting"] =
                    json!({"schemaVersion": 2, "enabled": true, "routes": []});
            }
            let provider = if compiled_router {
                "codex_model_router_v2"
            } else {
                "custom"
            };
            let config = format!(
                "model = \"{selected_model}\"\nmodel_provider = \"{provider}\"\n\
                 model_reasoning_effort = \"high\"\n\n\
                 [model_providers.{provider}]\n\
                 base_url = \"http://127.0.0.1:15721/v1\"\nwire_api = \"responses\"\n"
            );
            let prepared = prepare_codex_config_text_with_model_catalog_without_provider_context(
                &settings,
                &config,
                CodexCatalogToolProfile::NativeResponses,
            )
            .expect("preserve reasoning owned by a standalone/other selected model");
            let document = prepared.parse::<DocumentMut>().unwrap();
            assert_eq!(document["model_reasoning_effort"].as_str(), Some("high"));
        }
    }

    #[test]
    #[serial]
    fn compiled_sublyx_api_effort_projection_preserves_sol_picker_contract() {
        let _home = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let base_url = "https://api.sublyx.org/v1";
        let upstream_model = "gpt-6.1-sol";
        let mut api_reasoning = crate::reasoning_capabilities::provider_metadata::
            provider_reasoning_capability_from_model_entry(
                &json!({
                    "id": upstream_model,
                    "effort": {
                        "supported_levels": ["low", "medium", "high", "xhigh", "max"],
                        "default_level": "medium",
                        "mandatory": true
                    }
                }),
                false,
            )
            .expect("Sublyx API effort metadata is canonical");
        let api_scope =
            crate::reasoning_capabilities::reasoning_evidence_scope(base_url, upstream_model)
                .expect("safe Sublyx transport identity");
        api_reasoning.evidence_scope = Some(api_scope.clone());
        let api_reasoning = serde_json::to_value(api_reasoning).expect("serialize API capability");
        assert_eq!(api_reasoning["upstream"]["format"], "string");
        assert_eq!(api_reasoning["upstream"]["parameter"], "reasoning_effort");

        let sublyx = Provider::with_id(
            "sublyx".into(),
            "Sublyx".into(),
            json!({
                "baseUrl": base_url,
                "apiFormat": "openai_responses",
                "modelCatalog": {"models": [{
                    "model": "gpt-6.1-sol-sublyx",
                    "upstreamModel": upstream_model,
                    "reasoning": api_reasoning
                }]}
            }),
            None,
        );
        let router = Provider::with_id(
            "router".into(),
            "MultiRouter".into(),
            json!({"codexRouting": {
                "schemaVersion": 2,
                "enabled": true,
                "defaultRouteId": "sublyx-route",
                "routes": [{
                    "id": "sublyx-route", "enabled": true,
                    "targetProviderId": "sublyx",
                    "modelSelection": {"mode": "all"},
                    "authPolicy": {"source": "provider_config"}
                }]
            }}),
            None,
        );
        db.save_provider("codex", &sublyx).expect("save source");
        db.save_provider("codex", &router).expect("save router");
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                .expect("compile current Provider-owned projection");
        let projected_reasoning =
            artifact.projection_settings["modelCatalog"]["models"][0]["reasoning"].clone();
        assert_eq!(projected_reasoning["source"], "detection");
        assert_eq!(projected_reasoning["providerKey"], "sublyx");
        assert_eq!(projected_reasoning["evidenceScope"], json!(api_scope));
        assert_eq!(projected_reasoning["defaultEffort"], "medium");
        assert_eq!(projected_reasoning["disableAllowed"], false);
        assert_eq!(
            projected_reasoning["supportedEfforts"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        // Generic /models effort metadata does not attest a Sublyx wire
        // protocol. Its maintained Responses contract owns that translation;
        // do not revive the old Chat-style reasoning_effort field or drop Max.
        assert_eq!(
            projected_reasoning["upstream"]["format"],
            "reasoning_object"
        );
        assert_eq!(
            projected_reasoning["upstream"]["parameter"],
            "reasoning.effort"
        );
        assert_eq!(projected_reasoning["upstream"]["effortMap"]["max"], "max");
        assert_eq!(
            projected_reasoning["codexUltraOrchestration"],
            json!({"enabled": true, "providerEffort": "max"})
        );
        let request_capability =
            crate::reasoning_capabilities::resolve_codex_model_capability_with_library(
                &sublyx,
                "gpt-6.1-sol-sublyx",
                None,
                None,
            )
            .capability
            .expect("request path resolves the same current provider metadata");
        assert_eq!(
            projected_reasoning,
            serde_json::to_value(request_capability).unwrap(),
            "compiler and request translation must share the normalized native contract"
        );

        let mut stale_artifact = artifact.clone();
        stale_artifact.dependency_fingerprint = "stale-artifact".into();
        let stale_error =
            compiled_reasoning_for_projection(&stale_artifact.projection_settings, &stale_artifact)
                .expect_err("stale compiler identity must fail closed");
        assert!(stale_error
            .to_string()
            .contains("dependency identity is stale"));
        let mut mismatched_artifact = artifact.clone();
        mismatched_artifact.projection_settings["modelCatalog"]["models"][0]["upstreamModel"] =
            json!("gpt-6.1-sol-mismatch");
        let mismatch_error = compiled_reasoning_for_projection(
            &mismatched_artifact.projection_settings,
            &mismatched_artifact,
        )
        .expect_err("mismatched upstream identity must fail closed");
        assert!(mismatch_error
            .to_string()
            .contains("model evidence differs from projection"));

        write_codex_live_config_atomic(Some(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        ))
        .expect("seed live router config");
        seed_codex_models_cache(json!([]));
        let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
            .expect("publish compiled projection");
        assert!(read_back.catalog_verified && read_back.cache_verified);
        let catalog: Value =
            read_json_file(&get_codex_model_catalog_path()).expect("read published picker catalog");
        let sol = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["slug"] == "gpt-6.1-sol-sublyx")
            .expect("Sol visible in picker");
        assert_eq!(sol["default_reasoning_level"], "medium");
        let levels = sol["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(levels, ["low", "medium", "high", "xhigh", "max", "ultra"]);
        let desktop_levels = sol["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["reasoningEffort"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(desktop_levels, levels);
    }
    #[test]
    #[serial]
    fn compiled_unknown_reasoning_does_not_inherit_same_slug_official_picker_tiers() {
        let _home = TestHomeGuard::new();
        let db = crate::database::Database::memory().expect("memory database");
        let model = "shared-provider-model";
        seed_codex_models_cache(json!([{
            "slug": model,
            "default_reasoning_level": "max",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "max"}, {"effort": "ultra"}
            ],
            "defaultReasoningEffort": "max",
            "supportedReasoningEfforts": [
                {"reasoningEffort": "low"}, {"reasoningEffort": "max"},
                {"reasoningEffort": "ultra"}
            ]
        }]));
        let target = Provider::with_id(
            "openrouter".into(),
            "OpenRouter".into(),
            json!({
                "baseUrl": "https://openrouter.ai/api/v1",
                "apiFormat": "openai_responses",
                "modelCatalog": {"models": [{"model": model}]}
            }),
            None,
        );
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {
                "schemaVersion": 2,
                "enabled": true,
                "routes": [{
                    "id": "openrouter-all", "enabled": true,
                    "targetProviderId": "openrouter",
                    "modelSelection": {"mode": "all"},
                    "authPolicy": {"source": "provider_config"}
                }]
            }}),
            None,
        );
        db.save_provider("codex", &target).expect("save source");
        db.save_provider("codex", &router).expect("save router");
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, "router")
                .expect("compile provider-owned Unknown reasoning");
        let summary = &artifact.compiled.model_catalog[0].capability_summary;
        assert_eq!(summary.reasoning_source, "unknown");
        assert!(summary.reasoning.is_none());
        let compiled = compiled_reasoning_for_projection(&artifact.projection_settings, &artifact)
            .expect("validated compiler capabilities");
        assert_eq!(compiled.get(model), Some(&None));
        write_codex_live_config_atomic(Some(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        ))
        .expect("seed live router config");

        for _ in 0..2 {
            let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
                .expect("publish compiled Unknown without official tier enrichment");
            assert!(
                read_back.catalog_verified && read_back.config_verified && read_back.cache_verified
            );
            let catalog: Value =
                read_json_file(&get_codex_model_catalog_path()).expect("read picker catalog");
            let cache: Value =
                read_json_file(&get_codex_models_cache_path()).expect("read picker cache");
            for output in [catalog, cache] {
                let row = output["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| codex_model_stable_id(row).as_deref() == Some(model))
                    .expect("compiled model remains visible");
                assert_eq!(row["supported_reasoning_levels"], json!([]));
                assert_eq!(row["supportedReasoningEfforts"], json!([]));
                assert!(row.get("default_reasoning_level").is_none());
                assert!(row.get("defaultReasoningEffort").is_none());
                assert!(row.get("reasoning").is_none_or(Value::is_null));
            }
            let read_back = read_back_codex_multirouter_projection_for_database(&db, &artifact)
                .expect("readback retains compiler-owned Unknown");
            assert!(
                read_back.catalog_verified && read_back.config_verified && read_back.cache_verified
            );
        }
    }

    #[test]
    #[serial]
    fn database_projection_publish_uses_provider_catalog_for_mode_all_agent_roles() {
        use crate::codex_multirouter::projection::{
            inspect_codex_multirouter_projection, ProjectionState,
        };
        use crate::database::Database;

        let _guard = TestHomeGuard::new();
        let db = Database::memory().expect("memory database");
        let target = Provider::with_id(
            "inspect-kimi-source".to_string(),
            "Kimi".to_string(),
            json!({
                "base_url": "https://kimi.example/v1",
                "modelCatalog": {"models": [{"model": "k3"}]}
            }),
            None,
        );
        db.save_provider("codex", &target)
            .expect("save target provider");
        write_codex_live_config_atomic(Some(
            r#"model_provider = "codex_model_router_v2"

[model_providers.codex_model_router_v2]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#,
        ))
        .expect("seed live config");
        seed_codex_models_cache(json!([]));
        let settings = json!({
            "modelCatalog": {"models": [{
                "model": "k3",
                "upstreamModel": "k3",
                "contextWindow": 262144,
                "inputModalities": ["text"]
            }]},
            "codexRouting": {
                "schemaVersion": 2,
                "enabled": true,
                "subagentVersion": "v2",
                "subagentV2": {"schemaVersion": 1, "profiles": {"k3": {
                    "model": "k3",
                    "enabled": true,
                    "questionnaire": {
                        "taskStrengths": ["testing"],
                        "optimization": "speed",
                        "writeScope": "read_only",
                        "preference": "eligible",
                        "reasoningEffort": "auto"
                    }
                }}},
                "routes": [{
                    "id": "kimi-all",
                    "enabled": true,
                    "targetProviderId": "inspect-kimi-source",
                    "modelSelection": {"mode": "all"},
                    "matchPrefixes": [],
                    "authPolicy": {"source": "provider_config"}
                }]
            },
            "codexRoutingProjection": {
                "dependencyFingerprint": "mode-all-provider-context"
            }
        });

        let router = Provider::with_id(
            "inspect-kimi-router".into(),
            "Router".into(),
            settings,
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        db.set_current_provider("codex", &router.id)
            .expect("activate Router in the test database");
        let artifact =
            crate::codex_multirouter::projection::build_projection_artifact(&db, &router.id)
                .expect("compile provider projection");
        let read_back = publish_codex_multirouter_projection_for_database(&db, &artifact)
            .expect("publish projection with Provider context");

        assert!(read_back.agent_files_verified);
        let role_path = get_codex_agents_dir().join("k3.toml");
        assert!(
            role_path.exists(),
            "mode=all target model must generate a managed Agent role"
        );
        let role = std::fs::read_to_string(&role_path).expect("read managed Agent role");
        assert!(role.contains("model = \"k3\""));

        let inspect = || {
            let before = Database::codex_provider_list_read_count();
            let status = inspect_codex_multirouter_projection(&db, &router.id)
                .expect("inspect active projection");
            assert_eq!(Database::codex_provider_list_read_count() - before, 1);
            status
        };
        assert_eq!(inspect().state, ProjectionState::Ready);
        assert_eq!(inspect().state, ProjectionState::Ready);

        std::fs::remove_file(role_path).expect("simulate external Agent file deletion");
        let drift = inspect();
        assert_eq!(drift.state, ProjectionState::Pending);
        assert_eq!(
            drift.last_error_code.as_deref(),
            Some("projection_live_drift")
        );
    }

    #[test]
    fn codex_catalog_route_include_selection_blocks_coarse_prefix_escape() {
        let route = json!({
            "id": "official",
            "enabled": true,
            "modelSelection": {
                "mode": "include",
                "models": ["gpt-5.6-sol", "gpt-5.6-luna"]
            },
            "matchPrefixes": ["gpt"]
        });

        assert!(!codex_catalog_route_matches_model(&route, "gpt-5.4"));
        assert!(codex_catalog_route_matches_model(&route, "gpt-5.6-sol"));

        let all = json!({
            "id": "official",
            "enabled": true,
            "modelSelection": { "mode": "all" },
            "matchPrefixes": ["gpt"]
        });
        assert!(codex_catalog_route_matches_model(&all, "gpt-5.4"));
    }

    #[test]
    fn official_catalog_refresh_requires_live_router_ownership() {
        let base = Path::new("C:/test/.codex");
        let router = "model_provider = \"codex_model_router_v2\"\n";
        let managed = format!("{router}model_catalog_json = \"cc-switch-model-catalog.json\"");
        let user_managed = format!("{router}model_catalog_json = \"my-models.json\"");

        for scope in [
            OfficialCatalogRefreshScope::Takeover,
            OfficialCatalogRefreshScope::ActiveRouter,
        ] {
            assert_eq!(scope.verify_live_config(&managed, base), Ok(()));
            assert_eq!(
                scope.verify_live_config(&user_managed, base),
                Err("catalog_not_cc_switch_owned")
            );
            for config in [
                "model_provider = \"openai\"\nmodel_catalog_json = \"cc-switch-model-catalog.json\"",
                "model_catalog_json = \"cc-switch-model-catalog.json\"",
            ] {
                assert_eq!(
                    scope.verify_live_config(config, base),
                    Err("provider_not_cc_switch_router")
                );
            }
        }
        assert_eq!(
            OfficialCatalogRefreshScope::Takeover.verify_live_config(router, base),
            Err("catalog_not_cc_switch_owned")
        );
        assert_eq!(
            OfficialCatalogRefreshScope::ActiveRouter.verify_live_config(router, base),
            Ok(())
        );

        let valid_marker = "# ccswitch-empty-model-catalog-revision: sha256-0000000000000000000000000000000000000000000000000000000000000000";
        for scope in [
            OfficialCatalogRefreshScope::Takeover,
            OfficialCatalogRefreshScope::ActiveRouter,
        ] {
            let marker_only = format!("{router}{valid_marker}");
            assert_eq!(scope.verify_live_config(&marker_only, base), Ok(()));
            let marker_with_external =
                format!("{router}model_catalog_json = \"user-models.json\"\n{valid_marker}");
            assert_eq!(
                scope.verify_live_config(&marker_with_external, base),
                Ok(()),
                "valid empty-catalog marker should preserve ownership despite an external pointer"
            );
            let malformed_marker = format!(
                "{router}model_catalog_json = \"user-models.json\"\n# ccswitch-empty-model-catalog-revision: sha256-not-a-digest"
            );
            assert_eq!(
                scope.verify_live_config(&malformed_marker, base),
                Err("catalog_not_cc_switch_owned")
            );
        }
    }

    #[test]
    fn catalog_cache_publish_rolls_back_both_outputs_when_cache_sync_fails() {
        let temp = tempfile::tempdir().expect("temp output directory");
        let catalog_path = temp.path().join("cc-switch-model-catalog.json");
        let cache_path = temp.path().join("models_cache.json");
        let backup_path = temp.path().join("models_cache.cc-switch-backup.json");
        std::fs::write(&catalog_path, b"old-catalog").expect("seed catalog");
        std::fs::write(&cache_path, b"old-cache").expect("seed cache");
        std::fs::write(&backup_path, b"old-backup").expect("seed backup");

        let error = publish_codex_catalog_and_models_cache_transactionally(
            &catalog_path,
            Some(&json!({"models": [{"slug": "fresh", "base_instructions": "fixture instructions"}]})),
            &cache_path,
            &backup_path,
            None,
            |_| {
                std::fs::write(&cache_path, b"new-cache-before-failure")
                    .expect("simulate cache write");
                std::fs::write(&backup_path, b"new-backup-before-failure")
                    .expect("simulate backup write");
                Err(AppError::Message("cache sync failed".to_string()))
            },
        )
        .expect_err("cache sync failure must roll back the catalog transaction");
        assert!(error.to_string().contains("cache sync failed"));
        assert_eq!(
            std::fs::read(&catalog_path).expect("restored catalog"),
            b"old-catalog"
        );
        assert_eq!(
            std::fs::read(&cache_path).expect("restored cache"),
            b"old-cache"
        );
        assert_eq!(
            std::fs::read(&backup_path).expect("restored backup"),
            b"old-backup"
        );
    }

    #[test]
    fn catalog_publish_rolls_back_when_toml_commit_fails_or_retries() {
        let temp = tempfile::tempdir().expect("temp output directory");
        let catalog_path = temp.path().join("cc-switch-model-catalog.json");
        let cache_path = temp.path().join("models_cache.json");
        let backup_path = temp.path().join("models_cache.cc-switch-backup.json");
        for path in [&catalog_path, &cache_path, &backup_path] {
            fs::write(path, b"committed bytes").unwrap();
        }
        let results = [
            Ok(false),
            Err(AppError::Config("config.toml commit failed".into())),
        ];
        for commit_result in results {
            let should_retry = commit_result.is_ok();
            let result = publish_codex_catalog_and_models_cache_transactionally(
                &catalog_path,
                Some(&json!({"models": []})),
                &cache_path,
                &backup_path,
                None,
                |_| {
                    let published: Value = read_json_file(&catalog_path).unwrap();
                    assert_eq!(published["models"], json!([]));
                    fs::write(&cache_path, b"uncommitted cache").unwrap();
                    fs::write(&backup_path, b"uncommitted backup").unwrap();
                    commit_result
                },
            );
            if should_retry {
                assert!(!result.unwrap());
            } else {
                assert!(result.unwrap_err().to_string().contains("commit failed"));
            }
            for path in [&catalog_path, &cache_path, &backup_path] {
                assert_eq!(fs::read(path).unwrap(), b"committed bytes");
            }
        }
    }

    #[test]
    #[serial]
    fn rejected_catalog_publication_restores_managed_and_legacy_role_files() {
        let _guard = TestHomeGuard::new();
        let settings = json!({
            "modelCatalog": { "models": [
                {"model": "qwen3.6", "contextWindow": 262144},
                {"model": "fresh-model"}
            ] },
        });
        let plan = plan_codex_config_with_model_catalog(
            &settings,
            "model = \"qwen3.6\"\n",
            CodexCatalogToolProfile::NativeResponses,
            None,
            None,
            CodexCatalogOwner::default(),
        )
        .expect("plan catalog publication");
        let catalog = plan.catalog.as_ref().expect("generated catalog");
        let qwen = catalog
            .specs
            .iter()
            .find(|spec| spec.model == "qwen3.6")
            .unwrap();
        let agents_dir = get_codex_agents_dir();
        fs::create_dir_all(&agents_dir).unwrap();
        let legacy_path = agents_dir.join("qwen-local.toml");
        let legacy = render_codex_managed_agent_toml("qwen-local", qwen)
            .replacen(&format!("{CC_SWITCH_MANAGED_AGENT_MARKER}\n"), "", 1)
            .replace(
                CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID,
                "codex_model_router",
            );
        fs::write(&legacy_path, &legacy).unwrap();
        assert!(codex_agent_file_is_legacy_cc_switch_role(
            &legacy_path,
            qwen
        ));
        let stale_path = agents_dir.join("stale.toml");
        let stale = render_codex_managed_agent_toml("stale", qwen);
        fs::write(&stale_path, &stale).unwrap();
        let created_path = agents_dir.join("fresh-model.toml");
        let user_path = agents_dir.join("user-role.toml");
        let user = "name = \"user-role\"\nmodel = \"user-choice\"\n";
        fs::write(&user_path, user).unwrap();
        let commit_results = [
            Ok(false),
            Err(AppError::Config("fixture commit failure".into())),
        ];
        for commit_result in commit_results {
            let should_retry = commit_result.is_ok();
            let result =
                publish_prepared_codex_catalog(Some(catalog), &settings, None, None, || {
                    assert!(codex_agent_file_is_cc_switch_managed(&legacy_path));
                    assert!(codex_agent_file_is_cc_switch_managed(&created_path));
                    assert!(!stale_path.exists());
                    commit_result
                });
            if should_retry {
                assert!(!result.unwrap());
            } else {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("fixture commit failure"));
            }
            assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy);
            assert_eq!(fs::read_to_string(&stale_path).unwrap(), stale);
            assert!(!created_path.exists());
            assert_eq!(fs::read_to_string(&user_path).unwrap(), user);
        }
        let conflict = publish_prepared_codex_catalog(Some(catalog), &settings, None, None, || {
            fs::write(&created_path, user).unwrap();
            Ok(false)
        })
        .expect_err("report the concurrent edit");
        assert!(conflict
            .to_string()
            .contains("Codex agent role changed during publication"));
        assert_eq!(fs::read_to_string(&created_path).unwrap(), user);
        assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy);
        assert_eq!(fs::read_to_string(&stale_path).unwrap(), stale);
    }

    fn desktop_reasoning_efforts(text: &str) -> Vec<String> {
        let parsed: toml::Value = toml::from_str(text).expect("parse config");
        parsed["desktop"]["enabled-reasoning-efforts"]
            .as_array()
            .expect("effort list")
            .iter()
            .map(|value| value.as_str().expect("effort").to_string())
            .collect()
    }

    #[test]
    fn managed_live_write_keeps_max_in_codex_desktop_reasoning_efforts() {
        let floor = [
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ];
        let live = "model = \"old\"\n[desktop]\ncomposerPlainTextMode = true\n";
        let provider = "model = \"glm-5.4\"\nmodel_provider = \"relay\"\n";

        let merged = merge_codex_provider_config_texts(live, provider).expect("merge config");

        assert_eq!(desktop_reasoning_efforts(&merged), floor);
        assert_eq!(
            merged.parse::<toml::Value>().expect("parse merged")["desktop"]
                ["composerPlainTextMode"]
                .as_bool(),
            Some(true),
            "existing desktop settings must survive"
        );

        let fresh = merge_codex_provider_config_texts("model = \"old\"\n", provider)
            .expect("merge without a desktop table");

        assert_eq!(desktop_reasoning_efforts(&fresh), floor);
    }

    #[test]
    fn codex_desktop_reasoning_efforts_repair_preserves_user_entries_and_is_idempotent() {
        let floor = [
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ];
        let codex_default =
            "[desktop]\nenabled-reasoning-efforts = [\"low\", \"medium\", \"high\", \"xhigh\", \"ultra\"]\n";

        assert!(!codex_desktop_reasoning_efforts_complete(codex_default));

        let repaired = ensure_codex_desktop_reasoning_efforts(codex_default).expect("repair");

        assert_eq!(
            desktop_reasoning_efforts(&repaired),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "ultra",
                "max",
                "persistent"
            ]
        );
        assert!(codex_desktop_reasoning_efforts_complete(&repaired));
        assert_eq!(
            ensure_codex_desktop_reasoning_efforts(&repaired).expect("idempotent"),
            repaired
        );

        let custom =
            "[desktop]\nenabled-reasoning-efforts = [\"none\", \"high\", \"max\", \"ultra\"]\n";

        let repaired = ensure_codex_desktop_reasoning_efforts(custom).expect("repair custom");

        assert_eq!(
            desktop_reasoning_efforts(&repaired),
            [
                "none",
                "high",
                "max",
                "ultra",
                "low",
                "medium",
                "xhigh",
                "persistent"
            ]
        );

        let malformed = "[desktop]\nenabled-reasoning-efforts = \"high\"\n";

        let repaired = ensure_codex_desktop_reasoning_efforts(malformed).expect("repair malformed");

        assert_eq!(desktop_reasoning_efforts(&repaired), floor);
    }
