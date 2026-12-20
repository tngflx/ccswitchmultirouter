use std::collections::HashMap;

use http::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use serde_json::{json, Value};

use crate::protocol_compatibility::{HistoryReplay, ToolSchemaDialect};
use crate::provider::{LocalProxyRequestOverrides, Provider, ProviderMeta};

use super::codex_request::{
    CodexRequestOptions, CodexRequestTransport, CodexThirdPartyRequestPolicy,
};

fn third_party_provider(api_format: &str) -> Provider {
    let mut provider = Provider::with_id(
        "third-party-provider".to_string(),
        "Third Party".to_string(),
        json!({
            "auth": {"OPENAI_API_KEY": "request-policy-secret"},
            "config": format!(r#"model = "visible-model"
model_provider = "third-party"
[model_providers.third-party]
base_url = "https://gateway.example/custom/v1"
wire_api = "{}"
"#, if api_format == "openai_chat" { "chat" } else { "responses" }),
            "apiFormat": api_format,
            "modelCatalog": {"models": [{
                "model": "visible-model",
                "upstreamModel": "upstream/model-v2",
                "apiFormat": api_format,
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "xhigh"],
                    "defaultEffort": "medium",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "string",
                        "parameter": "reasoning_effort",
                        "effortMap": {
                            "low": "low",
                            "medium": "medium",
                            "high": "xhigh",
                            "xhigh": "xhigh",
                            "max": "xhigh"
                        }
                    },
                    "outputFormat": "reasoning_content"
                }
            }]}
        }),
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some(api_format.to_string()),
        custom_user_agent: Some("CCSM-Contract/2".to_string()),
        local_proxy_request_overrides: Some(LocalProxyRequestOverrides {
            headers: HashMap::from([
                ("X-Provider-Policy".to_string(), "enabled".to_string()),
                ("Authorization".to_string(), "Bearer forbidden".to_string()),
                ("Content-Type".to_string(), "text/plain".to_string()),
            ]),
            body: Some(json!({
                "metadata": {"probePolicy": "shared"},
                "stream": false
            })),
        }),
        ..ProviderMeta::default()
    });
    provider
}

fn moonshot_chat_provider() -> Provider {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["base_url"] = json!("https://api.moonshot.cn/v1");
    provider.settings_config["config"] = json!(
        r#"model = "visible-model"
model_provider = "moonshot"
[model_providers.moonshot]
base_url = "https://api.moonshot.cn/v1"
wire_api = "chat"
"#
    );
    provider
}

fn logical_request() -> Value {
    json!({
        "model": "visible-model",
        "input": [{
            "role": "user",
            "content": [{"type": "input_text", "text": "contract probe"}]
        }],
        "reasoning": {"effort": "high", "summary": "auto"},
        "max_output_tokens": 128,
        "stream": true,
        "_privateProbeField": "must-not-leak"
    })
}

fn repeated_namespace_request() -> Value {
    let function = |name: &str| {
        json!({"type":"function", "name":name,
        "parameters":{"type":"object", "properties":{}}, "strict":false})
    };
    let mut body = logical_request();
    body["input"] = json!([
        {"type":"tool_search_call", "call_id":"search_1", "status":"completed",
            "execution":"client", "arguments":{"query":"first"}},
        {"type":"tool_search_output", "call_id":"search_1", "status":"completed",
            "execution":"client", "tools":[{"type":"namespace", "name":"mcp__hindsight",
                "description":"Memory tools", "tools":[function("search")]}]},
        {"type":"tool_search_call", "call_id":"search_2", "status":"completed",
            "execution":"client", "arguments":{"query":"second"}},
        {"type":"tool_search_output", "call_id":"search_2", "status":"completed",
            "execution":"client", "tools":[{"type":"namespace", "name":"mcp__hindsight",
                "description":"Memory tools", "tools":[function("search"), function("read")]}]},
        {"role":"user", "content":"Reply OK"}
    ]);
    body
}

#[test]
fn namespace_consolidation_is_shared_by_runtime_and_probe_preparation() {
    for base_url in [
        "https://opencode.ai/zen/go/v1",
        "https://api.deepseek.com/v1",
    ] {
        let mut provider = third_party_provider("openai_responses");
        provider.settings_config["base_url"] = json!(base_url);
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let options = CodexRequestOptions::default();
        let logical = repeated_namespace_request();
        let runtime_protocol = policy
            .prepare_protocol_body(CodexRequestTransport::Responses, logical.clone(), &options)
            .unwrap();
        assert_eq!(
            runtime_protocol["input"][1]["tools"][0]["tools"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(runtime_protocol["input"][3]["tools"], json!([]));
        assert_eq!(runtime_protocol["input"][3]["call_id"], "search_2");
        assert_eq!(runtime_protocol["input"].as_array().unwrap().len(), 5);
        let runtime = policy
            .finalize_body(CodexRequestTransport::Responses, runtime_protocol, &options)
            .unwrap();
        let probe = policy
            .prepare(CodexRequestTransport::Responses, logical, options)
            .unwrap();
        assert_eq!(runtime, probe.body);
    }
}

#[test]
fn namespace_consolidation_does_not_change_other_native_gateways() {
    let policy =
        CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses")).unwrap();
    let logical = repeated_namespace_request();
    let prepared = policy
        .prepare_protocol_body(
            CodexRequestTransport::Responses,
            logical.clone(),
            &CodexRequestOptions::default(),
        )
        .unwrap();
    assert_eq!(prepared["input"], logical["input"]);
}

#[test]
fn request_preparation_preserves_missing_catalog_identity_passthrough() {
    for (api_format, transport) in [
        ("openai_chat", CodexRequestTransport::ChatCompletions),
        ("openai_responses", CodexRequestTransport::Responses),
    ] {
        let base_provider = third_party_provider(api_format);
        for (case, catalog) in [
            ("absent catalog", None),
            ("malformed catalog", Some(json!({"models": "invalid"}))),
            ("valid empty catalog", Some(json!({"models": []}))),
            (
                "unknown model in populated catalog",
                Some(base_provider.settings_config["modelCatalog"].clone()),
            ),
        ] {
            let mut provider = base_provider.clone();
            if let Some(catalog) = catalog {
                provider.settings_config["modelCatalog"] = catalog;
            } else {
                provider
                    .settings_config
                    .as_object_mut()
                    .expect("provider settings object")
                    .remove("modelCatalog");
            }
            let policy = CodexThirdPartyRequestPolicy::compile(&provider)
                .expect("compile provider without a known requested catalog identity");
            let mut logical = logical_request();
            logical["model"] = json!("genuinely-unlisted-model");

            assert!(
                policy
                    .prepare_protocol_body(transport, logical, &CodexRequestOptions::default())
                    .is_ok(),
                "{api_format}/{case}: a missing catalog identity must retain existing passthrough/default-mapping behavior"
            );
        }
    }
}
#[test]
fn request_preparation_rejects_disabled_and_ambiguous_catalog_identities() {
    let mut accepted_blocked_requests = Vec::new();
    for (api_format, transport) in [
        ("openai_chat", CodexRequestTransport::ChatCompletions),
        ("openai_responses", CodexRequestTransport::Responses),
    ] {
        let base_provider = third_party_provider(api_format);
        let original_row = base_provider.settings_config["modelCatalog"]["models"][0].clone();
        let mut disabled_row = original_row.clone();
        disabled_row["enabled"] = json!(false);
        disabled_row["aliases"] = json!(["disabled-alias"]);
        let mut first_row = original_row.clone();
        first_row["enabled"] = json!(true);
        first_row["aliases"] = json!(["shared-alias"]);
        let mut second_row = original_row;
        second_row["model"] = json!("second-public-model");
        second_row["upstreamModel"] = json!("second-wire-model");
        second_row["enabled"] = json!(true);
        second_row["aliases"] = json!(["shared-alias"]);

        for (case, models, request_models) in [
            (
                "disabled",
                json!([disabled_row]),
                vec!["visible-model", "disabled-alias"],
            ),
            (
                "ambiguous",
                json!([first_row, second_row]),
                vec!["shared-alias"],
            ),
        ] {
            let mut provider = base_provider.clone();
            provider.settings_config["modelCatalog"]["models"] = models;
            let policy = CodexThirdPartyRequestPolicy::compile(&provider)
                .expect("compile the provider without selecting a blocked model");
            for request_model in request_models {
                let mut logical = logical_request();
                logical["model"] = json!(request_model);
                if policy
                    .prepare_protocol_body(transport, logical, &CodexRequestOptions::default())
                    .is_ok()
                {
                    accepted_blocked_requests.push(format!("{api_format}/{case}/{request_model}"));
                }
            }
        }
    }

    assert!(
        accepted_blocked_requests.is_empty(),
        "request preparation must reject disabled public IDs, their aliases, and ambiguous aliases before dispatch; accepted: {}",
        accepted_blocked_requests.join(", ")
    );
}
#[test]
fn request_preparation_keeps_original_catalog_reasoning_when_wire_is_a_sibling_public_id() {
    for (api_format, transport, effort_pointer) in [
        (
            "openai_chat",
            CodexRequestTransport::ChatCompletions,
            "/reasoning_effort",
        ),
        (
            "openai_responses",
            CodexRequestTransport::Responses,
            "/reasoning/effort",
        ),
    ] {
        let mut provider = third_party_provider(api_format);
        let mut original_row = provider.settings_config["modelCatalog"]["models"][0].clone();
        original_row["aliases"] = json!(["request-alias"]);
        original_row["upstreamModel"] = json!("sibling-public-model");
        let mut sibling_row = original_row.clone();
        sibling_row["model"] = json!("sibling-public-model");
        sibling_row["aliases"] = json!([]);
        sibling_row["upstreamModel"] = json!("sibling-wire-model");
        sibling_row["reasoning"]["supportedEfforts"] = json!(["low"]);
        sibling_row["reasoning"]["defaultEffort"] = json!("low");
        sibling_row["reasoning"]["upstream"]["effortMap"] = json!({"high": "low"});
        provider.settings_config["modelCatalog"]["models"] = json!([original_row, sibling_row]);
        let policy = CodexThirdPartyRequestPolicy::compile(&provider)
            .expect("compile a provider with colliding public/wire identities");

        for request_model in ["visible-model", "request-alias"] {
            let mut logical = logical_request();
            logical["model"] = json!(request_model);
            let prepared = policy
                .prepare_protocol_body(transport, logical, &CodexRequestOptions::default())
                .expect("prepare the originally selected catalog row");

            assert_eq!(
                prepared["model"],
                json!("sibling-public-model"),
                "{api_format}: map {request_model} once, not through the sibling row"
            );
            assert_eq!(
                prepared.pointer(effort_pointer),
                Some(&json!("xhigh")),
                "{api_format}: {request_model} must keep its own high-to-xhigh contract"
            );
        }

        let mut sibling_request = logical_request();
        sibling_request["model"] = json!("sibling-public-model");
        let sibling_prepared = policy
            .prepare_protocol_body(transport, sibling_request, &CodexRequestOptions::default())
            .expect("prepare an explicitly selected sibling row");
        assert_eq!(sibling_prepared["model"], json!("sibling-wire-model"));
        assert_eq!(
            sibling_prepared.pointer(effort_pointer),
            Some(&json!("low"))
        );
    }
}
#[test]
fn namespace_consolidation_does_not_change_chat_conversion() {
    let provider = third_party_provider("openai_chat");
    let mut go = provider.clone();
    go.settings_config["base_url"] = json!("https://opencode.ai/zen/go/v1");
    let options = CodexRequestOptions::default();
    let prepare = |provider: &Provider| {
        CodexThirdPartyRequestPolicy::compile(provider)
            .unwrap()
            .prepare_protocol_body(
                CodexRequestTransport::ChatCompletions,
                repeated_namespace_request(),
                &options,
            )
            .unwrap()
    };
    assert_eq!(prepare(&provider), prepare(&go));
}

fn realistic_codex_tool_request() -> Value {
    json!({
        "model": "visible-model",
        "input": [
            {
                "type": "reasoning",
                "id": "rs_strict_replay",
                "summary": [{
                    "type": "summary_text",
                    "text": "Plan the next automation update."
                }],
                "encrypted_content": "opaque-official-replay"
            },
            {
                "role": "user",
                "content": [{"type": "input_text", "text": "update the automation"}]
            }
        ],
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "description": "Create or update an automation.",
            "parameters": {
                "type": "object",
                "properties": {
                    "destination": {
                        "$ref": "#/$defs/__schema20",
                        "type": "object",
                        "description": "Destination selected by the user."
                    },
                    "mode": {
                        "oneOf": [
                            {"const": "create"},
                            {"const": "update"}
                        ]
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "minLength": 1},
                        "minItems": 1,
                        "maxItems": 8
                    },
                    "metadata": {
                        "type": "object",
                        "properties": {
                            "trace": {
                                "type": "string",
                                "minLength": 2,
                                "maxLength": 64
                            },
                            "priority": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 10
                            }
                        }
                    }
                },
                "required": ["destination", "mode", "futureField"],
                "$defs": {
                    "__schema20": {
                        "type": "object",
                        "properties": {
                            "kind": {"enum": ["local", "thread"]},
                            "targetThreadId": {"type": ["string", "null"]}
                        },
                        "required": ["kind"]
                    }
                }
            }
        }],
        "stream": true,
        "max_output_tokens": 128
    })
}

#[test]
fn chat_request_policy_prepares_literal_production_wire_request() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_chat"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            logical_request(),
            CodexRequestOptions::default(),
        )
        .expect("prepare Chat request");

    assert_eq!(
        prepared.url,
        "https://gateway.example/custom/v1/chat/completions"
    );
    assert_eq!(
        prepared.headers[AUTHORIZATION],
        "Bearer request-policy-secret"
    );
    assert_eq!(prepared.headers[CONTENT_TYPE], "application/json");
    assert_eq!(prepared.headers[USER_AGENT], "CCSM-Contract/2");
    assert_eq!(prepared.headers["x-provider-policy"], "enabled");
    assert_ne!(prepared.headers[AUTHORIZATION], "Bearer forbidden");
    assert_eq!(prepared.body["model"], "upstream/model-v2");
    assert_eq!(prepared.body["reasoning_effort"], "xhigh");
    assert_eq!(prepared.body["max_tokens"], 128);
    assert_eq!(prepared.body["stream"], true);
    assert_eq!(prepared.body["metadata"]["probePolicy"], "shared");
    assert!(prepared.body.get("_privateProbeField").is_none());
}

#[test]
fn mimo_chat_request_policy_applies_minimal_compatibility_for_any_provider() {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["config"] = json!(
        r#"model = "mimo-v2.6-pro"
model_provider = "mimo-chat"
[model_providers.mimo-chat]
base_url = "https://chat.example.test/v1"
wire_api = "chat"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [{
            "model": "mimo-v2.6-pro",
            "reasoning": {
                "schemaVersion": 2,
                "supportStatus": "confirmed_supported",
                "controlKind": "boolean",
                "supportedEfforts": [],
                "disableAllowed": true,
                "upstream": {"format": "boolean", "parameter": "thinking"},
                "outputFormat": "reasoning_content"
            }
        }]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile MiMo Chat request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            json!({
                "model": "mimo-v2.6-pro",
                "input": [
                    {
                        "type": "reasoning",
                        "content": [{"type": "reasoning_text", "text": "Need to patch safely."}]
                    },
                    {
                        "type": "custom_tool_call",
                        "call_id": "call_patch",
                        "name": "apply_patch",
                        "input": "*** Begin Patch\n*** End Patch"
                    },
                    {
                        "type": "custom_tool_call_output",
                        "call_id": "call_patch",
                        "output": "patched"
                    },
                    {
                        "role": "user",
                        "content": [{"type": "input_text", "text": "continue"}]
                    }
                ],
                "tools": [{
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Apply a patch to files."
                }],
                "tool_choice": {"type": "custom", "name": "apply_patch"},
                "parallel_tool_calls": true,
                "reasoning": {"effort": "high"},
                "max_output_tokens": 128,
                "stream": true
            }),
            CodexRequestOptions::default(),
        )
        .expect("prepare MiMo Chat request");

    assert_eq!(prepared.body["model"], "mimo-v2.6-pro");
    assert_eq!(prepared.body["max_completion_tokens"], 128);
    assert!(prepared.body.get("max_tokens").is_none());
    assert_eq!(prepared.body["thinking"], json!({"type": "enabled"}));
    assert!(prepared.body.get("reasoning_effort").is_none());
    assert_eq!(prepared.body["tool_choice"], "auto");
    assert!(prepared.body.get("parallel_tool_calls").is_none());
    assert_eq!(prepared.body["tools"][0]["function"]["name"], "apply_patch");
    assert_eq!(prepared.body["tools"][0]["function"]["strict"], true);
    assert_eq!(
        prepared.body["tools"][0]["function"]["parameters"],
        json!({
            "type": "object",
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Raw string input for the original custom tool. Preserve formatting exactly and follow the original tool definition embedded in the description."
                }
            },
            "required": ["input"],
            "additionalProperties": false
        })
    );
    assert_eq!(
        prepared.body["messages"][0]["reasoning_content"],
        "Need to patch safely."
    );
}

#[test]
fn responses_request_policy_maps_effort_model_and_provider_overrides() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            logical_request(),
            CodexRequestOptions::default(),
        )
        .expect("prepare Responses request");

    assert_eq!(prepared.url, "https://gateway.example/custom/v1/responses");
    assert_eq!(prepared.body["model"], "upstream/model-v2");
    assert_eq!(prepared.body["reasoning"]["effort"], "xhigh");
    assert_eq!(prepared.body["metadata"]["probePolicy"], "shared");
    assert_eq!(prepared.body["stream"], true);
    assert!(prepared.body.get("_privateProbeField").is_none());
    assert!(!policy.fingerprint().is_empty());
    assert!(!policy.credential_fingerprint().is_empty());

    let debug = format!("{policy:?}");
    assert!(!debug.contains("request-policy-secret"));
    assert!(!debug.contains("Bearer forbidden"));
}

#[test]
fn unprobed_sublyx_requests_use_medium_when_the_client_omits_effort() {
    for (api_format, transport) in [
        ("openai_responses", CodexRequestTransport::Responses),
        ("openai_chat", CodexRequestTransport::ChatCompletions),
    ] {
        let mut provider = third_party_provider(api_format);
        provider.settings_config["modelCatalog"]["models"] = json!([
            {"model": "visible-model", "aliases": ["known-alias"], "upstreamModel": "gpt-6.2-astra"},
            {"model": "new-import", "aliases": ["new-alias"], "upstreamModel": "gpt-new-import"}
        ]);
        provider.settings_config["base_url"] = json!("https://api.sublyx.org/v1");
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let options = CodexRequestOptions::default();
        for (alias, upstream, effort, expected) in [
            ("known-alias", "gpt-6.2-astra", None, "medium"),
            ("known-alias", "gpt-6.2-astra", Some("medium"), "medium"),
            ("known-alias", "gpt-6.2-astra", Some("max"), "max"),
            ("known-alias", "gpt-6.2-astra", Some("ultra"), "max"),
            ("new-alias", "gpt-new-import", None, "medium"),
        ] {
            let mut logical = logical_request();
            logical["model"] = json!(alias);
            logical["reasoning"] = json!({"summary": "auto", "exclude": true});
            if let Some(effort) = effort {
                logical["reasoning"]["effort"] = json!(effort);
            }
            let prepared = policy.prepare_body(transport, logical, &options).unwrap();
            assert_eq!(prepared["model"], upstream);
            assert_eq!(
                prepared["reasoning"]["effort"], expected,
                "{api_format}: {alias} with {effort:?}"
            );
            assert!(prepared.get("reasoning_effort").is_none());
            if transport == CodexRequestTransport::Responses {
                assert_eq!(prepared["reasoning"]["summary"], "auto");
                assert_eq!(prepared["reasoning"]["exclude"], true);
            }
        }

        provider.settings_config["base_url"] = json!("https://gateway.example/custom/v1");
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let mut logical = logical_request();
        logical["model"] = json!("new-alias");
        logical.as_object_mut().unwrap().remove("reasoning");
        let prepared = policy.prepare_body(transport, logical, &options).unwrap();
        assert!(prepared.get("reasoning").is_none());
        assert!(prepared.get("reasoning_effort").is_none());
    }
}

#[test]
fn active_model_provider_group_owns_sublyx_default_without_inactive_group_leakage() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["modelCatalog"] = json!({
        "models": [{
            "model": "fresh-gpt",
            "upstreamModel": "gpt-fresh-import"
        }]
    });
    provider
        .settings_config
        .as_object_mut()
        .expect("provider settings object")
        .remove("base_url");

    for (active, active_url, inactive, inactive_url, expected_effort) in [
        (
            "openrouter",
            "https://openrouter.ai/api/v1",
            "sublyx",
            "https://api.sublyx.org/v1",
            None,
        ),
        (
            "sublyx",
            "https://api.sublyx.org/v1",
            "openrouter",
            "https://openrouter.ai/api/v1",
            Some("medium"),
        ),
    ] {
        provider.settings_config["config"] = json!(format!(
            "model = \"fresh-gpt\"\nmodel_provider = \"{active}\"\n\n[model_providers.{active}]\nbase_url = \"{active_url}\"\nwire_api = \"responses\"\n\n[model_providers.{inactive}]\nbase_url = \"{inactive_url}\"\nwire_api = \"responses\"\n"
        ));
        let policy = CodexThirdPartyRequestPolicy::compile(&provider)
            .expect("active model-provider group compiles");
        let prepared = policy
            .prepare_body(
                CodexRequestTransport::Responses,
                json!({"model": "fresh-gpt", "input": "group selection"}),
                &CodexRequestOptions::default(),
            )
            .expect("active group request prepares");

        match expected_effort {
            Some(effort) => assert_eq!(prepared["reasoning"]["effort"], effort),
            None => assert!(prepared.get("reasoning").is_none()),
        }
    }
}

#[test]
fn sublyx_default_follows_each_isolated_api_key_group_alias() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["base_url"] = json!("https://api.sublyx.org/v1");
    provider.settings_config["codexApiKeyGroupMode"] = json!("isolated");
    provider.settings_config["codexApiKeyGroups"] = json!([
        {"id": "astra", "apiKeys": ["GROUP_A"]},
        {"id": "nova", "apiKeys": ["GROUP_B"]}
    ]);
    provider.settings_config["modelCatalog"] = json!({"models": [
        {
            "model": "fresh-gpt--ccg-astra",
            "upstreamModel": "gpt-fresh-import",
            "apiKeyGroupId": "astra",
            "apiKeyGroupGenerated": true
        },
        {
            "model": "fresh-gpt--ccg-nova",
            "upstreamModel": "gpt-fresh-import",
            "apiKeyGroupId": "nova",
            "apiKeyGroupGenerated": true
        }
    ]});

    for (alias, expected_key) in [
        ("fresh-gpt--ccg-astra", "GROUP_A"),
        ("fresh-gpt--ccg-nova", "GROUP_B"),
    ] {
        let policy = CodexThirdPartyRequestPolicy::compile_for_model(
            &provider,
            Some(alias),
            Some("gpt-fresh-import"),
        )
        .expect("isolated Sublyx alias compiles");
        let prepared = policy
            .prepare_body(
                CodexRequestTransport::Responses,
                json!({"model": alias, "input": "group selection"}),
                &CodexRequestOptions::default(),
            )
            .expect("isolated Sublyx alias prepares");

        assert_eq!(prepared["reasoning"]["effort"], "medium");
        assert!(policy.auth_header_pairs().iter().any(
            |(name, value)| name == AUTHORIZATION && value == &format!("Bearer {expected_key}")
        ));
    }
}

#[test]
fn final_body_policy_preserves_matched_route_model_over_provider_override() {
    for (api_format, transport) in [
        ("openai_responses", CodexRequestTransport::Responses),
        ("openai_chat", CodexRequestTransport::ChatCompletions),
    ] {
        let mut provider = third_party_provider(api_format);
        provider
            .meta
            .as_mut()
            .unwrap()
            .local_proxy_request_overrides
            .as_mut()
            .unwrap()
            .body = Some(json!({"model": "override-model", "temperature": 0.25}));
        let options = CodexRequestOptions::default();
        let prepare = |provider: &Provider, mapped_model: &str| {
            let policy = CodexThirdPartyRequestPolicy::compile(provider).unwrap();
            let mapped = policy
                .prepare_protocol_body(transport, logical_request(), &options)
                .unwrap();
            assert_eq!(mapped["model"], mapped_model, "{transport:?}");
            policy.finalize_body(transport, mapped, &options).unwrap()
        };

        let standalone = prepare(&provider, "upstream/model-v2");
        assert_eq!(standalone["model"], "override-model", "{transport:?}");
        assert_eq!(standalone["temperature"], 0.25, "{transport:?}");

        provider.settings_config["codexResolvedRouteId"] = json!("relay");
        provider.settings_config["codexResolvedRouteMatched"] = json!(true);
        provider.settings_config["codexResolvedCanonicalModel"] = json!("visible-model");
        provider.settings_config["codexResolvedUpstreamModelOverride"] =
            json!("upstream/routed-model");
        let routed = prepare(&provider, "upstream/routed-model");
        assert_eq!(routed["model"], "upstream/routed-model", "{transport:?}");
        assert_eq!(routed["temperature"], 0.25, "{transport:?}");
    }
}

#[test]
fn final_body_policy_rejects_ultra_and_competing_effort_alias_overrides() {
    for (api_format, transport, patch, mapped_path) in [
        (
            "openai_responses",
            CodexRequestTransport::Responses,
            json!({"reasoning": {"effort": "ultra"}}),
            "/reasoning/effort",
        ),
        (
            "openai_responses",
            CodexRequestTransport::Responses,
            json!({"reasoning_effort": "high"}),
            "/reasoning/effort",
        ),
        (
            "openai_chat",
            CodexRequestTransport::ChatCompletions,
            json!({"reasoning_effort": "ultra"}),
            "/reasoning_effort",
        ),
        (
            "openai_chat",
            CodexRequestTransport::ChatCompletions,
            json!({"reasoning": {"effort": "high"}}),
            "/reasoning_effort",
        ),
    ] {
        let mut provider = third_party_provider(api_format);
        provider
            .meta
            .as_mut()
            .unwrap()
            .local_proxy_request_overrides
            .as_mut()
            .unwrap()
            .body = Some(patch.clone());
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let options = CodexRequestOptions::default();
        let mapped = policy
            .prepare_protocol_body(transport, logical_request(), &options)
            .expect("the canonical capability must map before provider body policy");
        assert_eq!(mapped.pointer(mapped_path), Some(&json!("xhigh")));

        let error = policy
            .finalize_body(transport, mapped, &options)
            .expect_err("provider body policy must not undo canonical reasoning conversion");
        assert!(
            error.to_string().to_ascii_lowercase().contains("reasoning"),
            "{transport:?}: {patch}: {error}"
        );
    }
}

#[test]
fn final_body_policy_rejects_changes_to_each_native_reasoning_control() {
    for patch in [
        json!({"reasoning": {"effort": "ultra"}}),
        json!({"reasoning": {"enabled": false}}),
        json!({"reasoning_effort": "ultra"}),
        json!({"thinking": {"type": "disabled"}}),
        json!({"enable_thinking": false}),
        json!({"chat_template_kwargs": {"enable_thinking": false}}),
        json!({"reasoning_split": false}),
        json!({"output_config": {"effort": "ultra"}}),
        json!({"reasoning": null}),
    ] {
        let mut provider = third_party_provider("openai_responses");
        provider
            .meta
            .as_mut()
            .unwrap()
            .local_proxy_request_overrides
            .as_mut()
            .unwrap()
            .body = Some(patch.clone());
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let mapped = json!({
            "model": "upstream/model-v2", "input": "contract probe", "stream": true,
            "reasoning": {"effort": "xhigh", "enabled": true, "summary": "auto"},
            "reasoning_effort": "xhigh", "thinking": {"type": "enabled"},
            "enable_thinking": true, "chat_template_kwargs": {"enable_thinking": true},
            "reasoning_split": true, "output_config": {"effort": "high"}
        });
        let result = policy.finalize_body(
            CodexRequestTransport::Responses,
            mapped,
            &CodexRequestOptions::default(),
        );
        assert!(
            result.is_err(),
            "provider body policy changed a protected native control: {patch}"
        );
    }
}

#[test]
fn final_body_policy_allows_ancillary_reasoning_and_nonreasoning_overrides() {
    for (api_format, transport, mapped_path) in [
        (
            "openai_responses",
            CodexRequestTransport::Responses,
            "/reasoning/effort",
        ),
        (
            "openai_chat",
            CodexRequestTransport::ChatCompletions,
            "/reasoning_effort",
        ),
    ] {
        let mut provider = third_party_provider(api_format);
        provider
            .meta
            .as_mut()
            .unwrap()
            .local_proxy_request_overrides
            .as_mut()
            .unwrap()
            .body = Some(json!({
            "reasoning": {"summary": "detailed", "exclude": true},
            "metadata": {"policy": "ancillary"},
            "temperature": 0.25,
            "stream": false
        }));
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).unwrap();
        let options = CodexRequestOptions::default();
        let mapped = policy
            .prepare_protocol_body(transport, logical_request(), &options)
            .unwrap();
        let body = policy
            .finalize_body(transport, mapped, &options)
            .expect("ancillary reasoning metadata is not a native effort control");
        assert_eq!(body.pointer(mapped_path), Some(&json!("xhigh")));
        assert_eq!(body["reasoning"]["summary"], "detailed");
        assert_eq!(body["reasoning"]["exclude"], true);
        assert_eq!(body["metadata"]["policy"], "ancillary");
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(
            body["stream"], true,
            "stream remains independently protected"
        );
    }
}

#[test]
fn xai_responses_request_policy_applies_the_production_native_compatibility_layer() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["config"] = json!(
        r#"model = "grok-4.6"
model_provider = "xai"
[model_providers.xai]
base_url = "https://api.x.ai/v1"
wire_api = "responses"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [{"model": "grok-4.6", "upstreamModel": "grok-4.6"}]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile xAI request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            json!({
                "model": "grok-4.6",
                "input": [{"role": "user", "content": [{"type": "input_text", "text": "probe"}]}],
                "prompt_cache_retention": "24h",
                "tools": [
                    {
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "Apply a patch.",
                        "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}
                    },
                    {
                        "type": "function",
                        "name": "dynamic_tool",
                        "parameters": {
                            "oneOf": [
                                {"type": "object", "properties": {"mode": {"const": "direct"}}, "required": ["mode"]},
                                {"type": "null"}
                            ]
                        }
                    }
                ]
            }),
            CodexRequestOptions::default(),
        )
        .expect("prepare xAI Responses request");

    assert!(prepared.body.get("prompt_cache_retention").is_none());
    assert_eq!(prepared.body["tools"][0]["type"], "function");
    assert_eq!(prepared.body["tools"][0]["parameters"]["type"], "object");
    assert_eq!(prepared.body["tools"][1]["parameters"]["type"], "object");
    assert!(prepared.body["tools"][1]["parameters"]
        .get("oneOf")
        .is_none());
}

#[test]
fn versioned_custom_api_root_does_not_gain_an_openai_v1_segment() {
    let mut provider = third_party_provider("openai_chat");
    provider.settings_config["config"] = json!(
        r#"model = "visible-model"
model_provider = "third-party"
[model_providers.third-party]
base_url = "https://open.bigmodel.cn/api/coding/paas/v4"
wire_api = "chat"
"#
    );
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile versioned custom API request policy");

    assert_eq!(
        policy
            .prepare_url(CodexRequestTransport::ChatCompletions)
            .expect("prepare Chat endpoint"),
        "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions"
    );
    assert_eq!(
        policy
            .prepare_url(CodexRequestTransport::Responses)
            .expect("prepare Responses endpoint"),
        "https://open.bigmodel.cn/api/coding/paas/v4/responses"
    );
}

#[test]
fn responses_request_policy_falls_back_unknown_codex_role_model_to_provider_default() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["config"] = json!(
        r#"model = "grok-4.6"
model_provider = "xai"
[model_providers.xai]
base_url = "https://api.x.ai/v1"
wire_api = "responses"
"#
    );
    provider.settings_config["modelCatalog"] = json!({
        "models": [
            {"model": "grok-4.6", "upstreamModel": "grok-4.6"},
            {"model": "grok-4.5", "upstreamModel": "grok-4.5"}
        ]
    });
    let policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile xAI request policy");

    let prepared = policy
        .prepare_protocol_body(
            CodexRequestTransport::Responses,
            json!({"model": "gpt-5.6-sol", "input": "continue"}),
            &CodexRequestOptions::default(),
        )
        .expect("prepare native Responses body");

    assert_eq!(prepared["model"], "grok-4.6");
}

#[test]
fn managed_provider_cannot_compile_into_active_probe_policy() {
    let mut provider = third_party_provider("openai_responses");
    provider.meta.as_mut().unwrap().provider_type = Some("codex_oauth".to_string());

    assert!(CodexThirdPartyRequestPolicy::compile(&provider).is_err());
}

#[test]
fn openai_request_policy_preserves_standard_tool_schema_and_summary_replay() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let logical = realistic_codex_tool_request();
    let original_schema = logical["tools"][0]["parameters"].clone();

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            logical,
            CodexRequestOptions::default(),
        )
        .expect("prepare strict OpenAI Responses request");

    assert_eq!(prepared.body["tools"][0]["parameters"], original_schema);
    assert_eq!(
        prepared.body["input"][0]["summary"][0]["text"],
        "Plan the next automation update."
    );
    assert_eq!(
        prepared.body["input"][0]["encrypted_content"],
        "opaque-official-replay"
    );
    assert!(prepared.body["input"][0].get("content").is_none());
}

#[test]
fn moonshot_request_policy_compiles_realistic_codex_schema_for_responses() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile tool schema into production Moonshot dialect");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("$defs").is_none());
    assert!(schema["properties"]["destination"].get("$ref").is_none());
    assert_eq!(schema["properties"]["destination"]["type"], "object");
    assert_eq!(
        schema["properties"]["destination"]["properties"]["kind"]["type"],
        "string"
    );
    assert!(schema["properties"]["mode"].get("oneOf").is_none());
    assert_eq!(
        schema["properties"]["mode"]["anyOf"][0]["enum"],
        json!(["create"])
    );
    assert_eq!(schema["properties"]["tags"]["minItems"], 1);
    assert_eq!(schema["properties"]["tags"]["maxItems"], 8);
    assert_eq!(schema["properties"]["tags"]["items"]["minLength"], 1);
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["trace"]["minLength"],
        2
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["trace"]["maxLength"],
        64
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["priority"]["minimum"],
        1
    );
    assert_eq!(
        schema["properties"]["metadata"]["properties"]["priority"]["maximum"],
        10
    );
    assert_eq!(
        schema["properties"]["futureField"]["anyOf"]
            .as_array()
            .map(Vec::len),
        Some(6)
    );
}

#[test]
fn moonshot_schema_strips_unsupported_title_annotations_without_losing_supported_metadata() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "find_workspace_file",
            "parameters": {
                "type": "object",
                "title": "Workspace query",
                "description": "Locate one file in the workspace.",
                "properties": {
                    "query": {
                        "type": "string",
                        "title": "Search text",
                        "description": "Text to find.",
                        "default": "README"
                    }
                },
                "required": ["query"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("unsupported title annotations should be removed from Moonshot MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("title").is_none());
    assert!(schema["properties"]["query"].get("title").is_none());
    assert_eq!(schema["description"], "Locate one file in the workspace.");
    assert_eq!(
        schema["properties"]["query"]["description"],
        "Text to find."
    );
    assert_eq!(schema["properties"]["query"]["default"], "README");
}

#[test]
fn moonshot_schema_strips_comments_that_cannot_affect_tool_arguments() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "read_workspace_file",
            "parameters": {
                "type": "object",
                "$comment": "Generated by a JSON Schema producer.",
                "properties": {
                    "path": {
                        "type": "string",
                        "$comment": "This annotation is not sent to the model.",
                        "description": "Absolute file path."
                    }
                },
                "required": ["path"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("$comment should be removed because it has no instance semantics");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert!(schema.get("$comment").is_none());
    assert!(schema["properties"]["path"].get("$comment").is_none());
    assert_eq!(
        schema["properties"]["path"]["description"],
        "Absolute file path."
    );
}

#[test]
fn moonshot_schema_projects_root_object_union_for_real_codex_dynamic_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "mcp__codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"enum": ["create", "suggested_create"]},
                            "name": {"type": "string"},
                            "prompt": {"type": "string"}
                        },
                        "required": ["mode", "name", "prompt"],
                        "additionalProperties": false
                    },
                    {"type": "null"}
                ]
            }
        }]
    });

    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            body.clone(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("root object union should compile for strict Responses providers");
    let chat = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("root object union should compile for strict Chat providers");
    let responses_tool = &responses.body["tools"][0];
    let responses_schema = &responses_tool["parameters"];
    let chat_tool = &chat.body["tools"][0]["function"];
    let chat_schema = &chat_tool["parameters"];

    assert_eq!(responses_schema, chat_schema);
    assert_eq!(responses_schema["type"], "object");
    assert!(responses_schema.get("oneOf").is_none());
    assert!(responses_schema.get("anyOf").is_none());
    assert_eq!(responses_schema["required"], json!(["mode"]));
    assert_eq!(
        responses_schema["properties"]["mode"]["anyOf"],
        json!([
            {"type": "string", "enum": ["view"]},
            {"type": "string", "enum": ["create", "suggested_create"]}
        ])
    );
    assert_eq!(responses_schema["additionalProperties"], false);
    assert_eq!(responses_tool["strict"], false);
    assert_eq!(chat_tool["strict"], false);
}

#[test]
fn moonshot_schema_compiles_combined_root_union_and_nested_ref_siblings() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "destination": {"$ref": "#/$defs/__schema20"}
                        },
                        "required": ["mode", "destination"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"enum": ["create", "suggested_create"]},
                            "destination": {
                                "$ref": "#/$defs/__schema20",
                                "description": "Destination selected by the user."
                            }
                        },
                        "required": ["mode", "destination"],
                        "additionalProperties": false
                    },
                    {"type": "null"}
                ],
                "$defs": {
                    "__schema20": {
                        "$ref": "#/$defs/Destination",
                        "type": "object"
                    },
                    "Destination": {
                        "type": "object",
                        "properties": {
                            "kind": {"enum": ["local", "thread"]},
                            "targetThreadId": {"type": ["string", "null"]}
                        },
                        "required": ["kind"],
                        "additionalProperties": false
                    }
                }
            }
        }]
    });
    let options = CodexRequestOptions {
        tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
        ..CodexRequestOptions::default()
    };

    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            body.clone(),
            options.clone(),
        )
        .expect("combined dynamic schema should compile for Responses");
    let chat = policy
        .prepare(CodexRequestTransport::ChatCompletions, body, options)
        .expect("combined dynamic schema should compile for Chat Completions");
    let responses_tool = &responses.body["tools"][0];
    let responses_schema = &responses_tool["parameters"];
    let chat_tool = &chat.body["tools"][0]["function"];
    let chat_schema = &chat_tool["parameters"];

    assert_eq!(responses_schema, chat_schema);
    assert_eq!(responses_schema["type"], "object");
    assert!(responses_schema.get("oneOf").is_none());
    assert!(responses_schema.get("anyOf").is_none());
    assert!(responses_schema.get("$defs").is_none());
    assert!(!responses_schema.to_string().contains("\"$ref\""));
    let destination_variants = responses_schema["properties"]["destination"]["anyOf"]
        .as_array()
        .expect("both destination branches remain available");
    assert_eq!(destination_variants.len(), 2);
    assert!(destination_variants.iter().all(|variant| {
        variant["type"] == "object"
            && variant["properties"]["kind"]["type"] == "string"
            && variant["properties"]["targetThreadId"]["anyOf"].is_array()
    }));
    assert_eq!(responses_tool["strict"], false);
    assert_eq!(chat_tool["strict"], false);
}

#[test]
fn moonshot_schema_compilation_is_identical_after_chat_tool_shape_conversion() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_chat"))
        .expect("compile third-party request policy");
    let responses = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Responses request");
    let chat = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Chat request");

    assert_eq!(
        chat.body["tools"][0]["function"]["parameters"],
        responses.body["tools"][0]["parameters"]
    );
}

#[test]
fn upstream_protocol_moonshot_ref_siblings_are_rewritten_after_dialect_compilation() {
    let policy = CodexThirdPartyRequestPolicy::compile(&moonshot_chat_provider())
        .expect("compile Moonshot request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "$ref": "#/$defs/Query",
                        "description": "query to run"
                    }
                },
                "$defs": {"Query": {"type": "string"}}
            }
        }]
    });

    let openai = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body.clone(),
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::OpenAi),
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("OpenAI schema dialect should preserve the conjunction");
    let query = &openai.body["tools"][0]["function"]["parameters"]["properties"]["query"];
    assert!(query.get("$ref").is_none());
    assert_eq!(query["allOf"], json!([{"$ref": "#/$defs/Query"}]));
    assert_eq!(query["description"], "query to run");

    policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("MFJS compilation must run before the Moonshot wire rewrite");
}

#[test]
fn upstream_protocol_chat_history_omit_does_not_inject_reasoning_content() {
    let policy = CodexThirdPartyRequestPolicy::compile(&moonshot_chat_provider())
        .expect("compile Moonshot request policy");
    let prepared = policy
        .prepare(
            CodexRequestTransport::ChatCompletions,
            json!({
                "model": "visible-model",
                "input": [
                    {
                        "type": "function_call",
                        "id": "fc_1",
                        "call_id": "call_1",
                        "name": "lookup",
                        "arguments": "{}"
                    },
                    {
                        "type": "function_call_output",
                        "call_id": "call_1",
                        "output": "done"
                    }
                ]
            }),
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::Omit),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare Kimi/Moonshot Chat replay");

    assert!(prepared.body["messages"][0]
        .get("reasoning_content")
        .is_none());
}

#[test]
fn reasoning_text_replay_is_opt_in_for_responses_dialect() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            realistic_codex_tool_request(),
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningTextContent),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare DeepSeek-style replay request");
    let replay = &prepared.body["input"][0];

    assert_eq!(
        replay["content"],
        json!([{
            "type": "reasoning_text",
            "text": "Plan the next automation update."
        }])
    );
    assert_eq!(
        replay["summary"],
        json!([]),
        "strict Responses replay keeps the required summary field empty instead of relabeling raw reasoning as a summary"
    );
    assert!(replay.get("encrypted_content").is_none());
}

#[test]
fn deepseek_responses_forces_replay_and_keeps_encrypted_only_reasoning() {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["base_url"] = json!("https://api.deepseek.com/v1");
    let policy = CodexThirdPartyRequestPolicy::compile(&provider).expect("compile DeepSeek policy");
    let body = json!({
        "model": "visible-model",
        "input": [
            {"type": "reasoning", "id": "rs_encrypted", "summary": [],
             "encrypted_content": "opaque-fixture"},
            {"type": "reasoning", "summary": []},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "Check the tool."}]},
            {"type": "function_call", "name": "lookup", "call_id": "c1", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "fixture output"}
        ]
    });
    let options = CodexRequestOptions {
        history_replay: Some(HistoryReplay::NativeOnly),
        ..CodexRequestOptions::default()
    };
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body.clone(),
            options.clone(),
        )
        .expect("prepare DeepSeek request");
    let input = prepared.body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(
        input[0],
        json!({"type": "reasoning", "id": "rs_encrypted", "summary": [],
            "content": [{"type": "reasoning_text", "text": " "}]})
    );
    assert_eq!(input[1]["content"][0]["text"], "Check the tool.");
    assert_eq!(input[2], body["input"][3]);
    assert_eq!(input[3], body["input"][4]);
    assert_eq!(
        policy
            .finalize_body(
                CodexRequestTransport::Responses,
                prepared.body.clone(),
                &options
            )
            .expect("repeat finalization"),
        prepared.body,
    );

    provider.settings_config["base_url"] = json!("https://api.deepseek.com.relay.example/v1");
    let generic_policy =
        CodexThirdPartyRequestPolicy::compile(&provider).expect("compile relay policy");
    let generic = generic_policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningTextContent),
                ..options
            },
        )
        .expect("prepare generic request");
    assert_eq!(generic.body["input"].as_array().unwrap().len(), 3);
    assert_eq!(
        generic.body["input"][0]["content"][0]["text"],
        "Check the tool."
    );
}

#[test]
fn only_known_incompatible_native_responses_strips_tool_search_extensions() {
    let body = json!({
        "model": "visible-model",
        "tools": [
            {"type": "tool_search"},
            {"type": "function", "name": "lookup", "parameters": {"type": "object"}}
        ],
        "tool_choice": {"type": "tool_search"},
        "input": [
            {"type": "tool_search_call", "call_id": "search_1", "arguments": {"query": "lookup"}},
            {"type": "tool_search_output", "call_id": "search_1", "tools": []},
            {"type": "function_call", "name": "lookup", "call_id": "c1", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "fixture output"}
        ]
    });
    for (base_url, should_strip) in [
        ("http://vllm.local:8000/v1", true),
        ("https://api.openai.com/v1", false),
        ("https://gateway.example/vllm/v1", false),
    ] {
        let mut provider = third_party_provider("openai_responses");
        provider.settings_config["base_url"] = json!(base_url);
        let policy = CodexThirdPartyRequestPolicy::compile(&provider).expect("compile policy");
        let prepared = policy
            .prepare(
                CodexRequestTransport::Responses,
                body.clone(),
                CodexRequestOptions::default(),
            )
            .expect("prepare native Responses request");
        if should_strip {
            assert_eq!(prepared.body["tools"].as_array().unwrap().len(), 1);
            assert_eq!(prepared.body["tools"][0]["name"], "lookup");
            assert!(prepared.body.get("tool_choice").is_none());
            assert_eq!(
                prepared.body["input"],
                json!([body["input"][2], body["input"][3]])
            );
        } else {
            assert_eq!(prepared.body["tools"][0]["type"], "tool_search");
            assert_eq!(prepared.body["tool_choice"], body["tool_choice"]);
            assert_eq!(prepared.body["input"], body["input"]);
        }
    }
}

#[test]
fn reasoning_summary_only_replay_removes_content_but_preserves_summary_and_encryption() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    let body = json!({
        "model": "visible-model",
        "input": [{
            "type": "reasoning",
            "content": [{ "type": "reasoning_text", "text": "Use the strict dialect." }],
            "encrypted_content": "opaque-replay",
            "internal_chat_message_metadata_passthrough": { "kind": "desktop" }
        }]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                history_replay: Some(HistoryReplay::ResponsesReasoningSummaryOnly),
                ..CodexRequestOptions::default()
            },
        )
        .expect("prepare summary-only replay request");

    let item = &prepared.body["input"][0];
    assert!(item.get("content").is_none());
    assert_eq!(item["summary"][0]["text"], "Use the strict dialect.");
    assert_eq!(item["encrypted_content"], "opaque-replay");
    assert!(item
        .get("internal_chat_message_metadata_passthrough")
        .is_none());
}

#[test]
fn response_replay_finalization_is_idempotent_for_every_policy() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");

    for history_replay in [
        HistoryReplay::ResponsesReasoningTextContent,
        HistoryReplay::ResponsesReasoningSummaryOnly,
        HistoryReplay::Omit,
        HistoryReplay::NativeOnly,
    ] {
        let options = CodexRequestOptions {
            history_replay: Some(history_replay),
            ..CodexRequestOptions::default()
        };
        let protocol_body = policy
            .prepare_protocol_body(
                CodexRequestTransport::Responses,
                realistic_codex_tool_request(),
                &options,
            )
            .expect("prepare protocol body");
        let once = policy
            .finalize_body(CodexRequestTransport::Responses, protocol_body, &options)
            .expect("finalize request once");
        let twice = policy
            .finalize_body(CodexRequestTransport::Responses, once.clone(), &options)
            .expect("finalize request twice");

        assert_eq!(once, twice, "history replay policy: {history_replay:?}");
    }
}

#[test]
fn moonshot_schema_requires_an_object_root_even_when_codex_omits_root_type() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "search_workspace",
            "parameters": {
                "properties": {
                    "query": {"type": "string"}
                },
                "required": ["query"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile an object-shaped Codex tool for Moonshot");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert_eq!(schema["properties"]["query"]["type"], "string");
    assert!(schema.get("anyOf").is_none());
}

#[test]
fn moonshot_schema_drops_unrepresentable_composition_tool_and_sends_the_request() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "merge_guarded_settings",
            "parameters": {
                "type": "object",
                "allOf": [
                    {"properties": {"source": {"type": "string"}}},
                    {"properties": {"accountId": {"type": "string"}}}
                ]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a broken tool must not poison the whole request");

    assert_eq!(
        prepared.body["tools"],
        json!([]),
        "the unrepresentable tool must be dropped instead of being sent"
    );
}

#[test]
fn moonshot_schema_drops_semantic_constraint_and_tuple_item_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    for (tool_name, property_schema) in [
        (
            "pattern_guard",
            json!({"type": "string", "pattern": "^[a-z]+$"}),
        ),
        (
            "tuple_guard",
            json!({"type": "array", "items": [{"type": "string"}, {"type": "integer"}]}),
        ),
    ] {
        let body = json!({
            "model": "visible-model",
            "input": "probe",
            "tools": [{
                "type": "function",
                "name": tool_name,
                "parameters": {
                    "type": "object",
                    "properties": {"value": property_schema}
                }
            }]
        });

        let prepared = policy
            .prepare(
                CodexRequestTransport::Responses,
                body,
                CodexRequestOptions {
                    tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                    ..CodexRequestOptions::default()
                },
            )
            .expect("unsupported MFJS constructs must fail open by dropping the tool");

        assert_eq!(
            prepared.body["tools"],
            json!([]),
            "{tool_name}: the tool must not be sent in a loosened form"
        );
    }
}

#[test]
fn moonshot_schema_drops_format_annotations_and_disables_strict_validation() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "format_annotation",
            "strict": true,
            "parameters": {
                "type": "object",
                "properties": {
                    "host": {"type": "string", "format": "hostname", "minLength": 1}
                },
                "required": ["host"]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("format is an annotation and can be removed without changing instance shape");
    let tool = &prepared.body["tools"][0];

    assert!(tool["parameters"]["properties"]["host"]
        .get("format")
        .is_none());
    assert_eq!(tool["parameters"]["properties"]["host"]["minLength"], 1);
    assert_eq!(tool["strict"], false);
}

#[test]
fn moonshot_schema_relaxes_overlapping_one_of_to_non_strict_any_of() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "exclusive_choice",
            "parameters": {
                "type": "object",
                "properties": {
                    "value": {
                        "oneOf": [
                            {"type": "number"},
                            {"type": "integer"}
                        ]
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("overlapping oneOf must fail open as a non-strict anyOf");
    let tool = &prepared.body["tools"][0];
    let value = &tool["parameters"]["properties"]["value"];

    assert_eq!(
        value["anyOf"]
            .as_array()
            .expect("oneOf must be widened to anyOf")
            .len(),
        2,
        "both branches must survive the widening: {value}"
    );
    assert!(
        value.get("oneOf").is_none(),
        "oneOf must be replaced: {value}"
    );
    assert_eq!(
        tool.get("strict").and_then(Value::as_bool),
        Some(false),
        "a widened union must mark the tool non-strict"
    );
}

#[test]
fn moonshot_schema_projects_nested_root_union_branches_for_codex_dynamic_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "view"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    },
                    {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "mode": {"const": "create"},
                                    "projectId": {"type": "string"}
                                },
                                "required": ["mode", "projectId"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "mode": {"const": "create"},
                                    "targetThreadId": {"type": "string"}
                                },
                                "required": ["mode"],
                                "additionalProperties": false
                            }
                        ]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "mode": {"const": "delete"},
                            "id": {"type": "string"}
                        },
                        "required": ["mode", "id"],
                        "additionalProperties": false
                    }
                ]
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("nested callable root-union branches should project for MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert!(schema.get("oneOf").is_none());
    assert!(schema.get("anyOf").is_none());
    assert_eq!(schema["required"], json!(["mode"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["id"]["type"], "string");
    assert_eq!(schema["properties"]["projectId"]["type"], "string");
    assert_eq!(schema["properties"]["targetThreadId"]["type"], "string");
    assert_eq!(
        schema["properties"]["mode"]["anyOf"]
            .as_array()
            .expect("all operation modes remain available")
            .len(),
        3
    );
    assert_eq!(prepared.body["tools"][0]["strict"], false);
}

#[test]
fn moonshot_schema_flattens_root_union_branches_reachable_through_local_refs() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "mcp__codex_app__automation_update",
            "strict": true,
            "parameters": {
                "oneOf": [
                    {"$ref": "#/$defs/create_or_heartbeat"},
                    {"$ref": "#/$defs/view"}
                ],
                "$defs": {
                    "view": {
                        "type": "object",
                        "properties": {"mode": {"const": "view"}},
                        "required": ["mode"],
                        "additionalProperties": false
                    },
                    "create_or_heartbeat": {
                        "oneOf": [
                            {
                                "type": "object",
                                "properties": {"mode": {"const": "create"}},
                                "required": ["mode"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {"mode": {"const": "heartbeat"}},
                                "required": ["mode"],
                                "additionalProperties": false
                            }
                        ]
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("local-ref root-union branches should flatten for MFJS");
    let schema = &prepared.body["tools"][0]["parameters"];

    assert_eq!(schema["type"], "object");
    assert!(schema.get("oneOf").is_none());
    assert!(schema.get("anyOf").is_none());
    assert_eq!(schema["required"], json!(["mode"]));
    assert_eq!(
        schema["properties"]["mode"]["anyOf"]
            .as_array()
            .expect("view/create/heartbeat modes remain available")
            .len(),
        3
    );
    assert_eq!(prepared.body["tools"][0]["strict"], false);
}

#[test]
fn moonshot_schema_merges_supported_ref_and_any_of_constraints_without_losing_them() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let body = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "bounded_choice",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "$ref": "#/$defs/name",
                        "minLength": 5
                    },
                    "code": {
                        "type": "string",
                        "minLength": 3,
                        "anyOf": [
                            {"maxLength": 8},
                            {"enum": ["fallback"]}
                        ]
                    }
                },
                "$defs": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 50
                    }
                }
            }
        }]
    });

    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            body,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("supported MFJS bounds can be merged exactly");
    let properties = &prepared.body["tools"][0]["parameters"]["properties"];

    assert_eq!(properties["name"]["type"], "string");
    assert_eq!(properties["name"]["minLength"], 5);
    assert_eq!(properties["name"]["maxLength"], 50);
    assert_eq!(properties["code"]["anyOf"][0]["type"], "string");
    assert_eq!(properties["code"]["anyOf"][0]["minLength"], 3);
    assert_eq!(properties["code"]["anyOf"][0]["maxLength"], 8);
    assert_eq!(properties["code"]["anyOf"][1]["type"], "string");
    assert_eq!(properties["code"]["anyOf"][1]["minLength"], 3);
    assert_eq!(properties["code"]["anyOf"][1]["enum"], json!(["fallback"]));
}

#[test]
fn moonshot_schema_compiles_recursive_local_refs_and_drops_remote_ref_tools() {
    let policy = CodexThirdPartyRequestPolicy::compile(&third_party_provider("openai_responses"))
        .expect("compile third-party request policy");
    let recursive = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "walk_tree",
            "parameters": {
                "type": "object",
                "properties": {
                    "root": {"$ref": "#/$defs/node"}
                },
                "required": ["root"],
                "$defs": {
                    "node": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "children": {
                                "type": "array",
                                "items": {"$ref": "#/$defs/node"}
                            }
                        },
                        "required": ["name", "children"]
                    }
                }
            }
        }]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            recursive,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("compile recursive local refs into root-level MFJS definitions");
    let schema = &prepared.body["tools"][0]["parameters"];
    let definitions = schema["$defs"]
        .as_object()
        .expect("recursive aliases live at the schema root");

    assert_eq!(definitions.len(), 1);
    let recursive_ref = definitions
        .values()
        .next()
        .and_then(|definition| definition.pointer("/properties/children/items/$ref"))
        .and_then(Value::as_str)
        .expect("recursive child keeps a local MFJS ref");
    assert!(recursive_ref.starts_with("#/$defs/"));

    let remote = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "remote_lookup",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"$ref": "https://schemas.example/query.json"}
                }
            }
        }]
    });
    let prepared = policy
        .prepare(
            CodexRequestTransport::Responses,
            remote,
            CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a remote-ref tool must be dropped, not fail the whole request");

    assert_eq!(
        prepared.body["tools"],
        json!([]),
        "remote refs cannot reach Moonshot; the tool must be dropped"
    );
}

#[test]
fn provider_override_tools_are_dropped_when_invalid_after_the_final_body_merge() {
    let mut provider = third_party_provider("openai_responses");
    provider
        .meta
        .as_mut()
        .expect("provider meta")
        .local_proxy_request_overrides
        .as_mut()
        .expect("provider overrides")
        .body = Some(json!({
        "additional_tools": [{
            "namespace": "settings",
            "tools": [{
                "type": "function",
                "name": "save_provider",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "mode": {"const": "save", "pattern": "^save$"}
                    },
                    "required": ["mode"]
                }
            }]
        }]
    }));
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");

    let body = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            json!({"model": "visible-model", "input": "probe"}),
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("an invalid provider override tool must be dropped, not fail the request");

    assert_eq!(
        body["additional_tools"][0]["namespace"],
        json!("settings"),
        "the namespace wrapper must survive the tool-level drop"
    );
    assert_eq!(
        body["additional_tools"][0]["tools"],
        json!([]),
        "the invalid tool must not be sent in a loosened form"
    );
}

#[test]
fn moonshot_schema_drops_required_property_forbidden_by_additional_properties() {
    let provider = third_party_provider("openai_responses");
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");
    let request = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "closed_required_property",
            "parameters": {
                "type": "object",
                "properties": {},
                "required": ["missing"],
                "additionalProperties": false
            }
        }]
    });

    let body = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            request,
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("a required property forbidden by the source schema must fail open");

    assert_eq!(
        body["tools"],
        json!([]),
        "the unsatisfiable tool must be dropped instead of failing the request"
    );
}

#[test]
fn moonshot_schema_preserves_required_property_additional_properties_constraint() {
    let provider = third_party_provider("openai_responses");
    let policy = CodexThirdPartyRequestPolicy::compile(&provider)
        .expect("compile third-party request policy");
    let request = json!({
        "model": "visible-model",
        "input": "probe",
        "tools": [{
            "type": "function",
            "name": "typed_required_property",
            "parameters": {
                "type": "object",
                "required": ["payload"],
                "additionalProperties": {
                    "type": "string",
                    "minLength": 2
                }
            }
        }]
    });

    let prepared = policy
        .finalize_body(
            CodexRequestTransport::Responses,
            request,
            &CodexRequestOptions {
                tool_schema_dialect: Some(ToolSchemaDialect::MoonshotMfjs),
                ..CodexRequestOptions::default()
            },
        )
        .expect("the additionalProperties schema can be copied exactly");

    assert_eq!(
        prepared["tools"][0]["parameters"]["properties"]["payload"],
        json!({"type": "string", "minLength": 2})
    );
}

fn grouped_provider() -> Provider {
    let mut provider = third_party_provider("openai_responses");
    provider.settings_config["codexApiKeyGroupMode"] = json!("isolated");
    provider.settings_config["codexApiKeyGroups"] = json!([
        {"id":"astra","apiKeys":["astra-secret"],"models":["upstream/model-v2"]},
        {"id":"nova","apiKeys":["nova-secret"],"models":["upstream/model-v2"]}
    ]);
    provider.settings_config["modelCatalog"] = json!({"models": [
        {"model":"visible-model--ccg-astra","upstreamModel":"upstream/model-v2","apiKeyGroupId":"astra","apiKeyGroupGenerated":true},
        {"model":"visible-model--ccg-nova","upstreamModel":"upstream/model-v2","apiKeyGroupId":"nova","apiKeyGroupGenerated":true}
    ]});
    provider
}

#[test]
fn grouped_credentials_change_policy_fingerprint_and_auth_headers() {
    let provider = grouped_provider();
    let astra = CodexThirdPartyRequestPolicy::compile_for_model(
        &provider,
        Some("visible-model--ccg-astra"),
        Some("upstream/model-v2"),
    )
    .expect("astra policy compiles");
    let nova = CodexThirdPartyRequestPolicy::compile_for_model(
        &provider,
        Some("visible-model--ccg-nova"),
        Some("upstream/model-v2"),
    )
    .expect("nova policy compiles");

    assert_ne!(
        astra.credential_fingerprint(),
        nova.credential_fingerprint()
    );
    let astra_headers = astra.auth_header_pairs();
    let nova_headers = nova.auth_header_pairs();
    assert!(astra_headers
        .iter()
        .any(|(name, value)| { name == AUTHORIZATION && value == "Bearer astra-secret" }));
    assert!(nova_headers
        .iter()
        .any(|(name, value)| { name == AUTHORIZATION && value == "Bearer nova-secret" }));
}

#[test]
fn grouped_credential_selection_survives_full_url_recompile() {
    let provider = grouped_provider();
    let policy = CodexThirdPartyRequestPolicy::compile_for_model(
        &provider,
        Some("visible-model--ccg-astra"),
        Some("upstream/model-v2"),
    )
    .expect("group policy compiles");
    let before = policy.auth_header_pairs();
    let after = policy
        .clone()
        .with_full_url(true)
        .expect("full URL policy compiles")
        .auth_header_pairs();
    assert_eq!(before, after);
}

#[test]
fn grouped_protocol_lookups_and_full_url_projections_do_not_advance_rotation() {
    for mode in ["isolated", "round_robin"] {
        let mut provider = grouped_provider();
        provider.id = format!("grouped-protocol-lookups-{mode}");
        provider.settings_config["codexApiKeyGroupMode"] = json!(mode);
        provider.settings_config["codexApiKeyGroups"] = json!([
            {"id":"astra","apiKeys":["fixture-a","fixture-b"],"models":["upstream/model-v2"]}
        ]);
        if mode == "round_robin" {
            provider.settings_config["modelCatalog"]["models"] = json!([
                {"model":"visible-model", "upstreamModel":"upstream/model-v2"}
            ]);
            provider.settings_config["auth"] = json!({});
        }
        let model = if mode == "isolated" {
            "visible-model--ccg-astra"
        } else {
            "visible-model"
        };
        let wire = "upstream/model-v2";
        let compile = || {
            CodexThirdPartyRequestPolicy::compile_for_model(&provider, Some(model), Some(wire))
                .unwrap()
        };
        let first = compile();
        for _ in 0..8 {
            assert!(CodexThirdPartyRequestPolicy::compile_for_protocol_lookup(
                &provider, model, wire
            )
            .is_err());
            assert_eq!(
                first
                    .clone()
                    .with_full_url(true)
                    .unwrap()
                    .auth_header_pairs(),
                first.auth_header_pairs()
            );
        }
        assert_ne!(
            compile().credential_fingerprint(),
            first.credential_fingerprint()
        );
        assert_eq!(
            compile().credential_fingerprint(),
            first.credential_fingerprint()
        );
    }
}

#[test]
fn selected_auth_request_policy_keeps_the_exact_credential_without_advancing_rotation() {
    let mut provider = grouped_provider();
    provider.id = "selected-auth-request-policy".to_string();
    provider.settings_config["codexApiKeyGroups"][0]["strategy"] = json!("round_robin");
    provider.settings_config["codexApiKeyGroups"][0]["apiKeys"] = json!(["fixture-a", "fixture-b"]);
    let model = "visible-model--ccg-astra";
    let wire = "upstream/model-v2";
    let candidates = super::CodexAdapter::new()
        .resolve_auth_candidates_for_request_model(&provider, Some(model), Some(wire))
        .unwrap();
    let mut policies = candidates.into_iter().map(|auth| {
        CodexThirdPartyRequestPolicy::compile_for_selected_auth(&provider, Some(model), auth)
            .unwrap()
    });
    let first = policies.next().unwrap();
    let second = policies.next().unwrap();
    assert!(policies.next().is_none());
    assert_ne!(
        first.credential_fingerprint(),
        second.credential_fingerprint()
    );
    assert_ne!(first.fingerprint(), second.fingerprint());
    assert_ne!(first.auth_header_pairs(), second.auth_header_pairs());
    let next_live =
        CodexThirdPartyRequestPolicy::compile_for_model(&provider, Some(model), Some(wire))
            .unwrap();
    assert_eq!(
        second.credential_fingerprint(),
        next_live.credential_fingerprint()
    );
    assert_eq!(second.auth_header_pairs(), next_live.auth_header_pairs());
}
