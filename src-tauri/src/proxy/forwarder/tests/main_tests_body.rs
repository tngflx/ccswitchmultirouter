use super::*;
mod retry_policy_tests;
use crate::provider::{CodexTrafficPolicy, LocalProxyRequestOverrides, ProviderMeta};
use crate::proxy::providers::codex_oauth_auth::CodexAccountPoolEntry;
use crate::{
    database::Database,
    protocol_compatibility::{
        compile_provider_probe_candidate_for_model, ProbeReadiness,
        ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord, TransportKind,
    },
};
use axum::http::header::{HeaderValue, ACCEPT};
use axum::http::HeaderMap;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::StatusCode;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn safe_test_codex_traffic_policy() -> super::super::codex_traffic_policy::ResolvedCodexTrafficPolicy
{
    let provider = Provider::with_id(
        "test".to_string(),
        "test".to_string(),
        json!({"base_url": "https://example.test"}),
        None,
    );
    super::super::codex_traffic_policy::resolve_codex_traffic_policy(&provider)
}

fn admission_test_provider() -> Provider {
    let mut provider = Provider::with_id(
        "admission-retry-test".to_string(),
        "Admission retry test".to_string(),
        json!({"base_url":"https://example.test"}),
        None,
    );
    provider.meta = Some(ProviderMeta {
        codex_traffic_policy: Some(CodexTrafficPolicy {
            admission_enabled: Some(true),
            max_in_flight: Some(1),
            max_queue_wait_ms: Some(100),
            ..Default::default()
        }),
        ..Default::default()
    });
    provider
}

#[tokio::test(start_paused = true)]
async fn admission_shares_two_slots_across_five_ten_and_twenty_sessions() {
    for count in [5, 10, 20] {
        let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
        let mut provider = admission_test_provider();
        let policy = provider
            .meta
            .as_mut()
            .unwrap()
            .codex_traffic_policy
            .as_mut()
            .unwrap();
        policy.max_in_flight = Some(2);
        policy.max_queue_wait_ms = None;
        let warmup = router
            .acquire_codex_route_admission(&provider, "codex")
            .await
            .unwrap()
            .unwrap();
        drop(warmup);
        router.record_codex_route_success(&provider).await;
        tokio::time::advance(Duration::from_secs(120)).await;
        for _ in 1..6 {
            router.record_codex_route_success(&provider).await;
        }
        let mut tasks = tokio::task::JoinSet::new();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = tokio::time::Instant::now();
        for i in 0..count {
            let active = active.clone();
            let router = router.clone();
            let provider = provider.clone();
            tasks.spawn(async move {
                use std::sync::atomic::Ordering::SeqCst;
                let _permit = router
                    .acquire_codex_session_admission(&provider, "codex", &format!("session-{i}"))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(active.fetch_add(1, SeqCst) < 2);
                tokio::time::sleep(Duration::from_secs(if i < 2 { 45 } else { 20 })).await;
                active.fetch_sub(1, SeqCst);
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        assert!(start.elapsed() >= Duration::from_secs(45));
        assert!(start.elapsed() <= Duration::from_secs(240));
    }
}

#[test]
fn admission_joins_subagent_to_its_parent_without_reading_history() {
    let mut headers = HeaderMap::new();
    headers.insert("x-openai-subagent", HeaderValue::from_static("worker"));
    let body = json!({"client_metadata":{"x-codex-parent-thread-id":"family"}});
    assert_eq!(admission_session("child", &headers, &body), "family");
    headers.insert(
        "x-codex-parent-thread-id",
        HeaderValue::from_static("header"),
    );
    assert_eq!(admission_session("child", &headers, &body), "header");
    assert_eq!(
        admission_session("main", &HeaderMap::new(), &json!({})),
        "main"
    );
}

#[test]
fn subagent_history_rehydration_is_disabled_at_the_forwarding_boundary() {
    let mut headers = HeaderMap::new();
    headers.insert("x-openai-subagent", HeaderValue::from_static("worker"));
    let child = json!({
        "previous_response_id": "parent-response",
        "client_metadata": {"x-openai-subagent": "collab_spawn"},
        "input": [{"type": "message", "role": "user", "content": []}]
    });

    assert!(!should_restore_codex_chat_history(&headers, &child));
    let mut identified_child = child.clone();
    identified_child["client_metadata"]["thread_id"] = json!("child-thread");
    assert!(should_restore_codex_chat_history(
        &headers,
        &identified_child
    ));
    assert!(should_restore_codex_chat_history(
        &HeaderMap::new(),
        &json!({"previous_response_id": "parent-response", "input": []})
    ));
}

async fn half_open_admission_timeout_fixture() -> (
    RequestForwarder,
    Provider,
    super::super::codex_admission::AdmissionPermit,
) {
    let mut forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    forwarder.max_attempts = 1;
    let provider = admission_test_provider();
    forwarder
        .router
        .database()
        .save_provider("codex", &provider)
        .expect("save provider");
    let mut config = forwarder
        .router
        .database()
        .get_proxy_config_for_app("codex")
        .await
        .expect("read Codex proxy config");
    config.circuit_failure_threshold = 1;
    config.circuit_timeout_seconds = 0;
    forwarder
        .router
        .database()
        .update_proxy_config_for_app(config)
        .await
        .expect("configure immediate half-open");
    forwarder
        .router
        .record_result(
            &provider.id,
            "codex",
            false,
            false,
            Some("fixture failure".to_string()),
        )
        .await
        .expect("open circuit");
    let permit = forwarder
        .router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .expect("hold admission gate")
        .expect("admission permit");
    (forwarder, provider, permit)
}

fn test_provider_with_type(provider_type: Option<&str>) -> Provider {
    Provider {
        id: "provider-1".to_string(),
        name: "Provider 1".to_string(),
        settings_config: json!({}),
        website_url: None,
        category: None,
        created_at: None,
        sort_index: None,
        notes: None,
        meta: provider_type.map(|value| crate::provider::ProviderMeta {
            provider_type: Some(value.to_string()),
            ..Default::default()
        }),
        icon: None,
        icon_color: None,
        in_failover_queue: false,
    }
}

#[test]
fn provider_attempt_body_borrows_history_and_isolates_bedrock_on_failover() {
    let body = json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "replayed history ".repeat(8192)}]
    });
    let ordinary = test_provider_with_type(None);
    let mut bedrock = test_provider_with_type(None);
    bedrock.settings_config = json!({"env": {"CLAUDE_CODE_USE_BEDROCK": "1"}});
    let config = OptimizerConfig {
        enabled: true,
        ..Default::default()
    };

    let optimized = prepare_provider_attempt_body(&body, &bedrock, &config);
    assert_eq!(optimized["thinking"]["type"], "adaptive");
    assert!(body.get("thinking").is_none());

    let mut failover = prepare_provider_attempt_body(&body, &ordinary, &config);
    assert!(std::ptr::eq(failover.as_ref(), &body));
    failover.to_mut()["model"] = json!("retry-model");
    assert_eq!(body["model"], "claude-sonnet-4-6");
    assert_eq!(optimized["model"], "claude-sonnet-4-6");
    assert_model_projection_materialization_work_bounds();
}

fn assert_model_projection_materialization_work_bounds() {
    use super::super::providers::CODEX_MODEL_RESOLUTION_INPUT;

    for history_bytes in [1024, 1024 * 1024] {
        for candidate_count in [2, 8] {
            let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
            let direct = Provider::with_id(
                "projection-direct".to_string(),
                "Projection Direct".to_string(),
                json!({"model":"wire-direct", "apiFormat":"openai_responses", "base_url":"https://fixture.invalid/v1"}),
                None,
            );
            let target = Provider::with_id(
                "projection-target".to_string(),
                "Projection Target".to_string(),
                json!({"model":"wire-target", "apiFormat":"openai_responses", "base_url":"https://target.fixture.invalid/v1"}),
                None,
            );
            forwarder
                .router
                .database()
                .save_provider("codex", &target)
                .unwrap();
            let router = Provider::with_id(
                "projection-router".to_string(),
                "Projection Router".to_string(),
                json!({"codexRouting":{"enabled":true, "routes":[{
                    "id":"projection-route", "enabled":true,
                    "targetProviderId":"projection-target",
                    "match":{"models":["public-model"]},
                    "upstream":{"apiFormat":"openai_responses"}
                }]}}),
                None,
            );
            let body = json!({
                "model":"public-model",
                "input":[{"role":"user", "content":"x".repeat(history_bytes)}],
                "tools":[{"type":"function", "name":"fixture", "description":"t".repeat(history_bytes)}]
            });
            let input = body["input"][0]["content"].as_str().unwrap();
            let input_ptr = input.as_ptr();
            let routes = build_forward_attempt_providers_preserving_codex_router_context(
                &AppType::Codex,
                &[router],
                &body,
            );
            assert_eq!(routes.len(), 1);
            let candidates = [direct, routes[0].clone()];
            CODEX_MODEL_RESOLUTION_INPUT.with(|work| work.set((0, 0)));
            for candidate in candidates.iter().cycle().take(candidate_count) {
                let effective = forwarder
                    .materialize_codex_forward_attempt_provider(
                        &AppType::Codex,
                        candidate,
                        &body,
                        "/responses",
                    )
                    .unwrap();
                assert!(effective.settings_config.get("base_url").is_some());
            }
            // The resolver API borrows only a model string. These counters
            // bound projection calls/identity bytes, not Value::clone calls.
            CODEX_MODEL_RESOLUTION_INPUT.with(|work| {
                assert_eq!(
                    work.get(),
                    (candidate_count, candidate_count * "public-model".len())
                );
            });
            assert_eq!(body["model"], "public-model");
            assert_eq!(
                body["input"][0]["content"].as_str().unwrap().as_ptr(),
                input_ptr
            );
            assert_eq!(input.len(), history_bytes);
        }
    }
}

fn test_codex_official_provider() -> Provider {
    let mut provider = test_provider_with_type(None);
    provider.id = crate::database::CODEX_OFFICIAL_PROVIDER_ID.to_string();
    provider.category = Some("official".to_string());
    provider
}

fn test_codex_pool_candidate(account_id: &str, generation: u64) -> Provider {
    let mut provider = test_provider_with_type(None);
    provider.id = format!("codex-router::account::{account_id}");
    provider.category = Some("official".to_string());
    provider.settings_config[CODEX_ACCOUNT_POOL_ENABLED] = Value::Bool(true);
    provider.settings_config["codexPoolAccountId"] = Value::String(account_id.to_string());
    provider.settings_config["codexPoolCredentialGeneration"] = Value::Number(generation.into());
    provider
}

fn verified_qwen_hosted_profile(db: &Database) -> Provider {
    let mut provider = test_provider_with_type(None);
    provider.id = "qwen-provider".to_string();
    provider.settings_config = json!({
        "auth": {"OPENAI_API_KEY": "probe-secret"},
        "config": "model = \"qwen-mapped\"
base_url = \"https://qwen.example/v1\"
wire_api = \"chat\"
",
        "base_url": "https://qwen.example/v1"
    });
    let target = compile_provider_probe_candidate_for_model(
        &provider,
        "qwen-public".to_string(),
        "qwen-mapped".to_string(),
    )
    .expect("compile profile Provider policy")
    .target_key(TransportKind::OpenAiChat)
    .expect("profile target");
    let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
        "selected_transport": "open_ai_chat",
        "readiness": "verified",
        "branches": [{
            "assessment": {
                "transport": "open_ai_chat",
                "baseline": "passed",
                "streaming": "passed",
                "forced_tool": "passed",
                "continuation": "passed"
            },
            "reasoning_shape": {
                "semantic": "readable",
                "source": "reasoning_content",
                "pre_tool_visible_content": "absent"
            },
            "evidence": []
        }]
    }))
    .expect("verified profile");
    assert_eq!(result.readiness, ProbeReadiness::Verified);
    db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
        target, result, 100, 200,
    ))
    .expect("save profile");
    provider
}

fn save_verified_transport_profile(
    db: &Database,
    provider: &Provider,
    public_model: &str,
    upstream_model: &str,
    transport: TransportKind,
) {
    let target = compile_provider_probe_candidate_for_model(
        provider,
        public_model.to_string(),
        upstream_model.to_string(),
    )
    .expect("compile per-model request policy")
    .target_key(transport)
    .expect("build per-model target");
    let transport_json = match transport {
        TransportKind::OpenAiChat => "open_ai_chat",
        TransportKind::OpenAiResponses => "open_ai_responses",
    };
    let result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
        "selected_transport": transport_json,
        "readiness": "verified",
        "branches": [{
            "assessment": {
                "transport": transport_json,
                "baseline": "passed",
                "streaming": "passed",
                "forced_tool": "passed",
                "continuation": "passed"
            },
            "reasoning_shape": {
                "semantic": "summary",
                "source": "native_responses",
                "pre_tool_visible_content": "absent"
            },
            "evidence": []
        }]
    }))
    .expect("verified per-model profile");
    let now = chrono::Utc::now().timestamp();
    db.save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
        target,
        result,
        now,
        now + 3_600,
    ))
    .expect("save per-model profile");
}

#[tokio::test]
async fn hosted_streaming_wiring_uses_verified_raw_reasoning_projection() {
    let db = Database::memory().expect("memory database");
    let provider = verified_qwen_hosted_profile(&db);
    let initial: ChatSseStream = Box::pin(futures::stream::iter(vec![Ok::<_, std::io::Error>(
            Bytes::from_static(
                b"data: {\"id\":\"chatcmpl_hosted_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need search.\"}}]}

data: {\"id\":\"chatcmpl_hosted_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}

data: [DONE]

",
            ),
        )]));

    let bytes = create_hosted_codex_chat_sse_stream_from_verified_profile(
        initial,
        CodexToolContext::default(),
        &provider,
        "qwen-public",
        "qwen-mapped",
        Arc::new(db),
        200,
        false,
        None,
        |_calls, _assistant| async { Ok::<Option<ChatSseStream>, String>(None) },
    )
    .map(|item| item.expect("converted hosted SSE"))
    .collect::<Vec<_>>()
    .await;
    let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

    assert!(response.contains("event: response.reasoning_text.delta"));
    assert!(!response.contains("event: response.reasoning_summary_text.delta"));
    assert!(response.contains("Visible answer."));
}

#[tokio::test]
async fn hosted_streaming_wiring_never_manufactures_summary_from_raw_reasoning() {
    let db = Database::memory().expect("memory database");
    let provider = verified_qwen_hosted_profile(&db);
    let initial: ChatSseStream = Box::pin(futures::stream::iter(vec![Ok::<_, std::io::Error>(
            Bytes::from_static(
                b"data: {\"id\":\"chatcmpl_hosted_desktop\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Need search.\"}}]}

data: {\"id\":\"chatcmpl_hosted_desktop\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}

data: [DONE]

",
            ),
        )]));

    let bytes = create_hosted_codex_chat_sse_stream_from_verified_profile(
        initial,
        CodexToolContext::default(),
        &provider,
        "qwen-public",
        "qwen-mapped",
        Arc::new(db),
        200,
        false,
        None,
        |_calls, _assistant| async { Ok::<Option<ChatSseStream>, String>(None) },
    )
    .map(|item| item.expect("converted hosted SSE"))
    .collect::<Vec<_>>()
    .await;
    let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

    assert!(response.contains("event: response.reasoning_text.delta"));
    assert!(!response.contains("event: response.reasoning_summary_text.delta"));
    assert!(response.contains("Visible answer."));
}

#[test]
fn raw_official_provider_requires_materialization_before_account_pool() {
    let native = test_codex_official_provider();
    assert!(!provider_requests_codex_account_pool(&native));

    let mut pooled = test_codex_official_provider();
    pooled.settings_config[CODEX_ACCOUNT_POOL_ENABLED] = Value::Bool(true);
    assert!(provider_requests_codex_account_pool(&pooled));
}

#[test]
fn codex_account_pool_works_without_multirouter() {
    let mut official = test_codex_official_provider();
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::AccountPool,
            account_id: None,
        }),
        ..Default::default()
    });

    let materialized = crate::proxy::providers::materialize_codex_official_auth(&official, None);
    assert!(materialized.settings_config.get("codexRouting").is_none());
    assert!(provider_requests_codex_account_pool(&materialized));

    let entries = [
        CodexAccountPoolEntry {
            account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
            enabled: true,
            reserve_percent: 5.0,
        },
        CodexAccountPoolEntry {
            account_id: "managed-account".to_string(),
            enabled: true,
            reserve_percent: 5.0,
        },
    ];
    let candidates = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            materialize_codex_account_pool_candidate(&materialized, entry, index as u64 + 1)
        })
        .collect::<Vec<_>>();

    assert_eq!(
        candidates
            .iter()
            .filter_map(|provider| provider.settings_config["codexPoolAccountId"].as_str())
            .collect::<Vec<_>>(),
        vec![NATIVE_CODEX_ACCOUNT_ID, "managed-account"]
    );
}

#[test]
fn raw_codex_path_materializes_standalone_official_auth_before_forwarding() {
    let mut official = test_codex_official_provider();
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
            account_id: Some("raw-account".to_string()),
        }),
        ..Default::default()
    });

    let effective = materialize_direct_codex_official_providers(
        &AppType::Codex,
        std::slice::from_ref(&official),
    );

    assert_eq!(effective.len(), 1);
    assert_eq!(
        effective[0]
            .meta
            .as_ref()
            .and_then(|meta| meta.auth_binding.as_ref())
            .and_then(|binding| binding.account_id.as_deref()),
        Some("raw-account")
    );
    assert_eq!(
        effective[0]
            .meta
            .as_ref()
            .and_then(|meta| meta.provider_type.as_deref()),
        Some("codex_oauth")
    );
}

#[tokio::test]
async fn raw_compact_fixed_official_oauth_forwards_managed_identity_not_desktop_identity() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw compact upstream");
    let upstream = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let capture = tokio::spawn(capture_single_http_request(listener));

    let temp = tempfile::tempdir().expect("OAuth test directory");
    let manager = CodexOAuthManager::new(temp.path().to_path_buf());
    manager
        .seed_test_account("managed-local-id", "managed-access-token")
        .await
        .expect("seed managed OAuth account");
    let mut official = test_codex_official_provider();
    official.settings_config["codexTestBaseUrl"] = json!(upstream);
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::ManagedOauth,
            account_id: Some("managed-local-id".to_string()),
        }),
        ..Default::default()
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer desktop-access-token"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_static("desktop-workspace-id"),
    );
    let body = Bytes::from_static(br#"{"model":"gpt-6-astra","input":[]}"#);
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.codex_oauth_test_manager = Some(Arc::new(RwLock::new(manager)));

    forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses/compact?conversation=1",
            json!({"model":"gpt-6-astra"}),
            body.clone(),
            headers,
            Extensions::new(),
            vec![official],
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "forward fixed managed OAuth compact request: {}",
                error.error
            )
        });

    let (headers, captured_body) = capture.await.expect("capture task");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer managed-access-token"));
    assert!(headers.contains("chatgpt-account-id: managed-local-id"));
    assert!(!headers.contains("desktop-access-token"));
    assert!(!headers.contains("desktop-workspace-id"));
    assert_eq!(captured_body, body);
}

#[tokio::test]
async fn raw_compact_desktop_official_forwards_only_the_desktop_identity() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind Desktop raw compact upstream");
    let upstream = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let capture = tokio::spawn(capture_single_http_request(listener));

    let mut official = test_codex_official_provider();
    official.settings_config["codexTestBaseUrl"] = json!(upstream);
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::DesktopCurrentLogin,
            account_id: None,
        }),
        ..Default::default()
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer desktop-access-token"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_static("desktop-workspace-id"),
    );
    let body = Bytes::from_static(br#"{"model":"gpt-6-astra","input":[]}"#);
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));

    forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses/compact",
            json!({"model":"gpt-6-astra"}),
            body.clone(),
            headers,
            Extensions::new(),
            vec![official],
        )
        .await
        .unwrap_or_else(|error| panic!("forward Desktop compact request: {}", error.error));

    let (headers, captured_body) = capture.await.expect("capture task");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer desktop-access-token"));
    assert!(headers.contains("chatgpt-account-id: desktop-workspace-id"));
    assert!(!headers.contains("proxy_managed"));
    assert_eq!(captured_body, body);
}

#[tokio::test]
async fn raw_compact_official_pool_expands_and_forwards_real_managed_candidate() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind pooled raw compact upstream");
    let upstream = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let capture = tokio::spawn(capture_single_http_request(listener));

    let temp = tempfile::tempdir().expect("OAuth pool test directory");
    let manager = CodexOAuthManager::new(temp.path().to_path_buf());
    manager
        .seed_test_account("default-local-id", "default-access-token")
        .await
        .expect("seed default OAuth account outside the pool");
    manager
        .seed_test_account("pool-local-id", "pool-access-token")
        .await
        .expect("seed pooled OAuth account");
    manager
        .set_account_pool_policy(
            crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy {
                enabled: true,
                entries: vec![
                    CodexAccountPoolEntry {
                        account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                        enabled: false,
                        reserve_percent: 0.0,
                    },
                    CodexAccountPoolEntry {
                        account_id: "default-local-id".to_string(),
                        enabled: false,
                        reserve_percent: 0.0,
                    },
                    CodexAccountPoolEntry {
                        account_id: "pool-local-id".to_string(),
                        enabled: true,
                        reserve_percent: 0.0,
                    },
                ],
                desktop_account_id: None,
                ..Default::default()
            },
        )
        .await
        .expect("enable managed-only account pool");
    manager.mark_pool_quota_attempted("pool-local-id").await;
    let mut official = test_codex_official_provider();
    official.settings_config["codexTestBaseUrl"] = json!(upstream);
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::AccountPool,
            account_id: None,
        }),
        ..Default::default()
    });
    let body = Bytes::from_static(br#"{"model":"gpt-6-astra","input":[]}"#);
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.current_provider_id_at_start = official.id.clone();
    forwarder.codex_oauth_test_manager = Some(Arc::new(RwLock::new(manager)));

    let result = forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses/compact",
            json!({"model":"gpt-6-astra"}),
            body.clone(),
            HeaderMap::new(),
            Extensions::new(),
            vec![official],
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "forward pooled managed OAuth compact request: {}",
                error.error
            )
        });

    let (persistent_provider_id, _) =
        crate::proxy::providers::codex_route_persistent_provider(&result.provider);
    assert_eq!(persistent_provider_id, "codex-official");
    let status = forwarder.status.read().await;
    assert_eq!(
        status.current_provider_id.as_deref(),
        Some("codex-official")
    );
    assert_eq!(status.failover_count, 0);
    drop(status);
    assert_eq!(
        forwarder
            .current_providers
            .read()
            .await
            .get("codex")
            .map(|(id, _)| id.as_str()),
        Some("codex-official")
    );

    let (headers, captured_body) = capture.await.expect("capture task");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer pool-access-token"));
    assert!(headers.contains("chatgpt-account-id: pool-local-id"));
    assert_eq!(captured_body, body);
}

#[tokio::test]
async fn raw_compact_official_pool_native_candidate_preserves_only_desktop_identity() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind native pooled raw compact upstream");
    let upstream = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let capture = tokio::spawn(capture_single_http_request(listener));

    let temp = tempfile::tempdir().expect("native OAuth pool test directory");
    let manager = CodexOAuthManager::new(temp.path().to_path_buf());
    manager
        .seed_test_account("managed-default-id", "managed-default-token")
        .await
        .expect("seed managed default account outside the native pool");
    manager
        .set_account_pool_policy(
            crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy {
                enabled: true,
                entries: vec![
                    CodexAccountPoolEntry {
                        account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                        enabled: true,
                        reserve_percent: 0.0,
                    },
                    CodexAccountPoolEntry {
                        account_id: "managed-default-id".to_string(),
                        enabled: false,
                        reserve_percent: 0.0,
                    },
                ],
                desktop_account_id: Some("desktop-workspace-id".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("enable native-only account pool");
    let _ = manager
        .ordered_pool_entries("", Some("Bearer desktop-access-token"))
        .await;
    manager
        .mark_pool_quota_attempted(NATIVE_CODEX_ACCOUNT_ID)
        .await;
    let mut official = test_codex_official_provider();
    official.settings_config["codexTestBaseUrl"] = json!(upstream);
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::AccountPool,
            account_id: None,
        }),
        ..Default::default()
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer desktop-access-token"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_static("desktop-workspace-id"),
    );
    let body = Bytes::from_static(br#"{"model":"gpt-6-astra","input":[]}"#);
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder.current_provider_id_at_start = official.id.clone();
    forwarder.codex_oauth_test_manager = Some(Arc::new(RwLock::new(manager)));

    let result = forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses/compact",
            json!({"model":"gpt-6-astra"}),
            body.clone(),
            headers,
            Extensions::new(),
            vec![official],
        )
        .await
        .unwrap_or_else(|error| panic!("forward native pooled compact request: {}", error.error));

    let (persistent_provider_id, _) =
        crate::proxy::providers::codex_route_persistent_provider(&result.provider);
    assert_eq!(persistent_provider_id, "codex-official");
    let status = forwarder.status.read().await;
    assert_eq!(
        status.current_provider_id.as_deref(),
        Some("codex-official")
    );
    assert_eq!(status.failover_count, 0);
    drop(status);

    let (headers, captured_body) = capture.await.expect("capture task");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer desktop-access-token"));
    assert!(headers.contains("chatgpt-account-id: desktop-workspace-id"));
    assert!(!headers.contains("managed-default-token"));
    assert!(!headers.contains("managed-default-id"));
    assert_eq!(captured_body, body);
}

#[tokio::test]
async fn raw_compact_multirouter_official_pool_resolves_route_before_pool_expansion() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind routed pooled raw compact upstream");
    let upstream = format!(
        "http://{}",
        listener.local_addr().expect("upstream address")
    );
    let capture = tokio::spawn(capture_single_http_request(listener));

    let temp = tempfile::tempdir().expect("routed OAuth pool test directory");
    let manager = CodexOAuthManager::new(temp.path().to_path_buf());
    manager
        .seed_test_account("default-local-id", "default-access-token")
        .await
        .expect("seed default OAuth account outside the routed pool");
    manager
        .seed_test_account("pool-local-id", "pool-access-token")
        .await
        .expect("seed routed pooled OAuth account");
    manager
        .set_account_pool_policy(
            crate::proxy::providers::codex_oauth_auth::CodexAccountPoolPolicy {
                enabled: true,
                entries: vec![
                    CodexAccountPoolEntry {
                        account_id: NATIVE_CODEX_ACCOUNT_ID.to_string(),
                        enabled: false,
                        reserve_percent: 0.0,
                    },
                    CodexAccountPoolEntry {
                        account_id: "default-local-id".to_string(),
                        enabled: false,
                        reserve_percent: 0.0,
                    },
                    CodexAccountPoolEntry {
                        account_id: "pool-local-id".to_string(),
                        enabled: true,
                        reserve_percent: 0.0,
                    },
                ],
                desktop_account_id: None,
                ..Default::default()
            },
        )
        .await
        .expect("enable routed managed-only account pool");
    manager.mark_pool_quota_attempted("pool-local-id").await;

    let mut official = test_codex_official_provider();
    official.settings_config["codexTestBaseUrl"] = json!(upstream);
    official.settings_config["base_url"] = json!(upstream);
    official.settings_config["modelCatalog"] = json!({
        "models": [{"model": "gpt-6-astra"}]
    });
    official.meta = Some(ProviderMeta {
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::AccountPool,
            account_id: None,
        }),
        ..Default::default()
    });
    let mut router = test_provider_with_type(None);
    router.id = "codex-multirouter".to_string();
    router.name = "Codex MultiRouter".to_string();
    router.settings_config = json!({
        "codexRouting": {
            "schemaVersion": 2,
            "enabled": true,
            "routes": [{
                "id": "official",
                "enabled": true,
                "targetProviderId": "codex-official",
                "modelSelection": {
                    "mode": "include",
                    "models": ["gpt-6-astra"]
                }
            }]
        }
    });
    let body = Bytes::from_static(br#"{"model":"gpt-6-astra","input":[]}"#);
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::from_secs(5));
    forwarder
        .router
        .database()
        .save_provider("codex", &official)
        .expect("save canonical official pool provider");
    forwarder.codex_oauth_test_manager = Some(Arc::new(RwLock::new(manager)));

    forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses/compact",
            json!({"model":"gpt-6-astra"}),
            body.clone(),
            HeaderMap::new(),
            Extensions::new(),
            vec![router],
        )
        .await
        .unwrap_or_else(|error| {
            panic!(
                "forward routed pooled managed OAuth compact request: {}",
                error.error
            )
        });

    let (headers, captured_body) = capture.await.expect("capture task");
    let headers = headers.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer pool-access-token"));
    assert!(headers.contains("chatgpt-account-id: pool-local-id"));
    assert_eq!(captured_body, body);
}

#[test]
fn raw_route_materialization_records_hit_and_miss_before_forwarding() {
    let db = Arc::new(Database::memory().expect("memory db"));
    let mut official = test_codex_official_provider();
    official.settings_config = json!({
        "base_url": "https://chatgpt.com/backend-api/codex",
        "modelCatalog": {"models": [{"model": "gpt-6-astra"}]}
    });
    official.meta = Some(ProviderMeta {
        api_format: Some("openai_responses".to_string()),
        codex_official_auth: Some(crate::provider::CodexOfficialAuthConfig {
            mode: crate::provider::CodexOfficialAuthMode::AccountPool,
            account_id: None,
        }),
        ..Default::default()
    });
    db.save_provider("codex", &official)
        .expect("save official raw route target");
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };
    let mut router = test_provider_with_type(None);
    router.id = "codex-multirouter".to_string();
    router.settings_config = json!({
        "codexRouting": {
            "schemaVersion": 2,
            "enabled": true,
            "routes": [{
                "id": "official",
                "enabled": true,
                "targetProviderId": "codex-official",
                "modelSelection": {
                    "mode": "include",
                    "models": ["gpt-6-astra"]
                }
            }]
        }
    });

    let hit = forwarder
        .materialize_codex_raw_forward_attempt_provider(
            &AppType::Codex,
            &router,
            &json!({"model": "gpt-6-astra"}),
        )
        .expect("materialize matching raw route");
    assert_eq!(hit.settings_config["codexResolvedRouteId"], "official");
    assert_eq!(hit.settings_config["codexRawRoutingConfigured"], true);
    assert_eq!(hit.settings_config["codexRawRouteMissed"], false);

    let missed = forwarder
        .materialize_codex_raw_forward_attempt_provider(
            &AppType::Codex,
            &router,
            &json!({"model": "gpt-image-future"}),
        )
        .expect("materialize unmatched raw route");
    assert_eq!(
        missed.settings_config["codexRawRouteResolutionAttempted"],
        true
    );
    assert_eq!(missed.settings_config["codexRawRoutingConfigured"], true);
    assert_eq!(missed.settings_config["codexRawRouteMissed"], true);
}

#[test]
fn account_pool_auth_materialization_does_not_override_resolved_protocol() {
    let mut provider = test_provider_with_type(None);
    provider.meta = Some(ProviderMeta {
        api_format: Some("openai_chat".to_string()),
        ..Default::default()
    });
    provider.settings_config = json!({
        "apiFormat": "openai_chat",
        "codexAccountPool": true
    });
    let entry = CodexAccountPoolEntry {
        account_id: "managed-account".to_string(),
        enabled: true,
        reserve_percent: 5.0,
    };

    let managed = materialize_codex_account_pool_candidate(&provider, &entry, 7);

    assert_eq!(
        managed
            .meta
            .as_ref()
            .and_then(|meta| meta.api_format.as_deref()),
        Some("openai_chat"),
        "auth ownership must not rewrite the compiler-resolved protocol"
    );
    assert_eq!(managed.settings_config["apiFormat"], "openai_chat");
}

#[test]
fn codex_pool_attempt_classification_maps_proxy_errors() {
    for (error, expected) in [
        (
            ProxyError::AuthError("token unavailable".to_string()),
            CodexPoolAttemptOutcome::Credential { status: None },
        ),
        (
            ProxyError::UpstreamError {
                status: 401,
                body: None,
            },
            CodexPoolAttemptOutcome::Credential { status: Some(401) },
        ),
        (
            ProxyError::UpstreamError {
                status: 403,
                body: None,
            },
            CodexPoolAttemptOutcome::Credential { status: Some(403) },
        ),
        (
            ProxyError::UpstreamError {
                status: 402,
                body: None,
            },
            CodexPoolAttemptOutcome::Quota { status: 402 },
        ),
        (
            ProxyError::UpstreamError {
                status: 429,
                body: None,
            },
            CodexPoolAttemptOutcome::Quota { status: 429 },
        ),
        (
            ProxyError::Timeout("upstream".to_string()),
            CodexPoolAttemptOutcome::Transient { status: None },
        ),
        (
            ProxyError::ForwardFailed("connect".to_string()),
            CodexPoolAttemptOutcome::Transient { status: None },
        ),
        (
            ProxyError::ProviderUnhealthy("temporary".to_string()),
            CodexPoolAttemptOutcome::Transient { status: None },
        ),
        (
            ProxyError::StreamIdleTimeout(30),
            CodexPoolAttemptOutcome::Transient { status: None },
        ),
        (
            ProxyError::UpstreamError {
                status: 500,
                body: None,
            },
            CodexPoolAttemptOutcome::Transient { status: Some(500) },
        ),
        (
            ProxyError::UpstreamError {
                status: 502,
                body: None,
            },
            CodexPoolAttemptOutcome::Transient { status: Some(502) },
        ),
        (
            ProxyError::UpstreamError {
                status: 503,
                body: None,
            },
            CodexPoolAttemptOutcome::Transient { status: Some(503) },
        ),
    ] {
        assert_eq!(classify_codex_pool_attempt(&error), expected);
    }

    for status in [400, 405, 406, 413, 414, 415, 422, 501] {
        assert_eq!(
            classify_codex_pool_attempt(&ProxyError::UpstreamError { status, body: None }),
            CodexPoolAttemptOutcome::Neutral,
            "status={status} must not mutate account health"
        );
    }
}

#[test]
fn pool_codex_auth_failures_retry_the_next_account() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let pool = test_codex_pool_candidate("acc-a", 7);

    for error in [
        ProxyError::AuthError("re-login".to_string()),
        ProxyError::UpstreamError {
            status: 401,
            body: None,
        },
        ProxyError::UpstreamError {
            status: 403,
            body: None,
        },
    ] {
        assert_eq!(
            forwarder.categorize_proxy_error(&error, &pool),
            ErrorCategory::Retryable
        );
    }
}

#[test]
fn pool_candidate_failures_do_not_affect_persistent_provider_health() {
    let pool = test_codex_pool_candidate("acc-a", 7);
    let direct = test_codex_official_provider();

    for error in [
        ProxyError::AuthError("re-login".to_string()),
        ProxyError::UpstreamError {
            status: 429,
            body: None,
        },
        ProxyError::Timeout("upstream".to_string()),
    ] {
        assert!(!retryable_failure_affects_provider_health(&pool, &error));
        assert!(retryable_failure_affects_provider_health(&direct, &error));
    }

    assert!(retryable_failure_affects_provider_health(
        &pool,
        &ProxyError::ConfigError("route configuration".to_string()),
    ));
}

#[test]
fn native_codex_auth_passthrough_is_limited_to_local_codex_requests() {
    let provider = test_codex_official_provider();
    let local_headers = HeaderMap::new();
    assert!(should_passthrough_codex_official_auth(
        &AppType::Codex,
        &provider,
        &local_headers,
    ));

    let mut external_headers = HeaderMap::new();
    external_headers.insert(
        "x-cc-switch-external-openai-api",
        HeaderValue::from_static("1"),
    );
    assert!(!should_passthrough_codex_official_auth(
        &AppType::Codex,
        &provider,
        &external_headers,
    ));
    assert!(!should_passthrough_codex_official_auth(
        &AppType::Claude,
        &provider,
        &local_headers,
    ));
}

#[test]
fn codex_auth_ownership_pool_managed_candidate_does_not_reuse_desktop_bearer() {
    let headers = HeaderMap::new();
    let mut managed = test_codex_official_provider();
    managed.settings_config[CODEX_ACCOUNT_POOL_ENABLED] = Value::Bool(true);
    managed.settings_config["codexNativeAuthPassthrough"] = Value::Bool(false);
    managed.meta = Some(crate::provider::ProviderMeta {
        provider_type: Some("codex_oauth".to_string()),
        ..Default::default()
    });
    assert!(crate::proxy::providers::is_codex_official_provider(
        &managed
    ));
    assert!(
        !should_passthrough_codex_official_auth(&AppType::Codex, &managed, &headers),
        "managed pool candidates must replace the incoming Desktop bearer"
    );

    let mut native = managed.clone();
    native.settings_config["codexNativeAuthPassthrough"] = Value::Bool(true);
    native.meta = Some(crate::provider::ProviderMeta::default());
    assert!(should_passthrough_codex_official_auth(
        &AppType::Codex,
        &native,
        &headers,
    ));
}

#[test]
fn codex_auth_ownership_proxy_mode_header_is_local_only_for_all_transports() {
    let name = http::HeaderName::from_static("x-cc-switch-proxy-mode");
    assert!(outbound_header_is_local_only(&name));
    assert!(raw_passthrough_header_should_skip(&name));

    let mut source = HeaderMap::new();
    source.insert(name.clone(), HeaderValue::from_static("router"));
    source.insert("x-user-header", HeaderValue::from_static("kept"));
    let rebuilt = build_raw_passthrough_headers(&source, &[], None, None);
    assert!(!rebuilt.contains_key(name));
    assert_eq!(
        rebuilt
            .get("x-user-header")
            .and_then(|value| value.to_str().ok()),
        Some("kept")
    );
}

#[test]
fn codex_raw_passthrough_drops_inbound_version_before_provider_overrides() {
    let mut source = HeaderMap::new();
    source.insert("version", HeaderValue::from_static("0.158.0-alpha.2.1"));
    source.insert("x-user-header", HeaderValue::from_static("kept"));

    let rebuilt = build_raw_passthrough_headers(&source, &[], None, None);

    assert!(rebuilt.get("version").is_none());
    assert_eq!(
        rebuilt.get("x-user-header"),
        Some(&HeaderValue::from_static("kept"))
    );
}

fn test_forwarder(
    non_streaming_timeout: Duration,
    streaming_first_byte_timeout: Duration,
) -> RequestForwarder {
    let db = Arc::new(Database::memory().expect("memory db"));

    RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout,
        streaming_first_byte_timeout,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    }
}

async fn capture_single_http_request(listener: tokio::net::TcpListener) -> (String, Vec<u8>) {
    capture_single_http_request_with_response(
        listener,
        Bytes::from_static(
            b"HTTP/1.1 200 OK\r
content-type: application/json\r
content-length: 2\r
connection: close\r
\r
{}",
        ),
    )
    .await
}

async fn capture_single_http_request_with_response(
    listener: tokio::net::TcpListener,
    response: Bytes,
) -> (String, Vec<u8>) {
    capture_http_request_with_response(&listener, response).await
}

async fn capture_http_request_with_response(
    listener: &tokio::net::TcpListener,
    response: Bytes,
) -> (String, Vec<u8>) {
    let (mut stream, _) = listener.accept().await.expect("accept HTTP request");
    let mut received = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        let count = stream.read(&mut chunk).await.expect("read HTTP request");
        if count == 0 {
            break;
        }
        received.extend_from_slice(&chunk[..count]);
        let Some(header_end) = received.windows(4).position(|window| {
            window
                == b"\r
\r
"
        }) else {
            continue;
        };
        let header_text = String::from_utf8_lossy(&received[..header_end]);
        let content_length = header_text
            .lines()
            .find_map(|line| {
                line.split_once(':').and_then(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
            })
            .unwrap_or(0);
        if received.len() >= header_end + 4 + content_length {
            let body = received[header_end + 4..header_end + 4 + content_length].to_vec();
            stream
                .write_all(&response)
                .await
                .expect("write HTTP response");
            return (header_text.into_owned(), body);
        }
    }
    panic!("HTTP request ended before the complete body arrived");
}

#[tokio::test]
#[serial_test::serial]
async fn sublyx_key_failover_reprepares_history_for_the_winning_credential() {
    let _test_home = crate::config::TestHomeGuard::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock Codex upstream");
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let capture = tokio::spawn(async move {
        let rejected = capture_http_request_with_response(
                &listener,
                Bytes::from_static(b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"),
            )
            .await;
        let accepted = capture_single_http_request(listener).await;
        [rejected, accepted]
    });
    let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
    let public_model = "gpt-6.1-sol--codex-key-sublyx-fixture";
    let wire_model = "gpt-6.1-sol";
    let provider = Provider::with_id(
        "sublyx-key-history-failover".into(),
        "Sublyx fixture".into(),
        json!({
            "base_url": upstream,
            "apiFormat": "openai_responses",
            "codexApiKeyGroupMode": "isolated",
            "codexApiKeyGroups": [{
                "id": "fixture",
                "apiKeys": ["fixture-key-a", "fixture-key-b"],
                "models": [wire_model],
                "strategy": "round_robin"
            }],
            "modelCatalog": {"models": [{
                "model": public_model,
                "upstreamModel": wire_model,
                "apiKeyGroupId": "fixture",
                "apiKeyGroupGenerated": true
            }]}
        }),
        None,
    );
    let verified_target = compile_provider_probe_candidate_for_model(
        &provider,
        public_model.into(),
        wire_model.into(),
    )
    .expect("compile probe policy for the first fixture key")
    .target_key(TransportKind::OpenAiResponses)
    .expect("build verified target");
    let verified_result: ProtocolCompatibilityProbeResult = serde_json::from_value(json!({
        "selected_transport": "open_ai_responses",
        "readiness": "verified",
        "branches": [{
            "assessment": {
                "transport": "open_ai_responses",
                "baseline": "passed",
                "streaming": "passed",
                "forced_tool": "passed",
                "continuation": "passed"
            },
            "reasoning_shape": {
                "semantic": "readable",
                "source": "native_responses",
                "pre_tool_visible_content": "absent"
            },
            "history_replay": "responses_reasoning_text_content",
            "evidence": []
        }]
    }))
    .expect("parse verified history replay");
    let now = chrono::Utc::now().timestamp();
    forwarder
        .router
        .database()
        .save_protocol_compatibility_result(&ProtocolCompatibilityRecord::new(
            verified_target,
            verified_result,
            now,
            now + 3_600,
        ))
        .expect("save verified history replay for the first fixture key");

    let result = forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/v1/responses",
            json!({
                "model": public_model,
                "stream": false,
                "input": [
                    {
                        "type": "reasoning",
                        "summary": [{"type": "summary_text", "text": "Fixture reasoning"}]
                    },
                    {"role": "user", "content": "Continue the fixture"}
                ]
            }),
            HeaderMap::new(),
            Extensions::new(),
            vec![provider],
        )
        .await
        .unwrap_or_else(|error| panic!("forward with second credential: {}", error.error));
    assert_eq!(result.response.status(), StatusCode::OK);
    let [(first_headers, first_body), (second_headers, second_body)] =
        capture.await.expect("capture both HTTP requests");
    assert!(first_headers
        .lines()
        .any(|header| header.eq_ignore_ascii_case("authorization: Bearer fixture-key-a")));
    assert!(second_headers
        .lines()
        .any(|header| header.eq_ignore_ascii_case("authorization: Bearer fixture-key-b")));
    let first: Value = serde_json::from_slice(&first_body).expect("first request body");
    let second: Value = serde_json::from_slice(&second_body).expect("retried request body");
    assert_eq!(first["model"], wire_model);
    assert_eq!(second["model"], wire_model);
    assert_eq!(first["input"][0]["content"][0]["text"], "Fixture reasoning");
    assert_eq!(first["input"][0]["summary"], json!([]));
    assert!(second["input"][0].get("content").is_none());
    assert_eq!(
        second["input"][0]["summary"][0]["text"],
        "Fixture reasoning"
    );
    assert_eq!(first["input"][1], second["input"][1]);
}

#[tokio::test]
async fn native_codex_chat_ingress_maps_canonical_reasoning_without_rebuilding_body() {
    for (endpoint, flat_effort) in [
        ("/chat/completions", true),
        ("/v1/chat/completions?trace=kept", false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind native Chat mock upstream");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.settings_config = json!({
            "base_url": upstream, "api_key": "REDACTED_TEST_KEY",
            "modelCatalog": {"models": [{"model": "gpt-6.1-sol", "reasoning": {
                "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
                "supportedEfforts": ["high", "xhigh"], "defaultEffort": "high", "disableAllowed": false,
                "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort",
                    "effortMap": {"high": "high", "xhigh": "xhigh"}},
                "codexUltraOrchestration": {"enabled": true, "providerEffort": "xhigh"}
            }}]}
        });
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({
            "model": "gpt-6.1-sol",
            "messages": [{"role": "user", "content": "Preserve this native Chat message"}],
            "tools": [{"type": "function", "function": {"name": "inspect", "parameters": {"type": "object"}}}],
            "reasoning": {"summary": "auto", "exclude": false},
            "stream": false, "temperature": 0.25
        });
        if flat_effort {
            body["reasoning_effort"] = json!("ultra");
        } else {
            body["reasoning"]["effort"] = json!("ultra");
        }
        let original = body.clone();
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        let adapter = get_adapter(&AppType::Codex);
        forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                endpoint,
                &body,
                &HeaderMap::new(),
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await
            .expect("native Chat canonical reasoning must prepare");
        let (_, bytes) = capture.await.expect("captured native Chat request");
        let sent: Value = serde_json::from_slice(&bytes).expect("native Chat outgoing JSON");
        assert_eq!(sent["reasoning"]["effort"], "xhigh", "{endpoint}");
        assert!(
            sent.get("reasoning_effort").is_none(),
            "only the declared nested control may remain"
        );
        assert_eq!(sent["messages"], original["messages"]);
        assert_eq!(sent["tools"], original["tools"]);
        assert_eq!(sent["stream"], false);
        assert_eq!(sent["temperature"], 0.25);
        assert_eq!(sent["reasoning"]["summary"], "auto");
        assert_eq!(sent["reasoning"]["exclude"], false);
        assert_eq!(body, original, "caller input is immutable");
    }
}

#[tokio::test]
async fn native_codex_chat_ingress_maps_effort_exactly_once_for_main_and_children() {
    // Ultra -> native xhigh must not pass through xhigh -> high again.
    for child in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.id = "router::route::once".into();
        provider.settings_config = json!({
            "base_url": upstream, "api_key": "REDACTED_TEST_KEY",
            "codexRouterParentProviderId": "router", "codexResolvedRouteId": "once",
            "codexResolvedCanonicalModel": "test-once-model",
            "codexResolvedUpstreamModelOverride": "test-once-model",
            "modelCatalog": {"models": [{"model": "test-once-model", "reasoning": {
                "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
                "supportedEfforts": ["high", "xhigh"], "defaultEffort": "high", "disableAllowed": false,
                "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort",
                    "effortMap": {"high": "high", "xhigh": "high"}},
                "codexUltraOrchestration": {"enabled": true, "providerEffort": "xhigh"}
            }}]}
        });
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".into()),
            ..Default::default()
        });
        let router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({
                "codexRouting": {"enabled": true, "subagentVersion": "v2", "subagentReasoningEffort": "ultra"}
            }),
            None,
        );
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        forwarder
            .router
            .database()
            .save_provider("codex", &router)
            .unwrap();
        let body = json!({
            "model": "test-once-model", "messages": [{"role": "user", "content": "bounded test"}],
            "reasoning": {"effort": if child {"high"} else {"ultra"}}, "stream": false
        });
        let mut headers = HeaderMap::new();
        if child {
            headers.insert(
                "x-openai-subagent",
                HeaderValue::from_static("collab_spawn"),
            );
        }
        let adapter = get_adapter(&AppType::Codex);
        forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                "/v1/chat/completions",
                &body,
                &headers,
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await
            .expect("nonidentity canonical request prepares once");
        let (_, bytes) = capture.await.unwrap();
        let sent: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            sent["reasoning"]["effort"], "xhigh",
            "child={child}: never remap native xhigh to high"
        );
        assert!(sent.get("reasoning_effort").is_none());
    }
}

#[tokio::test]
async fn main_codex_requests_reject_reasoning_overrides_after_canonical_mapping() {
    for (api_format, endpoint) in [
        ("openai_chat", "/v1/chat/completions"),
        ("openai_chat", "/v1/responses"),
        ("openai_responses", "/v1/responses"),
    ] {
        for (overrides, compatible) in [
            (json!({"reasoning": {"effort": "ultra"}}), false),
            (json!({"reasoning_effort": "high"}), false),
            (
                json!({"reasoning": {"effort": "xhigh", "summary": "auto"}, "temperature": 0.1}),
                true,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream = format!("http://{}", listener.local_addr().unwrap());
            let capture = tokio::spawn(capture_single_http_request(listener));
            let mut provider = test_provider_with_type(None);
            provider.settings_config = json!({
                "base_url": upstream, "api_key": "REDACTED_TEST_KEY",
                "modelCatalog": {"models": [{"model": "test-override-model", "reasoning": {
                    "schemaVersion": 2, "supportStatus": "confirmed_supported", "controlKind": "graded",
                    "supportedEfforts": ["high", "xhigh"], "defaultEffort": "high", "disableAllowed": false,
                    "upstream": {"format": "reasoning_object", "parameter": "reasoning.effort",
                        "effortMap": {"high": "high", "xhigh": "xhigh"}},
                    "codexUltraOrchestration": {"enabled": true, "providerEffort": "xhigh"}
                }}]}
            });
            provider.meta = Some(ProviderMeta {
                api_format: Some(api_format.into()),
                local_proxy_request_overrides: Some(
                    serde_json::from_value(json!({"body": overrides})).unwrap(),
                ),
                ..Default::default()
            });
            let body = if endpoint.contains("chat/completions") {
                json!({"model": "test-override-model", "messages": [{"role": "user", "content": "bounded test"}],
                        "reasoning": {"effort": "ultra"}, "stream": false})
            } else {
                json!({"model": "test-override-model", "input": "bounded test",
                        "reasoning": {"effort": "ultra"}, "stream": false})
            };
            let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
            let adapter = get_adapter(&AppType::Codex);
            let outcome = forwarder
                .forward(
                    &AppType::Codex,
                    &http::Method::POST,
                    &provider,
                    endpoint,
                    &body,
                    &HeaderMap::new(),
                    &Extensions::new(),
                    adapter.as_ref(),
                    None,
                )
                .await;
            if !compatible {
                capture.abort();
                let error = match outcome {
                    Err(error) => error,
                    Ok(_) => {
                        panic!("{api_format}/{endpoint}: canonical reasoning was overwritten")
                    }
                };
                assert!(error.to_string().contains("reasoning"));
                assert!(!error.to_string().contains("REDACTED_TEST_KEY"));
                continue;
            }
            outcome.expect("matching native control plus ancillary overrides remains valid");
            let (_, bytes) = capture.await.unwrap();
            let sent: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(sent["reasoning"]["effort"], "xhigh");
            assert!(sent.get("reasoning_effort").is_none());
            assert_eq!(sent["reasoning"]["summary"], "auto");
            assert_eq!(sent["temperature"], 0.1);
        }
    }
}

#[tokio::test]
async fn native_codex_chat_ingress_rejects_inconsistent_enabled_and_effort() {
    for (enabled, effort) in [(false, "high"), (true, "none")] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind native Chat enabled/effort rejection mock");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.settings_config = json!({"base_url": upstream, "api_key": "REDACTED_TEST_KEY"});
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let body = json!({
            "model": "unknown-model",
            "messages": [{"role": "user", "content": "bounded test"}],
            "reasoning": {"enabled": enabled, "effort": effort},
            "stream": false
        });
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        let adapter = get_adapter(&AppType::Codex);
        let outcome = forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                "/v1/chat/completions",
                &body,
                &HeaderMap::new(),
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await;
        capture.abort();
        assert!(
            outcome.is_err(),
            "reasoning.enabled={enabled} conflicts with effort={effort}"
        );
    }
}

#[tokio::test]
async fn native_codex_chat_ingress_rejects_unmapped_and_conflicting_efforts() {
    for (flat, nested) in [(Some("ultra"), None), (Some("high"), Some("low"))] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind native Chat rejection mock");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.settings_config = json!({"base_url": upstream, "api_key": "REDACTED_TEST_KEY"});
        provider.name = "OpenRouter".to_string();
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        let mut body = json!({"model": "unknown-model", "messages": [{"role": "user", "content": "bounded test"}], "stream": false});
        if let Some(effort) = flat {
            body["reasoning_effort"] = json!(effort);
        }
        if let Some(effort) = nested {
            body["reasoning"] = json!({"effort": effort});
        }
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        let adapter = get_adapter(&AppType::Codex);
        let outcome = forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                "/v1/chat/completions",
                &body,
                &HeaderMap::new(),
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await;
        capture.abort();
        assert!(
            outcome.is_err(),
            "unmapped or ambiguous native Chat effort must fail before dispatch"
        );
    }
}

#[tokio::test]
async fn subagent_reasoning_effort_forwarder_uses_current_policy_for_native_and_chat_only_on_children(
) {
    // Include both flat relay controls and OpenRouter-compatible nested
    // controls; the same logical High must reach the provider-native wire.
    for (api_format, endpoint, nested_reasoning) in [
        ("openai_responses", "/v1/responses", false),
        ("openai_chat", "/v1/responses", false),
        ("openai_chat", "/v1/chat/completions", false),
        ("openai_chat", "/v1/responses", true),
        ("openai_chat", "/v1/chat/completions", true),
    ] {
        for public_model in ["test-graded-model", "router-public-alias"] {
            for override_kind in ["none", "compatible", "conflict"] {
                for (selection, child_marker, incoming, expected) in [
                    ("unset", "header", "max", "high"),
                    ("unset", "metadata", "medium", "high"),
                    ("unset", "main", "max", "max"),
                    ("high", "header", "low", "high"),
                    ("high", "metadata", "medium", "high"),
                    ("high", "header", "max", "high"),
                    ("high", "metadata", "max", "high"),
                    ("high", "main", "max", "max"),
                    ("max", "header", "high", "max"),
                    ("profile", "header", "max", "max"),
                ] {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let upstream = format!("http://{}", listener.local_addr().unwrap());
                    let capture = tokio::spawn(capture_single_http_request(listener));
                    let mut target = test_provider_with_type(None);
                    target.id = "router::route::graded".to_string();
                    target.settings_config = json!({
                        "base_url": upstream, "api_key": "REDACTED_TEST_KEY",
                        "codexRouterParentProviderId": "router", "codexResolvedRouteId": "graded",
                        "codexResolvedCanonicalModel": "test-graded-model", "codexResolvedUpstreamModelOverride": "test-graded-model",
                        "codexRouting": {"enabled": true, "subagentReasoningEffort": "max"},
                        "modelCatalog": {"models": [{"model": "test-graded-model", "reasoning": {
                            "supported": true, "supportedEfforts": ["low", "high", "max"], "defaultEffort": "max", "disableAllowed": false,
                            "upstream": {"format": "string", "parameter": "reasoning_effort", "effortMap": {"low": "low", "high": "high", "max": "max"}}
                        }}]}
                    });
                    if nested_reasoning {
                        target.settings_config["modelCatalog"]["models"][0]["reasoning"]
                            ["upstream"] = json!({
                            "format": "object", "parameter": "reasoning.effort",
                            "effortMap": {"low": "low", "high": "high", "max": "max"}
                        });
                    }
                    target.meta = Some(ProviderMeta {
                        api_format: Some(api_format.to_string()),
                        ..Default::default()
                    });
                    let override_body = match override_kind {
                        "conflict" if api_format == "openai_chat" && !nested_reasoning => {
                            Some(json!({"reasoning_effort": "max"}))
                        }
                        "conflict" => Some(json!({"reasoning": {"effort": "max"}})),
                        "compatible" => Some(json!({"temperature": 0.1})),
                        _ => None,
                    };
                    if let Some(override_body) = override_body {
                        target.meta.as_mut().unwrap().local_proxy_request_overrides =
                            Some(serde_json::from_value(json!({"body": override_body})).unwrap());
                    }
                    let mut router = Provider::with_id(
                        "router".into(),
                        "Router".into(),
                        json!({"codexRouting": {
                            "enabled": true, "subagentReasoningEffort": selection, "defaultReasoningEffort": "max",
                            "subagentV2": {"profiles": {"saved": {"reasoning": {"policy": "fixed", "effort": "max"}}}}
                        }}),
                        None,
                    );
                    if selection == "unset" {
                        router.settings_config["codexRouting"]
                            .as_object_mut()
                            .unwrap()
                            .remove("subagentReasoningEffort");
                    }
                    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
                    forwarder
                        .router
                        .database()
                        .save_provider("codex", &router)
                        .unwrap();
                    forwarder.session_id = uuid::Uuid::new_v4().to_string();
                    forwarder.request_health_trace = uuid::Uuid::new_v4().to_string();
                    let native_chat = endpoint.contains("chat/completions");
                    let flat_chat = api_format == "openai_chat" && !nested_reasoning;
                    let mut body = if native_chat && flat_chat {
                        json!({"model": public_model, "reasoning_effort": incoming, "messages": [{"role": "user", "content": "Inspect a bounded change"}], "stream": false})
                    } else if native_chat {
                        json!({"model": public_model, "reasoning": {"effort": incoming}, "messages": [{"role": "user", "content": "Inspect a bounded change"}], "stream": false})
                    } else {
                        json!({"model": public_model, "reasoning": {"effort": incoming}, "input": [{"role": "user", "content": "Inspect a bounded change"}], "tools": [], "stream": false})
                    };
                    let mut headers = HeaderMap::new();
                    match child_marker {
                        "header" => {
                            headers.insert(
                                "x-openai-subagent",
                                HeaderValue::from_static("collab_spawn"),
                            );
                        }
                        "metadata" => {
                            body["client_metadata"] = json!({"x-openai-subagent": "collab_spawn"});
                        }
                        _ => {}
                    }
                    let adapter = get_adapter(&AppType::Codex);
                    let outcome = forwarder
                        .forward(
                            &AppType::Codex,
                            &http::Method::POST,
                            &target,
                            endpoint,
                            &body,
                            &headers,
                            &Extensions::new(),
                            adapter.as_ref(),
                            None,
                        )
                        .await;
                    if override_kind == "conflict"
                        && matches!(selection, "high" | "unset")
                        && child_marker != "main"
                    {
                        let error = match outcome {
                            Err(error) => error,
                            Ok(_) => panic!("conflicting provider Max must never be sent"),
                        };
                        assert!(error
                            .to_string()
                            .contains("Canonical Codex reasoning conflicts"));
                        assert!(!error.to_string().contains("REDACTED_TEST_KEY"));
                        capture.abort();
                        continue;
                    }
                    outcome.expect("forward reasoning override request");
                    let (_, bytes) = capture.await.unwrap();
                    let sent: Value = serde_json::from_slice(&bytes).unwrap();
                    let effort = if flat_chat {
                        &sent["reasoning_effort"]
                    } else {
                        &sent["reasoning"]["effort"]
                    };
                    assert_eq!(effort, expected, "{api_format}/{endpoint}/{public_model}/{selection}/{child_marker}/override={override_kind}");
                    if native_chat && flat_chat {
                        assert!(
                            sent.get("reasoning").is_none(),
                            "native Chat must not receive a Responses-only reasoning field"
                        );
                    }
                    if api_format == "openai_chat" && nested_reasoning {
                        assert!(
                            sent.get("reasoning_effort").is_none(),
                            "nested Chat must not retain a conflicting flat effort"
                        );
                    }
                    if override_kind == "compatible" {
                        assert_eq!(sent["temperature"], 0.1);
                    }
                    let original_effort = if native_chat && flat_chat {
                        &body["reasoning_effort"]
                    } else {
                        &body["reasoning"]["effort"]
                    };
                    assert_eq!(
                        original_effort, incoming,
                        "the caller's original request stays immutable"
                    );
                    let saved = forwarder
                        .router
                        .get_provider_by_id("router", "codex")
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        saved.settings_config, router.settings_config,
                        "request projection never rewrites canonical settings/profiles/main effort"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn desktop_raw_reasoning_responses_restore_reasoning_text_on_replay() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind raw-only native Responses upstream");
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let capture = tokio::spawn(capture_single_http_request(listener));
    let mut target = test_provider_with_type(None);
    target.settings_config = json!({
        "base_url": upstream,
        "api_key": "REDACTED_TEST_KEY",
        "modelCatalog": {"models": [{"model": "glm-5.4"}]}
    });
    target.meta = Some(ProviderMeta {
        api_format: Some("openai_responses".to_string()),
        codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
        codex_reasoning_projection: Some("raw_reasoning_text".to_string()),
        codex_history_replay: Some("native_only".to_string()),
        ..Default::default()
    });
    let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
    forwarder.session_id = uuid::Uuid::new_v4().to_string();
    forwarder.request_health_trace = uuid::Uuid::new_v4().to_string();
    forwarder.codex_desktop_reasoning = true;
    let body = json!({
        "model": "glm-5.4",
        "reasoning": {"effort": "high"},
        "input": [
            {
                "type": "reasoning",
                "id": "rs_1",
                "summary": [{"type": "summary_text", "text": "Inspect the route."}]
            },
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Continue"}]}
        ],
        "tools": [],
        "stream": false
    });
    let adapter = get_adapter(&AppType::Codex);
    forwarder
        .forward(
            &AppType::Codex,
            &http::Method::POST,
            &target,
            "/v1/responses",
            &body,
            &HeaderMap::new(),
            &Extensions::new(),
            adapter.as_ref(),
            None,
        )
        .await
        .expect("Desktop raw-only Responses request must forward");
    let (_, bytes) = capture.await.expect("captured replay request");
    let sent: Value = serde_json::from_slice(&bytes).expect("outgoing JSON");
    let replayed = &sent["input"][0];
    assert_eq!(replayed["type"], "reasoning");
    assert_eq!(replayed["content"][0]["type"], "reasoning_text");
    assert_eq!(replayed["content"][0]["text"], "Inspect the route.");
    assert_eq!(
        replayed["summary"],
        json!([]),
        "Desktop-only summaries must not be replayed to a raw-only upstream"
    );

    // Without the Desktop adapter the declared native replay mode is untouched.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind CLI native Responses upstream");
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let capture = tokio::spawn(capture_single_http_request(listener));
    target.settings_config["base_url"] = json!(upstream);
    forwarder.codex_desktop_reasoning = false;
    forwarder
        .forward(
            &AppType::Codex,
            &http::Method::POST,
            &target,
            "/v1/responses",
            &body,
            &HeaderMap::new(),
            &Extensions::new(),
            adapter.as_ref(),
            None,
        )
        .await
        .expect("CLI native Responses request must forward");
    let (_, bytes) = capture.await.expect("captured CLI replay request");
    let sent: Value = serde_json::from_slice(&bytes).expect("outgoing JSON");
    assert_eq!(sent["input"][0]["summary"][0]["type"], "summary_text");
    assert!(sent["input"][0].get("content").is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn codex_v2_collision_alias_cannot_override_the_routed_http_model() {
    let _test_home = crate::config::TestHomeGuard::new();
    const LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
    for (api_format, endpoint, upstream_endpoint, exercise_reconnect) in [
        ("openai_responses", "/v1/responses", "/v1/responses", false),
        ("openai_responses", "/v1/responses", "/v1/responses", true),
        (
            "openai_chat",
            "/v1/responses",
            "/v1/chat/completions",
            false,
        ),
        (
            "openai_chat",
            "/v1/chat/completions",
            "/v1/chat/completions",
            false,
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock Codex upstream");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(async move {
            if !exercise_reconnect {
                return vec![capture_single_http_request(listener).await];
            }
            let response = |status, content_type, body: &str| {
                Bytes::from(format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ))
            };
            let mut requests = Vec::new();
            for response in [
                    response(
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"message":"This model is not supported when using X-OpenAI-Internal-Codex-Responses-Lite"}}"#,
                    ),
                    response(
                        "200 OK",
                        "text/event-stream",
                        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_test\"}}\n\n",
                    ),
                    response(
                        "200 OK",
                        "text/event-stream",
                        concat!(
                            "event: response.completed\ndata: ",
                            r#"{"type":"response.completed","response":{"id":"resp_test","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}}"#,
                            "\n\n",
                        ),
                    ),
                ] {
                    requests.push(capture_http_request_with_response(&listener, response).await);
                }
            requests
        });
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        let db = forwarder.router.database();
        for (id, name) in [("sublyx", "Sublyx"), ("other-relay", "Other Relay")] {
            let mut target = Provider::with_id(
                id.to_string(),
                name.to_string(),
                json!({
                    "base_url": upstream.as_str(),
                    "api_key": "REDACTED_TEST_KEY",
                    "modelCatalog": {"models": [{"model": "gpt-6.2-sol"}]}
                }),
                None,
            );
            target.meta = Some(ProviderMeta {
                api_format: Some(api_format.to_string()),
                local_proxy_request_overrides: (id == "sublyx").then(|| {
                    LocalProxyRequestOverrides {
                        body: Some(json!({
                            "model": "gpt-6.2-sol-sublyx",
                            "temperature": 0.25,
                            "_private": "filtered"
                        })),
                        ..Default::default()
                    }
                }),
                codex_protocol_mode: Some(crate::provider::CodexProtocolMode::Manual),
                ..Default::default()
            });
            db.save_provider("codex", &target)
                .expect("save route target");
        }

        let router = Provider::with_id(
            "router".to_string(),
            "Router".to_string(),
            json!({
                "modelCatalog": {"models": [{
                    "model": "gpt-6.2-sol-sublyx",
                    "upstreamModel": "stale-router-snapshot"
                }]},
                "codexRouting": {
                    "schemaVersion": 2,
                    "enabled": true,
                    "defaultRouteId": "other-relay",
                    "routes": [
                        {
                            "id": "sublyx",
                            "enabled": true,
                            "targetProviderId": "sublyx",
                            "modelSelection": {"mode": "all"}
                        },
                        {
                            "id": "other-relay",
                            "enabled": true,
                            "targetProviderId": "other-relay",
                            "modelSelection": {"mode": "all"}
                        }
                    ]
                }
            }),
            None,
        );
        let mut body = if endpoint == "/v1/chat/completions" {
            json!({"messages": [{"role": "user", "content": "test"}]})
        } else {
            json!({"input": "test"})
        };
        body["model"] = json!("gpt-6.2-sol-sublyx");
        body["stream"] = json!(exercise_reconnect);
        let mut headers = HeaderMap::new();
        if exercise_reconnect {
            headers.insert(LITE_HEADER, HeaderValue::from_static("true"));
        }
        let result = forwarder
            .forward_with_retry(
                &AppType::Codex,
                http::Method::POST,
                endpoint,
                body,
                headers,
                Extensions::new(),
                vec![router],
            )
            .await
            .unwrap_or_else(|error| panic!("forward collision alias: {}", error.error));

        assert_eq!(result.provider.id, "router::route::sublyx");
        assert_eq!(result.outbound_model.as_deref(), Some("gpt-6.2-sol"));
        if exercise_reconnect {
            let stream = super::super::providers::streaming_retry::create_resilient_responses_sse_stream_with_context(
                    Box::pin(result.response.bytes_stream()),
                    Some(result.stream_reconnect.expect("Responses-Lite fallback reconnect factory")),
                    None,
                    false,
                );
            let chunks = tokio::time::timeout(Duration::from_secs(10), stream.collect::<Vec<_>>())
                .await
                .expect("reconnect completes on loopback");
            assert!(chunks.into_iter().any(|chunk| {
                String::from_utf8_lossy(&chunk.expect("successful SSE read"))
                    .contains("event: response.completed")
            }));
        }

        let requests = capture.await.expect("capture Codex requests");
        if exercise_reconnect {
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1].1, requests[2].1, "replay the fallback payload");
        }
        let request_line = format!("POST {upstream_endpoint} HTTP/1.1");
        for (index, (headers, bytes)) in requests.into_iter().enumerate() {
            assert_eq!(headers.lines().next(), Some(request_line.as_str()));
            assert_eq!(
                headers.lines().any(|line| line
                    .split_once(':')
                    .is_some_and(|(name, _)| name.eq_ignore_ascii_case(LITE_HEADER))),
                exercise_reconnect && index == 0,
                "only the first send negotiates Responses-Lite"
            );
            let sent: Value = serde_json::from_slice(&bytes).expect("outgoing JSON");
            assert_eq!(
                sent["model"], "gpt-6.2-sol",
                "{endpoint} -> {api_format}, send {index}"
            );
            assert_eq!(sent["temperature"], 0.25);
            assert!(sent.get("_private").is_none());
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn sublyx_key_group_failover_reuses_the_prepared_request_for_both_modes() {
    use super::super::request_health::{REQUEST_JSON_BYTES, REQUEST_JSON_SERIALIZATIONS};

    let _test_home = crate::config::TestHomeGuard::new();
    let wire = "gpt-6.2-sol";
    let grouped = "gpt-6.2-sol--codex-key-sublyx-work";
    let public = "codex-picker";
    let fake_primary = "REDACTED_CREDENTIAL_A";
    let fake_backup = "REDACTED_CREDENTIAL_B";
    for (mode, api_format, rejection_status, rejection, effort) in [
        (
            "isolated",
            "openai_responses",
            "401 Unauthorized",
            r#"{"error":{"code":"invalid_api_key"}}"#,
            None,
        ),
        (
            "round_robin",
            "openai_chat",
            "429 Too Many Requests",
            r#"{"error":{"code":"insufficient_quota"}}"#,
            Some("max"),
        ),
    ] {
        for history_size in [32, 128 * 1024] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream = format!("http://{}", listener.local_addr().unwrap());
            let response = |status, body: &str| {
                Bytes::from(format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ))
            };
            let rejected = response(rejection_status, rejection);
            let success = if api_format == "openai_responses" {
                json!({"id":"resp_fixture","object":"response","status":"completed","output":[]})
            } else {
                json!({"id":"chatcmpl_fixture","object":"chat.completion","model":wire,
                        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})
            };
            let accepted = response("200 OK", &success.to_string());
            let capture = tokio::spawn(async move {
                let first = capture_http_request_with_response(&listener, rejected).await;
                let second = capture_http_request_with_response(&listener, accepted.clone()).await;
                let next = capture_http_request_with_response(&listener, accepted).await;
                [first, second, next]
            });
            let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
            let mut target = Provider::with_id(
                format!("sublyx-failover-{mode}-{history_size}"),
                "Sublyx".to_string(),
                json!({
                    "base_url": upstream,
                    "api_key": if mode == "isolated" { "REDACTED_UNSCOPED" } else { fake_primary },
                    "codexApiKeyGroupMode": mode,
                    "codexApiKeyGroups": [
                        {"id":"work","strategy":"round_robin","models":[wire],
                            "apiKeys":[fake_primary, fake_backup, fake_backup]},
                        {"id":"other","models":["unrelated"],"apiKeys":["REDACTED_UNRELATED"]}
                    ],
                    "modelCatalog": {"models": if mode == "isolated" {
                        json!([{"model":grouped,"upstreamModel":wire,"apiKeyGroupId":"work",
                            "apiKeyGroupGenerated":true}])
                    } else {
                        json!([{"model":wire}])
                    }}
                }),
                None,
            );
            target.meta = Some(ProviderMeta {
                api_format: Some(api_format.to_string()),
                ..Default::default()
            });
            let canonical = if mode == "isolated" { grouped } else { wire };
            let router = Provider::with_id(
                format!("router-failover-{mode}-{history_size}"),
                "MultiRouter".to_string(),
                json!({"codexRouting": {"schemaVersion": 2, "enabled": true, "routes": [{
                    "id":"source", "targetProviderId":target.id, "modelSelection":{"mode":"all"},
                    "aliases": { (public): canonical }
                }]}}),
                None,
            );
            forwarder
                .router
                .database()
                .save_provider("codex", &target)
                .expect("store mock Sublyx provider");
            let mut body = json!({"model":public,"input":"x".repeat(history_size),"stream":false});
            if let Some(effort) = effort {
                body["reasoning"] = json!({"effort":effort});
            }
            let send = || {
                forwarder.forward_with_retry(
                    &AppType::Codex,
                    http::Method::POST,
                    "/v1/responses",
                    body.clone(),
                    HeaderMap::new(),
                    Extensions::new(),
                    vec![router.clone()],
                )
            };
            REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(0));
            REQUEST_JSON_BYTES.with(|count| count.set(0));
            let forwarded = send()
                .await
                .unwrap_or_else(|error| panic!("{mode} failover returned {}", error.error));
            assert_eq!(forwarded.outbound_model.as_deref(), Some(wire));
            assert_eq!(forwarded.response.status(), StatusCode::OK);
            let serialized_first = REQUEST_JSON_BYTES.with(|count| count.get());
            REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 1));
            let forwarded = send()
                .await
                .unwrap_or_else(|error| panic!("{mode} next request returned {}", error.error));
            assert_eq!(forwarded.response.status(), StatusCode::OK);
            REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 2));
            let requests = tokio::time::timeout(Duration::from_secs(5), capture)
                .await
                .expect("capture all mock requests")
                .expect("capture task");
            assert_eq!(requests[0].1, requests[1].1);
            assert_eq!(serialized_first, requests[1].1.len());
            for ((headers, bytes), key) in
                requests
                    .iter()
                    .zip([fake_primary, fake_backup, fake_backup])
            {
                let has_key = headers.lines().any(|line| {
                    line.split_once(':').is_some_and(|(name, value)| {
                        name.eq_ignore_ascii_case("authorization")
                            && value.trim().strip_prefix("Bearer ") == Some(key)
                    })
                });
                assert!(has_key, "{mode} selected the wrong fixture credential");
                let sent: Value = serde_json::from_slice(bytes).unwrap();
                assert_eq!(sent["model"], wire);
                assert_eq!(sent["reasoning"]["effort"], effort.unwrap_or("medium"));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_key_failover_respects_terminal_rejections_and_transient_throttling() {
    let provider = test_provider_with_type(None);
    let mut headers = HeaderMap::new();
    let mut attempts = CodexCredentialAttempts {
        remaining: VecDeque::from([AuthInfo::new(
            "REDACTED_ALTERNATE".to_owned(),
            AuthStrategy::Bearer,
        )]),
        reprepare: None,
    };
    let mut failover = CodexCredentialFailover {
        provider: &provider,
        attempts: &mut attempts,
        prepare: &|_| panic!("credential switch is excluded for this response"),
    };
    let mut traffic_policy = safe_test_codex_traffic_policy();
    traffic_policy.rate_limit_max_retries = 2;
    for (status, payload, terminal, expected_sends) in [
        (
            StatusCode::UNAUTHORIZED,
            r#"{"error":{"code":"invalid_api_key","retryable":false}}"#,
            true,
            1,
        ),
        (
            StatusCode::UNAUTHORIZED,
            r#"{"response":{"error":{"code":"invalid_api_key"},"output":[{"type":"message"}]}}"#,
            true,
            1,
        ),
        (
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"code":"rate_limit_exceeded"}}"#,
            false,
            1 + traffic_policy.rate_limit_max_retries,
        ),
        (
            StatusCode::FORBIDDEN,
            r#"{"error":{"code":"permission_denied"},"output":[{"type":"function_call"}]}"#,
            true,
            1,
        ),
    ] {
        let mut sends = 0;
        let response = send_codex_request_with_credential_retry(
            "Codex",
            traffic_policy.clone(),
            || CodexCapacityRetryPolicy {
                enabled: false,
                unlimited: false,
                max_wait: Duration::ZERO,
            },
            &mut headers,
            Some(&mut failover),
            |_| {
                sends += 1;
                std::future::ready(Ok(ProxyResponse::buffered(
                    status,
                    HeaderMap::new(),
                    Bytes::from_static(payload.as_bytes()),
                )))
            },
        )
        .await;
        if terminal {
            assert!(is_terminal_outcome_forward_error(
                &response.err().expect("credential failover must stop")
            ));
        } else {
            assert_eq!(
                response.expect("retain the upstream response").status(),
                status
            );
        }
        assert_eq!(sends, expected_sends);
        assert_eq!(failover.attempts.remaining.len(), 1);
    }
}

#[tokio::test]
async fn subagent_reasoning_effort_native_responses_follows_saved_policy_with_max_parent() {
    for incoming_effort in ["max", "ultra"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Sublyx native Responses upstream");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut target = test_provider_with_type(None);
        target.id = "router::route::sublyx".to_string();
        target.settings_config = json!({
            "base_url": upstream,
            "api_key": "REDACTED_TEST_KEY",
            "codexRouterParentProviderId": "router",
            "codexResolvedRouteId": "sublyx",
            "codexResolvedTargetProviderName": "Sublyx",
            "codexResolvedCanonicalModel": "sol-public-alias",
            "codexResolvedUpstreamModelOverride": "gpt-6.2-sol",
            "modelCatalog": {"models": [{
                "model": "sol-public-alias",
                "upstreamModel": "gpt-6.2-sol",
                "reasoning": {
                    "schemaVersion": 2,
                    "supportStatus": "confirmed_supported",
                    "controlKind": "graded",
                    "supportedEfforts": ["low", "medium", "high", "xhigh", "max"],
                    "defaultEffort": "max",
                    "disableAllowed": false,
                    "upstream": {
                        "format": "reasoning_object",
                        "parameter": "reasoning.effort",
                        "effortMap": {
                            "low": "low", "medium": "medium", "high": "high",
                            "xhigh": "xhigh", "max": "max"
                        }
                    }
                },
                "codexUltra": {"enabled": true, "providerEffort": "max"}
            }]}
        });
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        let mut router = Provider::with_id(
            "router".into(),
            "Router".into(),
            json!({"codexRouting": {"enabled": true, "subagentReasoningEffort": "high"}}),
            None,
        );
        let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        forwarder
            .router
            .database()
            .save_provider("codex", &router)
            .unwrap();
        forwarder.session_id = uuid::Uuid::new_v4().to_string();
        forwarder.request_health_trace = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "model": "sol-public-alias",
            "reasoning": {"effort": incoming_effort},
            "input": [{"role": "user", "content": "Inspect a bounded change"}],
            "tools": [],
            "stream": false
        });
        let mut parent_headers = HeaderMap::new();
        parent_headers.insert(
                "x-codex-turn-metadata",
                http::HeaderValue::from_static(
                    r#"{"installation_id":"installation","thread_id":"parent","turn_id":"turn","request_kind":"turn"}"#,
                ),
            );
        let adapter = get_adapter(&AppType::Codex);
        forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &target,
                "/v1/responses",
                &body,
                &parent_headers,
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await
            .expect("parent native Responses request must forward");
        let (_, bytes) = capture.await.expect("captured Sublyx request");
        let sent: Value = serde_json::from_slice(&bytes).expect("outgoing JSON");
        assert_eq!(sent["model"], "gpt-6.2-sol", "{incoming_effort}");
        assert_eq!(sent["reasoning"]["effort"], "max", "{incoming_effort}");

        let mut child = body.clone();
        child["client_metadata"] = json!({
            "x-codex-installation-id": "installation",
            "x-codex-parent-thread-id": "parent",
            "parent_turn_id": "turn",
            "thread_id": "child",
            "turn_id": "child-turn",
            "x-openai-subagent": "collab_spawn",
        });
        for (selection, child_effort, expected) in [
            (Some("high"), "max", "high"),
            (None, "max", "high"),
            (Some("max"), "low", "max"),
            (Some("profile"), "low", "low"),
        ] {
            let routing = router.settings_config["codexRouting"]
                .as_object_mut()
                .unwrap();
            if let Some(selection) = selection {
                routing.insert("subagentReasoningEffort".into(), json!(selection));
            } else {
                routing.remove("subagentReasoningEffort");
            }
            child["reasoning"]["effort"] = json!(child_effort);
            forwarder
                .router
                .database()
                .save_provider("codex", &router)
                .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            target.settings_config["base_url"] =
                json!(format!("http://{}", listener.local_addr().unwrap()));
            let capture = tokio::spawn(capture_single_http_request(listener));
            forwarder
                .forward(
                    &AppType::Codex,
                    &http::Method::POST,
                    &target,
                    "/v1/responses",
                    &child,
                    &HeaderMap::new(),
                    &Extensions::new(),
                    adapter.as_ref(),
                    None,
                )
                .await
                .expect("child native Responses request must forward");
            let (_, bytes) = capture.await.expect("captured Sublyx child request");
            let sent: Value = serde_json::from_slice(&bytes).expect("outgoing child JSON");
            assert_eq!(
                sent["reasoning"]["effort"], expected,
                "parent={incoming_effort}, child={child_effort}, selection={selection:?}"
            );
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn search_history_forwarder_repairs_native_gpt_compaction_on_standard_and_lite() {
    let _test_home = crate::config::TestHomeGuard::new();
    let request_health_config = crate::settings::set_request_health_enabled(true)
        .expect("enable diagnostics for the isolated test");

    for (lite, cached_fallback) in [(false, false), (true, false), (true, true)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind search history upstream");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.settings_config = json!({
            "base_url": upstream,
            "api_key": "search-history-test-key",
            "modelCatalog": {"models": [{"model": "gpt-6.1-sol"}]}
        });
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        let search = json!({
            "type": "web_search_call", "id": "ws_saved", "status": "completed",
            "action": {"type": "search", "query": "reference", "sources": [{"url": "https://example.org"}]}
        });
        let body = json!({
            "model": "gpt-6.1-sol", "input": [search.clone(), {"type": "compaction_trigger"}],
            "tools": [], "tool_choice": "auto", "stream": false
        });
        let mut headers = HeaderMap::new();
        if lite {
            headers.insert(
                "x-openai-internal-codex-responses-lite",
                HeaderValue::from_static("true"),
            );
        }
        let mut forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        forwarder.session_id = uuid::Uuid::new_v4().to_string();
        forwarder.request_health_trace = uuid::Uuid::new_v4().to_string();
        if cached_fallback {
            forwarder
                .codex_responses_lite_fallbacks
                .write()
                .await
                .insert(
                    codex_responses_lite_fallback_key(
                        &provider.id,
                        &format!("{upstream}/v1/responses"),
                        "gpt-6.1-sol",
                    ),
                    Instant::now() + CODEX_RESPONSES_LITE_FALLBACK_TTL,
                );
        }
        let adapter = get_adapter(&AppType::Codex);
        forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                "/v1/responses",
                &body,
                &headers,
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await
            .expect("forward native search history");
        let (captured_headers, bytes) = capture.await.expect("captured request");
        let sent: Value = serde_json::from_slice(&bytes).expect("outgoing JSON");
        let diagnostic = super::super::request_health::snapshot(request_health_config.clone())
            .diagnostics
            .into_iter()
            .find(|diagnostic| diagnostic.session_id == forwarder.session_id)
            .expect("final outgoing request diagnostic");
        assert_eq!(diagnostic.optimized_bytes, bytes.len());
        assert!(!diagnostic
            .findings
            .iter()
            .any(|finding| finding.code == "undeclared_web_search_history"));
        assert_eq!(sent["input"][0], search);
        assert_eq!(
            sent["input"].as_array().unwrap().last().unwrap()["type"],
            "compaction_trigger"
        );
        assert_eq!(sent["tool_choice"], "none");
        assert_eq!(
            captured_headers
                .to_ascii_lowercase()
                .contains("x-openai-internal-codex-responses-lite:"),
            lite && !cached_fallback
        );
        if lite && !cached_fallback {
            assert_eq!(sent["input"][1]["type"], "additional_tools");
            assert_eq!(sent["input"][1]["tools"][0]["type"], "web_search");
            assert!(sent["tools"].as_array().is_none_or(Vec::is_empty));
        } else {
            assert_eq!(
                sent["tools"],
                json!([{"type": "web_search", "external_web_access": false}])
            );
        }
    }
}

#[tokio::test]
async fn search_history_forwarder_preserves_real_search_on_regular_turns() {
    for lite in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let capture = tokio::spawn(capture_single_http_request(listener));
        let mut provider = test_provider_with_type(None);
        provider.settings_config =
            json!({"base_url": upstream, "api_key": "search-history-test-key"});
        provider.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        let search_tool = json!({"type": "web_search", "external_web_access": true, "search_context_size": "high"});
        let function = json!({"type": "function", "name": "shell", "parameters": {"type": "object", "properties": {}}});
        let search = json!({"type": "web_search_call", "id": "ws_saved", "status": "completed", "action": {"type": "search", "query": "reference"}});
        let mut body = json!({"model": "gpt-6.1-sol", "input": [search.clone()], "tool_choice": "auto", "stream": false});
        if lite {
            body["input"].as_array_mut().unwrap().push(json!({"type": "additional_tools", "role": "developer", "tools": [function, search_tool.clone()]}));
        } else {
            body["tools"] = json!([function, search_tool.clone()]);
        }
        let mut headers = HeaderMap::new();
        if lite {
            headers.insert(
                "x-openai-internal-codex-responses-lite",
                HeaderValue::from_static("true"),
            );
        }
        let forwarder = test_forwarder(Duration::from_secs(5), Duration::ZERO);
        let adapter = get_adapter(&AppType::Codex);
        forwarder
            .forward(
                &AppType::Codex,
                &http::Method::POST,
                &provider,
                "/v1/responses",
                &body,
                &headers,
                &Extensions::new(),
                adapter.as_ref(),
                None,
            )
            .await
            .expect("forward regular web-search turn");
        let (_, bytes) = capture.await.expect("captured search turn");
        let sent: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sent["input"][0], search);
        assert_eq!(sent["tool_choice"], "auto");
        let tools = if lite {
            &sent["input"][1]["tools"]
        } else {
            &sent["tools"]
        };
        assert_eq!(tools.as_array().unwrap().len(), 2);
        assert_eq!(tools[1], search_tool);
    }
}

// 验证只有上游明确返回 Responses-Lite 不支持时，才触发剥头重试。
#[test]
fn codex_responses_lite_error_triggers_retry_without_header() {
    let header = http::HeaderName::from_static("x-openai-internal-codex-responses-lite");
    let mut headers = http::HeaderMap::new();
    headers.insert(header, http::HeaderValue::from_static("true"));

    assert!(should_retry_without_codex_responses_lite_header(
        &AppType::Codex,
        &headers,
        400,
        Some("This model is not supported when using X-OpenAI-Internal-Codex-Responses-Lite.")
    ));
}

// 验证普通 400 不触发剥头重试，避免隐藏真实请求错误。
#[test]
fn ordinary_upstream_error_does_not_trigger_responses_lite_retry() {
    let header = http::HeaderName::from_static("x-openai-internal-codex-responses-lite");
    let mut headers = http::HeaderMap::new();
    headers.insert(header, http::HeaderValue::from_static("true"));

    assert!(!should_retry_without_codex_responses_lite_header(
        &AppType::Codex,
        &headers,
        400,
        Some("invalid_request_error: missing required field")
    ));
}

// 验证非 Codex app 流量不应用 Codex Responses-Lite fallback。
#[test]
fn non_codex_app_does_not_trigger_responses_lite_retry() {
    let header = http::HeaderName::from_static("x-openai-internal-codex-responses-lite");
    let mut headers = http::HeaderMap::new();
    headers.insert(header, http::HeaderValue::from_static("true"));

    assert!(!should_retry_without_codex_responses_lite_header(
        &AppType::Claude,
        &headers,
        400,
        Some("This model is not supported when using X-OpenAI-Internal-Codex-Responses-Lite.")
    ));
}

// 验证 header 名识别只匹配已知 Codex Responses-Lite 私有头。
#[test]
fn codex_responses_lite_header_name_is_detected_precisely() {
    let lite_header = http::HeaderName::from_static("x-openai-internal-codex-responses-lite");
    let custom_header = http::HeaderName::from_static("x-custom-feature");

    assert!(is_codex_responses_lite_header(&lite_header));
    assert!(!is_codex_responses_lite_header(&custom_header));
}

// 验证 fallback key 按 provider、上游 path 和模型隔离，避免一个模型失败后误伤其它模型。
#[test]
fn codex_responses_lite_fallback_key_scopes_provider_url_and_model() {
    let key_a = codex_responses_lite_fallback_key(
        "provider-a",
        "https://api.example.com/v1/responses?token=secret",
        "gpt-5.5",
    );
    let key_b = codex_responses_lite_fallback_key(
        "provider-a",
        "https://api.example.com/v1/responses?token=other",
        "gpt-5.5",
    );
    let key_other_model = codex_responses_lite_fallback_key(
        "provider-a",
        "https://api.example.com/v1/responses",
        "gpt-5.4",
    );
    let key_other_provider = codex_responses_lite_fallback_key(
        "provider-b",
        "https://api.example.com/v1/responses",
        "gpt-5.5",
    );

    assert_eq!(key_a, key_b);
    assert_ne!(key_a, key_other_model);
    assert_ne!(key_a, key_other_provider);
    assert!(!key_a.contains("secret"));
}

#[test]
fn native_codex_responses_streams_get_reconnect_factory() {
    assert!(should_create_stream_reconnector(
        &AppType::Codex,
        "/v1/responses",
        true,
        None,
    ));
    assert!(should_create_stream_reconnector(
        &AppType::Claude,
        "/v1/messages",
        true,
        Some("openai_responses"),
    ));
    assert!(!should_create_stream_reconnector(
        &AppType::Codex,
        "/v1/responses",
        false,
        None,
    ));
    assert!(!should_create_stream_reconnector(
        &AppType::Codex,
        "/v1/models",
        true,
        None,
    ));
}

#[test]
fn codex_chat_streams_get_reconnect_factory() {
    assert!(should_create_stream_reconnector(
        &AppType::Codex,
        "/v1/chat/completions",
        true,
        None,
    ));
    assert!(!should_create_stream_reconnector(
        &AppType::Claude,
        "/v1/chat/completions",
        true,
        Some("openai_chat"),
    ));
}

// 验证短期负缓存命中期间有效，过期后会自动删除并允许下一次重新带头探测。
#[test]
fn codex_responses_lite_fallback_cache_expires() {
    let now = Instant::now();
    let key = "provider|https://api.example.com/v1/responses|gpt-5.5".to_string();
    let mut fallbacks = HashMap::new();
    fallbacks.insert(key.clone(), now + CODEX_RESPONSES_LITE_FALLBACK_TTL);

    assert!(codex_responses_lite_fallback_active_at(
        &mut fallbacks,
        &key,
        now + Duration::from_secs(60)
    ));
    assert!(!codex_responses_lite_fallback_active_at(
        &mut fallbacks,
        &key,
        now + CODEX_RESPONSES_LITE_FALLBACK_TTL + Duration::from_secs(1)
    ));
    assert!(!fallbacks.contains_key(&key));
}

#[test]
fn codex_chat_request_shape_omits_prompt_text_and_records_field_shapes() {
    let body = json!({
        "model": "glm-5.2",
        "messages": [
            {"role": "user", "content": "secret prompt should not appear"}
        ],
        "thinking": {"type": "enabled"},
        "reasoning_effort": "max",
        "max_tokens": 32768,
        "stream_options": {"include_usage": true},
        "tools": [{
            "type": "function",
            "function": {
                "name": "read_secret",
                "parameters": {"type": "object"}
            }
        }]
    });

    let summary = summarize_codex_chat_request_shape(&body);

    assert!(summary.contains("model"));
    assert!(summary.contains("messages=1"));
    assert!(summary.contains("tools=1"));
    assert!(summary.contains("tool_types=[function]"));
    assert!(summary.contains("thinking=object(keys=[type])"));
    assert!(summary.contains("reasoning_effort=string"));
    assert!(summary.contains("max_tokens=number"));
    assert!(summary.contains("stream_options=object(keys=[include_usage])"));
    assert!(!summary.contains("secret prompt"));
    assert!(!summary.contains("read_secret"));
}

#[test]
fn hosted_chat_tool_projection_only_reports_ccsm_owned_tools_and_choice_shape() {
    let body = json!({
        "tools": [
            {
                "type": "function",
                "function": {
                    "name": "web_search",
                    "description": "secret description",
                    "parameters": {"type": "object"}
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "user_owned_tool",
                    "parameters": {"type": "object"}
                }
            }
        ],
        "tool_choice": {
            "type": "function",
            "function": {"name": "web_search"}
        }
    });

    let summary = summarize_hosted_chat_tool_projection(&body);

    assert_eq!(
        summary,
        "hosted_tools=[web_search];hosted_tool_choice=object(keys=[function,type])"
    );
    assert!(!summary.contains("secret"));
    assert!(!summary.contains("user_owned_tool"));
}

#[test]
fn single_provider_retryable_log_uses_single_provider_code() {
    let error = ProxyError::UpstreamError {
        status: 429,
        body: Some(r#"{"error":{"message":"rate limit exceeded"}}"#.to_string()),
    };

    let (code, message) = build_retryable_failure_log("PackyCode-response", 1, 1, &error);

    assert_eq!(code, log_fwd::SINGLE_PROVIDER_FAILED);
    assert!(message.contains("Provider PackyCode-response 请求失败"));
    assert!(message.contains("上游 HTTP 429"));
    // 上游错误消息保留(截断)，用于诊断失败原因。
    assert!(message.contains("rate limit exceeded"));
    assert!(!message.contains("切换下一个"));
}

#[test]
fn multi_provider_retryable_log_keeps_failover_wording() {
    let error = ProxyError::Timeout("upstream timed out after 30s".to_string());

    let (code, message) = build_retryable_failure_log("primary", 1, 3, &error);

    assert_eq!(code, log_fwd::PROVIDER_FAILED_RETRY);
    assert!(message.contains("继续尝试下一个 (1/3)"));
    assert!(message.contains("请求超时"));
}

#[test]
fn single_provider_has_no_terminal_all_failed_log() {
    assert!(build_terminal_failure_log(1, 1, None).is_none());
}

#[test]
fn multi_provider_terminal_log_contains_last_error_summary() {
    let error = ProxyError::ForwardFailed("connection reset by peer".to_string());

    let (code, message) =
        build_terminal_failure_log(2, 2, Some(&error)).expect("expected terminal log");

    assert_eq!(code, log_fwd::ALL_PROVIDERS_FAILED);
    assert!(message.contains("已尝试 2/2 个 Provider，均失败"));
    assert!(message.contains("connection reset by peer"));
}

#[test]
fn summarize_text_for_log_collapses_whitespace_and_truncates() {
    let summary = summarize_text_for_log(
        "line1

 line2   line3",
        12,
    );

    assert_eq!(summary, "line1 line2...");
}

#[test]
fn codex_local_router_fallback_detection_covers_known_loopback_urls() {
    assert!(codex_base_url_points_to_local_proxy(
        "http://127.0.0.1:15721/v1"
    ));
    assert!(!codex_base_url_points_to_local_proxy(
        "http://localhost:8000/v1"
    ));
    assert!(!codex_base_url_points_to_local_proxy(
        "https://api.openai.com/v1"
    ));
}

#[test]
fn codex_routing_config_detection_reads_new_and_legacy_fields() {
    let mut provider = test_provider_with_type(None);
    assert!(!codex_provider_has_routing_config(&provider));

    provider.settings_config = json!({ "codexRouting": { "routes": [] } });
    assert!(codex_provider_has_routing_config(&provider));

    provider.settings_config = json!({ "modelRoutes": [] });
    assert!(codex_provider_has_routing_config(&provider));
}

#[test]
fn codex_multirouter_attempts_keep_only_matched_route_and_parent_context() {
    let mut provider = test_provider_with_type(None);
    provider.id = "codex-openai-router".to_string();
    provider.name = "OpenAI Multi-Model Router".to_string();
    provider.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {
                    "id": "qwen-local",
                    "name": "Qwen Local vLLM",
                    "enabled": true,
                    "models": ["qwen3.6"],
                    "base_url": "https://example.test/v1",
                    "wireApi": "chat"
                },
                {
                    "id": "deepseek",
                    "name": "DeepSeek",
                    "enabled": true,
                    "models": ["deepseek-v4-flash"],
                    "base_url": "https://api.deepseek.com/v1",
                    "wireApi": "chat"
                }
            ]
        }
    });

    let attempts = build_forward_attempt_providers_preserving_codex_router_context(
        &AppType::Codex,
        &[provider.clone()],
        &json!({ "model": "deepseek-v4-flash" }),
    );

    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].id, "codex-openai-router::route::deepseek");
    assert_eq!(
        attempts[0]
            .settings_config
            .get("codexResolvedRouteId")
            .and_then(serde_json::Value::as_str),
        Some("deepseek")
    );
    for attempt in &attempts {
        assert_eq!(
            attempt
                .settings_config
                .get("codexRouterParentProviderId")
                .and_then(serde_json::Value::as_str),
            Some("codex-openai-router")
        );
        assert_eq!(
            attempt
                .settings_config
                .get("codexRouterParentProviderName")
                .and_then(serde_json::Value::as_str),
            Some("OpenAI Multi-Model Router")
        );
    }
}

#[test]
fn codex_multirouter_keeps_outer_provider_failover_without_cross_route_fallback() {
    let mut router = test_provider_with_type(None);
    router.id = "codex-openai-router".to_string();
    router.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {
                    "id": "deepseek",
                    "enabled": true,
                    "models": ["deepseek-v4-flash"],
                    "base_url": "https://api.deepseek.com/v1",
                    "wireApi": "chat"
                },
                {
                    "id": "qwen-local",
                    "enabled": true,
                    "models": ["qwen3.6"],
                    "base_url": "https://example.test/v1",
                    "wireApi": "chat"
                }
            ]
        }
    });
    let mut explicit_fallback = test_provider_with_type(None);
    explicit_fallback.id = "provider-level-fallback".to_string();

    let attempts = build_forward_attempt_providers_preserving_codex_router_context(
        &AppType::Codex,
        &[router, explicit_fallback],
        &json!({ "model": "deepseek-v4-flash" }),
    );

    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].id, "codex-openai-router::route::deepseek");
    assert_eq!(attempts[1].id, "provider-level-fallback");
}

#[test]
fn codex_multirouter_attempt_materializes_referenced_target_before_forwarding() {
    let db = Arc::new(Database::memory().expect("memory db"));
    let target = Provider::with_id(
        "deepseek-target".to_string(),
        "DeepSeek Target".to_string(),
        json!({
            "base_url": "https://api.deepseek.com",
            "api_key": "target-secret"
        }),
        None,
    );
    db.save_provider("codex", &target)
        .expect("save target provider");

    let mut router = test_provider_with_type(None);
    router.id = "codex-multirouter".to_string();
    router.name = "Codex MultiRouter".to_string();
    router.settings_config = json!({
        "base_url": "http://127.0.0.1:15721/v1",
        "codexRouting": {
            "enabled": true,
            "routes": [
                {
                    "id": "deepseek",
                    "label": "DeepSeek",
                    "enabled": true,
                    "targetProviderId": "deepseek-target",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": { "apiFormat": "openai_chat" }
                }
            ]
        }
    });

    let route_attempts = build_forward_attempt_providers_preserving_codex_router_context(
        &AppType::Codex,
        &[router],
        &json!({ "model": "deepseek-v4-flash" }),
    );
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };

    let effective = forwarder
        .materialize_codex_forward_attempt_provider(
            &AppType::Codex,
            &route_attempts[0],
            &json!({ "model": "deepseek-v4-flash" }),
            "/responses",
        )
        .expect("materialize target provider");

    assert_eq!(
        effective.settings_config["base_url"],
        "https://api.deepseek.com"
    );
    assert_eq!(effective.settings_config["api_key"], "target-secret");
    assert_eq!(
        effective.settings_config["codexRouterParentProviderId"],
        "codex-multirouter"
    );
    assert_eq!(
        effective.settings_config["codexResolvedTargetProviderId"],
        "deepseek-target"
    );
}

#[test]
fn v2_forwarder_reads_provider_protocol_again_for_each_request() {
    let db = Arc::new(Database::memory().expect("memory db"));
    let mut target = Provider::with_id(
        "qwen-target".to_string(),
        "Qwen Target".to_string(),
        json!({
            "base_url": "https://qwen.example/v1",
            "modelCatalog": {"models": [{"model": "qwen3.8"}]}
        }),
        None,
    );
    target.meta = Some(ProviderMeta {
        api_format: Some("openai_chat".to_string()),
        ..Default::default()
    });
    db.save_provider("codex", &target)
        .expect("save chat target");
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };
    let mut router = test_provider_with_type(None);
    router.id = "codex-multirouter".to_string();
    router.settings_config = json!({
        "codexRouting": {
            "schemaVersion": 2,
            "enabled": true,
            "defaultRouteId": "qwen",
            "routes": [{
                "id": "qwen",
                "enabled": true,
                "targetProviderId": "qwen-target",
                "modelSelection": {"mode": "all"},
                "authPolicy": {"source": "provider_config"}
            }]
        }
    });
    let body = json!({"model": "qwen3.8"});

    let chat = forwarder
        .materialize_codex_forward_attempt_provider(&AppType::Codex, &router, &body, "/responses")
        .expect("materialize chat request");
    let chat_fingerprint = chat.settings_config["codexRoutingDependencyFingerprint"]
        .as_str()
        .expect("chat fingerprint")
        .to_string();
    assert!(
        crate::proxy::providers::should_convert_codex_responses_to_chat(&chat, "/v1/responses")
    );

    target.meta = Some(ProviderMeta {
        api_format: Some("openai_responses".to_string()),
        ..Default::default()
    });
    db.save_provider("codex", &target)
        .expect("update target to responses");
    let responses = forwarder
        .materialize_codex_forward_attempt_provider(&AppType::Codex, &router, &body, "/responses")
        .expect("materialize responses request");

    assert!(
        !crate::proxy::providers::should_convert_codex_responses_to_chat(
            &responses,
            "/v1/responses"
        )
    );
    assert_ne!(
        chat_fingerprint,
        responses.settings_config["codexRoutingDependencyFingerprint"]
    );
}

fn provider_api_unsupported_target() -> Provider {
    let mut target = Provider::with_id(
        "api-target".to_string(),
        "API Target".to_string(),
        json!({
            "base_url": "https://api-target.example/v1",
            "model": "vendor/text-model",
            "auth": {"OPENAI_API_KEY": "redacted-test-key"},
            "modelCatalog": {"models": [{
                "model": "text-canonical",
                "upstreamModel": "vendor/text-model",
                "protocolCapability": {
                    "schemaVersion": 1,
                    "source": "provider_api",
                    "baseUrl": "https://api-target.example/v1",
                    "upstreamModel": "vendor/text-model",
                    "supportedEndpoints": ["openai_chat"],
                    "supportsTools": false
                }
            }]}
        }),
        None,
    );
    target.meta = Some(ProviderMeta {
        api_format: Some("openai_chat".to_string()),
        ..Default::default()
    });
    target
}

fn provider_api_unsupported_router() -> Provider {
    Provider::with_id(
        "api-router".to_string(),
        "API Router".to_string(),
        json!({"codexRouting": {
            "schemaVersion": 2,
            "enabled": true,
            "defaultRouteId": "api",
            "routes": [{
                "id": "api",
                "enabled": true,
                "targetProviderId": "api-target",
                "modelSelection": {"mode": "all"},
                "aliases": {"text-visible": "text-canonical"},
                "authPolicy": {"source": "provider_config"}
            }]
        }}),
        None,
    )
}

#[test]
fn codex_forwarder_rejects_bound_unsupported_declarations_for_imported_targets() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let router = provider_api_unsupported_router();
    for field in [
        "supportsTools",
        "supportsStreaming",
        "supportsToolContinuation",
    ] {
        let mut target = provider_api_unsupported_target();
        let declaration =
            &mut target.settings_config["modelCatalog"]["models"][0]["protocolCapability"];
        declaration["supportsTools"] = json!(true);
        declaration[field] = json!(false);
        forwarder
            .router
            .database()
            .save_provider("codex", &target)
            .expect("save existing imported target without service preflight");
        for (provider, model) in [
            (&target, "text-canonical"),
            (&target, "TEXT-CANONICAL"),
            (&target, "vendor/text-model"),
            (&target, "unknown-defaults-to-configured-model"),
            (&router, "text-visible"),
        ] {
            let result = forwarder.materialize_codex_forward_attempt_provider(
                &AppType::Codex,
                provider,
                &json!({"model": model}),
                "/responses",
            );
            assert!(
                matches!(result, Err(ProxyError::ConfigError(ref message))
                    if message.contains("declared unsupported")),
                "{field}: {model}"
            );
        }
        assert!(
            forwarder
                .materialize_codex_raw_forward_attempt_provider(
                    &AppType::Codex,
                    &target,
                    &json!({"model": "text-canonical"}),
                )
                .is_ok(),
            "raw non-Codex-capability APIs retain their existing behavior"
        );
    }
}

#[test]
fn codex_forwarder_unsupported_guard_only_applies_to_codex_tool_workflow_endpoints() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let target = provider_api_unsupported_target();
    let router = provider_api_unsupported_router();
    forwarder
        .router
        .database()
        .save_provider("codex", &target)
        .expect("save imported target");
    for (endpoint, allowed) in [
        ("/responses", false),
        ("/v1/responses?stream=true", false),
        ("/responses/compact?client=codex", false),
        ("/v1/responses/compact", false),
        ("/chat/completions", false),
        ("/v1/chat/completions?stream=true", false),
        ("/images/generations", true),
        ("/v1/images/generations?quality=high", true),
        ("/audio/speech", true),
        ("/v1/audio/transcriptions?language=en", true),
        ("/embeddings", true),
    ] {
        for (provider, model) in [(&target, "text-canonical"), (&router, "text-visible")] {
            assert_eq!(
                forwarder
                    .materialize_codex_forward_attempt_provider(
                        &AppType::Codex,
                        provider,
                        &json!({"model": model}),
                        endpoint,
                    )
                    .is_ok(),
                allowed,
                "{endpoint}: {model}"
            );
        }
    }
}

#[test]
fn codex_forwarder_unsupported_guard_preserves_only_applicable_manual_overrides() {
    use crate::provider::{CodexProtocolMode, CodexProtocolOverride};

    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let router = provider_api_unsupported_router();
    let mut target = provider_api_unsupported_target();
    target.meta.as_mut().unwrap().codex_protocol_mode = Some(CodexProtocolMode::Manual);
    for (overrides, allowed) in [
        (vec![], true),
        (vec!["unrelated-model"], false),
        (vec![" TEXT-CANONICAL "], true),
    ] {
        target.meta.as_mut().unwrap().codex_protocol_overrides = overrides
            .into_iter()
            .map(|model| (model.to_string(), CodexProtocolOverride::OpenaiChat))
            .collect();
        forwarder
            .router
            .database()
            .save_provider("codex", &target)
            .expect("save manual target");
        for (provider, model) in [(&target, "text-canonical"), (&router, "text-visible")] {
            assert_eq!(
                forwarder
                    .materialize_codex_forward_attempt_provider(
                        &AppType::Codex,
                        provider,
                        &json!({"model": model}),
                        "/responses",
                    )
                    .is_ok(),
                allowed,
                "manual selection for {model}"
            );
        }
    }
}

#[test]
fn codex_forwarder_unsupported_guard_preserves_exact_current_verified_evidence() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let db = forwarder.router.database();
    let router = provider_api_unsupported_router();
    let target = provider_api_unsupported_target();
    save_verified_transport_profile(
        db,
        &target,
        "text-canonical",
        "vendor/text-model",
        TransportKind::OpenAiChat,
    );
    let profile_target = compile_provider_probe_candidate_for_model(
        &target,
        "text-canonical".to_string(),
        "vendor/text-model".to_string(),
    )
    .expect("compile exact proof target")
    .target_key(TransportKind::OpenAiChat)
    .expect("exact proof target");
    let current = db
        .get_protocol_compatibility_result(&profile_target)
        .expect("read proof")
        .expect("proof exists");
    for invalidation in [
        "current",
        "expired",
        "version",
        "partial",
        "transport",
        "credential",
        "request-policy",
    ] {
        let mut target = target.clone();
        let mut record = current.clone();
        match invalidation {
            "expired" => record.expires_at = chrono::Utc::now().timestamp() - 1,
            "version" => record.probe_version = 0,
            "partial" => record.result.readiness = ProbeReadiness::Partial,
            "transport" => record.result.selected_transport = Some(TransportKind::OpenAiResponses),
            "credential" => {
                target.settings_config["auth"]["OPENAI_API_KEY"] =
                    json!("rotated-redacted-test-key")
            }
            "request-policy" => {
                target.meta.as_mut().unwrap().custom_user_agent =
                    Some("changed-test-UA/1".to_string())
            }
            _ => {}
        }
        db.save_protocol_compatibility_result(&record)
            .expect("save evidence variant");
        db.save_provider("codex", &target)
            .expect("save current target");
        for (provider, model) in [(&target, "text-canonical"), (&router, "text-visible")] {
            assert_eq!(
                forwarder
                    .materialize_codex_forward_attempt_provider(
                        &AppType::Codex,
                        provider,
                        &json!({"model": model}),
                        "/responses",
                    )
                    .is_ok(),
                invalidation == "current",
                "{invalidation}: {model}"
            );
        }
    }
}

#[test]
fn codex_forwarder_unsupported_guard_does_not_block_unavailable_declarations() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let router = provider_api_unsupported_router();
    for (field, value) in [
        ("baseUrl", json!("https://stale.example/v1")),
        ("upstreamModel", json!("vendor/stale-model")),
        ("schemaVersion", json!(2)),
        ("source", json!("unbound-import")),
        ("supportsTools", json!("false")),
    ] {
        let mut target = provider_api_unsupported_target();
        target.settings_config["modelCatalog"]["models"][0]["protocolCapability"][field] = value;
        forwarder
            .router
            .database()
            .save_provider("codex", &target)
            .expect("save stale or malformed declaration");
        for (provider, model) in [(&target, "text-canonical"), (&router, "text-visible")] {
            assert!(
                forwarder
                    .materialize_codex_forward_attempt_provider(
                        &AppType::Codex,
                        provider,
                        &json!({"model": model}),
                        "/responses",
                    )
                    .is_ok(),
                "{field}: {model}"
            );
        }
    }
}

#[test]
fn ordinary_provider_materializes_the_requested_models_verified_transport() {
    let db = Arc::new(Database::memory().expect("memory db"));
    let mut provider = Provider::with_id(
        "mixed-provider".to_string(),
        "Mixed Provider".to_string(),
        json!({
            "auth": {"OPENAI_API_KEY": "probe-secret"},
            "base_url": "https://mixed.example/v1",
            "config": "model = \"chat-upstream\"
base_url = \"https://mixed.example/v1\"
wire_api = \"responses\"
",
            "apiFormat": "openai_responses",
            "modelCatalog": {"models": [
                {"model": "chat-visible", "upstreamModel": "chat-upstream", "apiFormat": "openai_chat"},
                {"model": "responses-visible", "upstreamModel": "responses-upstream", "apiFormat": "openai_responses"}
            ]}
        }),
        None,
    );
    provider.meta = Some(ProviderMeta {
        api_format: Some("openai_responses".to_string()),
        ..ProviderMeta::default()
    });
    save_verified_transport_profile(
        db.as_ref(),
        &provider,
        "chat-visible",
        "chat-upstream",
        TransportKind::OpenAiChat,
    );
    save_verified_transport_profile(
        db.as_ref(),
        &provider,
        "responses-visible",
        "responses-upstream",
        TransportKind::OpenAiResponses,
    );
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };

    let chat = forwarder
        .materialize_codex_forward_attempt_provider(
            &AppType::Codex,
            &provider,
            &json!({"model": "chat-visible"}),
            "/responses",
        )
        .expect("materialize Chat model");
    let responses = forwarder
        .materialize_codex_forward_attempt_provider(
            &AppType::Codex,
            &provider,
            &json!({"model": "responses-visible"}),
            "/responses",
        )
        .expect("materialize Responses model");

    assert!(
        crate::proxy::providers::should_convert_codex_responses_to_chat(&chat, "/v1/responses")
    );
    assert!(
        !crate::proxy::providers::should_convert_codex_responses_to_chat(
            &responses,
            "/v1/responses"
        )
    );
}

#[test]
fn materialized_official_route_keeps_mixed_router_plaintext_delivery_policy() {
    let db = Arc::new(Database::memory().expect("memory db"));
    let official_target = test_codex_official_provider();
    db.save_provider("codex", &official_target)
        .expect("save official target provider");

    let mut router = test_provider_with_type(None);
    router.id = "codex-multirouter".to_string();
    router.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {
                    "id": "official",
                    "enabled": true,
                    "targetProviderId": official_target.id,
                    "match": { "models": ["gpt-5.6-sol"] },
                    "upstream": {
                        "apiFormat": "openai_responses",
                        "auth": { "source": "native_codex_auth" }
                    }
                },
                {
                    "id": "qwen",
                    "enabled": true,
                    "match": { "models": ["qwen3.6"] },
                    "upstream": {
                        "apiFormat": "openai_chat",
                        "auth": { "source": "provider_config" }
                    }
                }
            ]
        }
    });

    let route_attempts = build_forward_attempt_providers_preserving_codex_router_context(
        &AppType::Codex,
        &[router],
        &json!({ "model": "gpt-5.6-sol" }),
    );
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };

    let effective = forwarder
        .materialize_codex_forward_attempt_provider(
            &AppType::Codex,
            &route_attempts[0],
            &json!({ "model": "gpt-5.6-sol" }),
            "/responses",
        )
        .expect("materialize official target provider");

    assert_eq!(
        effective
            .settings_config
            .get("codexRouterPlaintextV2Collaboration")
            .and_then(Value::as_bool),
        Some(true),
        "retry-layer route materialization must preserve the mixed-router plaintext policy"
    );
}

#[test]
fn agents_plaintext_rewrite_requires_codex_mixed_router() {
    let mut mixed = test_provider_with_type(None);
    mixed.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {"enabled": true, "upstream": {"auth": {"source": "managed_codex_oauth"}}},
                {"enabled": true, "upstream": {"auth": {"source": "provider_config"}}}
            ]
        }
    });
    assert!(should_make_codex_v2_agents_plaintext(
        &AppType::Codex,
        &mixed
    ));
    // 第三方父（官方中转）也必须剥离 message.encrypted，否则中转背后的
    // 官方 backend 会按原 schema 产生不可跨 Provider 读取的 Fernet 参数。
    assert!(should_make_codex_v2_agents_plaintext(
        &AppType::Codex,
        &mixed
    ));
    assert!(!should_make_codex_v2_agents_plaintext(
        &AppType::Claude,
        &mixed
    ));

    // 纯第三方 Router：所有路由都非官方，父请求同样需要托管 agents schema。
    let mut third_party_only = test_provider_with_type(None);
    third_party_only.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {"enabled": true, "upstream": {"auth": {"source": "provider_config"}}}
            ]
        }
    });
    assert!(should_make_codex_v2_agents_plaintext(
        &AppType::Codex,
        &third_party_only
    ));

    let mut official_only = test_provider_with_type(None);
    official_only.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [{
                "enabled": true,
                "upstream": {"auth": {"source": "native_codex_auth"}}
            }]
        }
    });
    assert!(!should_make_codex_v2_agents_plaintext(
        &AppType::Codex,
        &official_only
    ));
}

#[test]
fn agent_message_projection_runs_only_for_third_party_codex_responses() {
    let third_party = test_provider_with_type(None);
    assert!(should_project_codex_agent_messages_for_provider(
        &AppType::Codex,
        &third_party,
        "/v1/responses"
    ));
    assert!(!should_project_codex_agent_messages_for_provider(
        &AppType::Claude,
        &third_party,
        "/v1/responses"
    ));
    assert!(!should_project_codex_agent_messages_for_provider(
        &AppType::Codex,
        &third_party,
        "/v1/chat/completions"
    ));

    let official = test_codex_official_provider();
    assert!(!should_project_codex_agent_messages_for_provider(
        &AppType::Codex,
        &official,
        "/v1/responses"
    ));

    let managed_official = test_provider_with_type(Some("codex_oauth"));
    assert!(!should_project_codex_agent_messages_for_provider(
        &AppType::Codex,
        &managed_official,
        "/v1/responses"
    ));
}

#[test]
fn managed_agents_schema_plaintext_reaches_third_party_child_and_official_stays_native() {
    let task = "Message Type: NEW_TASK
Task name: /root/qwen
Sender: /root
Payload:
READ_PACKAGE_JSON_7F3";
    let mut parent_request = json!({
        "tools": [{
            "type": "namespace",
            "name": "agents",
            "tools": [{
                "type": "function",
                "name": "spawn_agent",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "message": {"type": "string", "encrypted": true}
                    },
                    "required": ["message"]
                }
            }]
        }]
    });
    assert_eq!(
        super::super::providers::openai_compat::make_codex_v2_agents_messages_plaintext(
            &mut parent_request
        ),
        1
    );
    assert!(
        parent_request["tools"][0]["tools"][0]["parameters"]["properties"]["message"]
            .get("encrypted")
            .is_none()
    );

    // Codex's AgentMessage::new_encrypted keeps using the encrypted_content
    // container even though the tool argument itself is now plaintext.
    let child_request = json!({
        "model": "qwen3.8",
        "input": [{
            "type": "agent_message",
            "author": "/root",
            "recipient": "/root/qwen",
            "content": [{"type": "encrypted_content", "encrypted_content": task}]
        }]
    });

    let mut third_party = test_provider_with_type(None);
    third_party.settings_config = json!({
        "codexRouterPlaintextV2Collaboration": true
    });
    let mut projected = child_request.clone();
    assert_eq!(
        project_codex_agent_messages_for_effective_provider(
            &AppType::Codex,
            &third_party,
            "/v1/responses",
            &mut projected,
        )
        .expect("managed third-party child projection"),
        1
    );
    let chat =
        super::super::providers::transform_codex_chat::responses_to_chat_completions(projected)
            .expect("projected child request converts to Chat");
    assert_eq!(chat["messages"], json!([{"role": "user", "content": task}]));

    let official = test_codex_official_provider();
    let mut untouched = child_request.clone();
    assert_eq!(
        project_codex_agent_messages_for_effective_provider(
            &AppType::Codex,
            &official,
            "/v1/responses",
            &mut untouched,
        )
        .expect("official Responses keeps native agent messages"),
        0
    );
    assert_eq!(untouched, child_request);
}

#[tokio::test]
async fn codex_resolved_route_local_self_loop_is_failed_not_successful() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let mut resolved = test_provider_with_type(None);
    resolved.id = "codex-multirouter::route::broken".to_string();
    resolved.name = "Broken local route".to_string();
    resolved.settings_config = json!({
        "base_url": "http://127.0.0.1:15721/v1",
        "api_key": "unused",
        "codexResolvedRouteId": "broken",
        "codexResolvedRouteMatched": true,
        "codexRouterParentProviderId": "codex-multirouter",
        "codexRouterParentProviderName": "Codex MultiRouter"
    });

    let error = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/responses",
            json!({
                "model": "deepseek-v4-flash",
                "stream": true,
                "input": []
            }),
            HeaderMap::new(),
            Extensions::new(),
            vec![resolved],
        )
        .await
    {
        Ok(_) => panic!("local self-loop must be rejected"),
        Err(error) => error,
    };

    assert!(matches!(error.error, ProxyError::InvalidRequest(_)));
    let status = forwarder.status.read().await;
    assert_eq!(status.total_requests, 1);
    assert_eq!(status.success_requests, 0);
    assert_eq!(status.failed_requests, 1);
    assert_eq!(status.success_rate, 0.0);
}

#[test]
fn compaction_routes_to_current_session_model_not_arbitrary_fallback() {
    let mut provider = test_provider_with_type(None);
    provider.id = "codex-openai-router".to_string();
    provider.name = "OpenAI Multi-Model Router".to_string();
    provider.settings_config = json!({
        "codexRouting": {
            "enabled": true,
            "routes": [
                {
                    "id": "official",
                    "name": "OpenAI Official Backup",
                    "enabled": true,
                    "models": ["gpt-5.6-sol"],
                    "base_url": "https://chatgpt.com/backend-api/codex",
                    "wireApi": "responses"
                },
                {
                    "id": "deepseek",
                    "name": "DeepSeek",
                    "enabled": true,
                    "models": ["deepseek-v4-flash"],
                    "base_url": "https://api.deepseek.com/v1",
                    "wireApi": "chat"
                },
                {
                    "id": "qwen-local",
                    "name": "Qwen Local vLLM",
                    "enabled": true,
                    "models": ["qwen3.6"],
                    "base_url": "https://example.test/v1",
                    "wireApi": "chat"
                }
            ]
        }
    });

    let original_body = json!({ "model": "gpt-5.6-sol" });
    let mut body = Cow::Borrowed(&original_body);
    assert!(apply_codex_compaction_current_model(
        &mut body,
        Some("qwen3.6")
    ));
    assert_eq!(body["model"], "qwen3.6");
    assert_eq!(original_body["model"], "gpt-5.6-sol");
    let attempts = build_forward_attempt_providers_preserving_codex_router_context(
        &AppType::Codex,
        &[provider.clone()],
        &body,
    );

    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].id, "codex-openai-router::route::qwen-local");
    assert_eq!(
        attempts[0]
            .settings_config
            .get("codexResolvedRouteId")
            .and_then(serde_json::Value::as_str),
        Some("qwen-local")
    );
    assert_eq!(
        attempts[0]
            .settings_config
            .get("model")
            .and_then(serde_json::Value::as_str),
        Some("qwen3.6")
    );
}

#[test]
fn canonical_json_sorts_object_keys_for_cache_trace_hashes() {
    let left = json!({
        "tools": [
            {
                "parameters": {
                    "properties": {
                        "b": {"type": "string"},
                        "a": {"type": "number"}
                    },
                    "type": "object"
                },
                "name": "lookup"
            }
        ]
    });
    let right = json!({
        "tools": [
            {
                "name": "lookup",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "a": {"type": "number"},
                        "b": {"type": "string"}
                    }
                }
            }
        ]
    });

    assert_eq!(
        crate::proxy::json_canonical::canonical_json_string(&left),
        crate::proxy::json_canonical::canonical_json_string(&right)
    );
    assert_eq!(
        short_value_hash(Some(&left)),
        short_value_hash(Some(&right))
    );
}

#[test]
fn codex_router_log_fields_separate_route_alias_from_outbound_model() {
    let client = "gpt-6.2-sol-sublyx";
    let mut fields = Vec::new();
    CodexRouterLogModels {
        client,
        outbound: Some("gpt-6.2-sol"),
    }
    .append_fields(&mut fields);
    assert_eq!(
        fields,
        [
            ("model", client.to_owned()),
            ("outbound_model", "gpt-6.2-sol".to_owned()),
        ],
    );

    fields.clear();
    CodexRouterLogModels {
        client,
        outbound: None,
    }
    .append_fields(&mut fields);
    assert_eq!(fields, [("model", client.to_owned())]);
}

#[test]
fn prepare_upstream_request_body_filters_private_fields_and_canonicalizes_order() {
    let body = json!({
        "z": 1,
        "_internal": "drop",
        "tools": [
            {
                "name": "lookup",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "_id": {
                            "_private_note": "drop",
                            "type": "string"
                        },
                        "b": {"type": "number"},
                        "a": {"type": "string"}
                    }
                }
            }
        ],
        "a": 2
    });

    let prepared = prepare_upstream_request_body(body);

    assert!(prepared.get("_internal").is_none());
    assert!(prepared["tools"][0]["parameters"]["properties"]
        .get("_id")
        .is_some());
    assert!(prepared["tools"][0]["parameters"]["properties"]["_id"]
        .get("_private_note")
        .is_none());
    assert_eq!(
        serde_json::to_string(&prepared).unwrap(),
        r#"{"a":2,"tools":[{"name":"lookup","parameters":{"properties":{"_id":{"type":"string"},"a":{"type":"string"},"b":{"type":"number"}},"type":"object"}}],"z":1}"#
    );
}

#[test]
fn prepare_upstream_request_body_preserves_codex_native_multimodal_and_internal_items() {
    let body = json!({
        "model": "gpt-5.6-sol",
        "client_metadata": {
            "x-codex-installation-id": "install-1",
            "x-codex-turn-metadata": "{\"request_kind\":\"turn\"}"
        },
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "inspect" },
                    { "type": "input_image", "image_url": "data:image/png;base64,abc", "detail": "original" },
                    { "type": "input_audio", "audio_url": "data:audio/wav;base64,def" }
                ],
                "internal_chat_message_metadata_passthrough": { "kind": "desktop" }
            },
            {
                "type": "function_call",
                "name": "lookup",
                "call_id": "call-1",
                "arguments": "{}",
                "encrypted_function_args": ["encrypted-args"]
            }
        ]
    });

    let prepared = prepare_upstream_request_body(body.clone());

    assert_eq!(prepared, body);
}

#[test]
fn official_codex_responses_wire_body_is_zstd_encoded() {
    let original = br#"{"model":"gpt-5.6-luna","input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"diagnostic"}]}]}"#
            .repeat(256);
    let mut headers = HeaderMap::new();

    let encoded = encode_codex_official_upstream_body(
        &mut headers,
        &Bytes::from(original.clone()),
        /* enabled */ true,
    )
    .expect("encode official request");

    assert_eq!(
        headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok()),
        Some("zstd")
    );
    assert_ne!(encoded, original);
    assert_eq!(
        zstd::stream::decode_all(std::io::Cursor::new(encoded)).expect("decode official request"),
        original
    );
}

#[test]
fn client_request_accounting_preserves_exact_decoded_json_size() {
    let compact = br#"{"model":"gpt-test","input":[]}"#;
    let spaced = br#"{ "model": "gpt-test", "input": [ ] }"#;
    let compact_json: Value = serde_json::from_slice(compact).expect("parse compact JSON");
    let spaced_json: Value = serde_json::from_slice(spaced).expect("parse spaced JSON");
    assert_eq!(compact_json, spaced_json);

    let mut compact_extensions = Extensions::new();
    compact_extensions.insert(ClientRequestBodyBytes(compact.len()));
    let mut spaced_extensions = Extensions::new();
    spaced_extensions.insert(ClientRequestBodyBytes(spaced.len()));

    assert_eq!(
        client_request_body_bytes(&compact_extensions, &compact_json),
        compact.len()
    );
    assert_eq!(
        client_request_body_bytes(&spaced_extensions, &spaced_json),
        spaced.len()
    );
    assert_ne!(compact.len(), spaced.len());
}

#[test]
fn finalized_payload_accounts_for_transform_wire_and_identical_replays() {
    let client_json_bytes = 47;
    let mut transformed = json!({
        "model": "gpt-test",
        "input": "x".repeat(2_048)
    });
    transformed["providerPolicy"] = json!({"historyReplay": "summary_only"});
    let transformed_json = serde_json::to_vec(&transformed).expect("serialize transformed JSON");
    let mut headers = HeaderMap::new();

    let payload = FinalizedRequestPayload::from_transformed_json(
        client_json_bytes,
        transformed_json.clone(),
        &mut headers,
        true,
    )
    .expect("finalize request payload");

    assert_eq!(payload.client_json_bytes, client_json_bytes);
    assert_eq!(payload.transformed_json(), transformed_json);
    assert_eq!(payload.transformed_len(), transformed_json.len());
    assert_eq!(
        headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok()),
        Some("zstd")
    );
    assert_eq!(
        zstd::stream::decode_all(std::io::Cursor::new(payload.wire_body()))
            .expect("decode finalized wire body"),
        transformed_json
    );

    let initial_send = payload.replay_body();
    let transport_retry = payload.replay_body();
    let rejection_retry = payload.replay_body();
    let stream_reconnect = payload.replay_body();
    for dispatch in [
        &initial_send,
        &transport_retry,
        &rejection_retry,
        &stream_reconnect,
    ] {
        assert_eq!(dispatch.as_ptr(), payload.wire_body().as_ptr());
    }
    assert_eq!(transport_retry, initial_send);
    assert_eq!(rejection_retry, initial_send);
    assert_eq!(stream_reconnect, initial_send);
    assert_eq!(
        payload.wire_hash(),
        super::super::request_health::wire_body_hash(&initial_send)
    );
}

#[test]
fn diagnostics_and_forwarding_serialize_each_body_variant_once() {
    use super::super::request_health::{
        prepare_request_json, RequestHealthContext, DIAGNOSTIC_MEASUREMENT_BYTES,
        REQUEST_JSON_BYTES, REQUEST_JSON_SERIALIZATIONS,
    };
    use crate::settings::{RequestHealthConfig, RequestHealthReviewMode, RequestOptimizationMode};

    for history_bytes in [1024, 1024 * 1024] {
        for enabled in [false, true] {
            for review_mode in [
                RequestHealthReviewMode::Off,
                RequestHealthReviewMode::FirstLargeRequest,
            ] {
                for optimization_mode in [
                    RequestOptimizationMode::Off,
                    RequestOptimizationMode::Diagnose,
                    RequestOptimizationMode::Safe,
                ] {
                    let mut body = json!({
                        "model": "fixture-model", "input": [{"type": "message", "role": "user",
                            "content": "x".repeat(history_bytes),
                            "internal_chat_message_metadata_passthrough": {"fixture": true}
                        }]
                    });
                    let config = RequestHealthConfig {
                        enabled,
                        review_mode,
                        optimization_mode,
                        ..RequestHealthConfig::default()
                    };
                    let context = || RequestHealthContext {
                        trace_id: Some("serialization-work-bounds"),
                        session_id: "serialization-work-bounds",
                        app_type: "codex",
                        provider_id: "fixture-provider",
                        provider_name: "Fixture Provider",
                        model: "fixture-model",
                        endpoint: "/responses",
                        wire_responses: true,
                        client_request_bytes: 0,
                        compaction_request: false,
                        session_client_provided: true,
                    };
                    REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(0));
                    REQUEST_JSON_BYTES.with(|count| count.set(0));
                    DIAGNOSTIC_MEASUREMENT_BYTES.with(|count| count.set(0));
                    let mut emitted_bytes = 0;
                    let mut removed_metadata_bytes = 0;
                    for variant in 1..=2 {
                        if enabled && optimization_mode == RequestOptimizationMode::Safe {
                            if let Some(metadata) =
                                body["input"][0].get("internal_chat_message_metadata_passthrough")
                            {
                                removed_metadata_bytes +=
                                    serde_json::to_vec(metadata).unwrap().len();
                            }
                        }
                        let (diagnostic, bytes) = prepare_request_json(
                            &http::Method::POST,
                            &mut body,
                            &config,
                            context(),
                        )
                        .unwrap();
                        assert_eq!(diagnostic.is_some(), enabled);
                        assert_eq!(bytes, serde_json::to_vec(&body).unwrap());
                        emitted_bytes += bytes.len();
                        REQUEST_JSON_BYTES.with(|count| assert_eq!(count.get(), emitted_bytes));
                        DIAGNOSTIC_MEASUREMENT_BYTES
                            .with(|count| assert_eq!(count.get(), removed_metadata_bytes));
                        let mut headers = HeaderMap::new();
                        let payload = FinalizedRequestPayload::from_transformed_json(
                            bytes.len(),
                            bytes,
                            &mut headers,
                            variant == 2,
                        )
                        .unwrap();
                        for _ in 0..3 {
                            assert_eq!(payload.clone().replay_body(), payload.wire_body());
                        }
                        REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), variant));
                        // A fallback is a separately finalized JSON variant.
                        body["store"] = json!(false);
                    }
                }
            }
        }
    }
}

#[test]
fn bodyless_methods_skip_active_diagnostics_and_serialization() {
    use super::super::request_health::{
        prepare_request_json, RequestHealthContext, DIAGNOSTIC_MEASUREMENT_BYTES,
        REQUEST_JSON_BYTES, REQUEST_JSON_SERIALIZATIONS,
    };
    let config = crate::settings::RequestHealthConfig {
        enabled: true,
        ..Default::default()
    };
    for method in [http::Method::GET, http::Method::HEAD] {
        let original = json!({"input": [{"type": "message", "content": "x".repeat(1024 * 1024),
            "internal_chat_message_metadata_passthrough": {"fixture": true}
        }]});
        let mut body = original.clone();
        REQUEST_JSON_SERIALIZATIONS.with(|count| count.set(0));
        REQUEST_JSON_BYTES.with(|count| count.set(0));
        DIAGNOSTIC_MEASUREMENT_BYTES.with(|count| count.set(0));
        let (diagnostic, bytes) = prepare_request_json(
            &method,
            &mut body,
            &config,
            RequestHealthContext {
                trace_id: Some("bodyless-serialization-work"),
                session_id: "bodyless-serialization-work",
                app_type: "codex",
                provider_id: "fixture-provider",
                provider_name: "Fixture Provider",
                model: "fixture-model",
                endpoint: "/responses",
                wire_responses: true,
                client_request_bytes: 0,
                compaction_request: false,
                session_client_provided: true,
            },
        )
        .unwrap();
        assert!(diagnostic.is_none());
        assert!(bytes.is_empty());
        assert_eq!(body, original);
        REQUEST_JSON_SERIALIZATIONS.with(|count| assert_eq!(count.get(), 0));
        REQUEST_JSON_BYTES.with(|count| assert_eq!(count.get(), 0));
        DIAGNOSTIC_MEASUREMENT_BYTES.with(|count| assert_eq!(count.get(), 0));
    }
}

#[test]
fn finalized_request_shares_uncompressed_bytes_and_hashes_each_wire_variant_once() {
    use std::sync::atomic::Ordering;

    let json = br#"{"input":"replayed history"}"#.to_vec();
    let original_ptr = json.as_ptr();
    let mut headers = HeaderMap::new();
    let plain =
        FinalizedRequestPayload::from_transformed_json(json.len(), json, &mut headers, false)
            .unwrap();
    let replay = plain.clone();
    assert_eq!(plain.transformed_json().as_ptr(), original_ptr);
    assert_eq!(plain.wire_body().as_ptr(), original_ptr);
    assert_eq!(replay.wire_body().as_ptr(), original_ptr);
    assert_eq!(plain.replay_body().as_ptr(), original_ptr);
    assert_eq!(replay.replay_body().as_ptr(), original_ptr);
    assert!(plain.wire_hash.get().is_none());
    assert_eq!(plain.wire_hash_computations.load(Ordering::Relaxed), 0);
    let digest = replay.wire_hash();
    for _ in 0..4 {
        assert_eq!(plain.clone().wire_hash().as_ptr(), digest.as_ptr());
    }
    assert_eq!(plain.wire_hash_computations.load(Ordering::Relaxed), 1);
    assert_eq!(
        digest,
        super::super::request_health::wire_body_hash(plain.wire_body())
    );

    let compressed = FinalizedRequestPayload::from_transformed_json(
        plain.client_json_bytes,
        plain.transformed_json().to_vec(),
        &mut headers,
        true,
    )
    .unwrap();
    assert!(compressed.wire_hash.get().is_none());
    std::thread::scope(|scope| {
        let workers = (0..8)
            .map(|_| {
                let payload = compressed.clone();
                scope.spawn(move || payload.wire_hash().to_owned())
            })
            .collect::<Vec<_>>();
        for worker in workers {
            assert_eq!(worker.join().unwrap(), compressed.wire_hash());
        }
    });
    assert_eq!(compressed.wire_hash_computations.load(Ordering::Relaxed), 1);
    assert_ne!(compressed.wire_hash(), digest);
    assert_eq!(
        zstd::stream::decode_all(compressed.wire_body()).unwrap(),
        plain.transformed_json()
    );
    assert_eq!(
        compressed.wire_hash(),
        super::super::request_health::wire_body_hash(compressed.wire_body())
    );

    let fallback = FinalizedRequestPayload::from_transformed_json(
        0,
        br#"{"input":"fallback history"}"#.to_vec(),
        &mut HeaderMap::new(),
        false,
    )
    .unwrap();
    assert_eq!(fallback.wire_hash_computations.load(Ordering::Relaxed), 0);
    assert_ne!(fallback.wire_hash(), digest);
    assert_eq!(fallback.wire_hash_computations.load(Ordering::Relaxed), 1);
    assert_eq!(plain.wire_hash_computations.load(Ordering::Relaxed), 1);
}

#[test]
fn non_official_upstream_wire_body_remains_uncompressed() {
    let original = br#"{"model":"deepseek-v4-flash","input":[]}"#.to_vec();
    let mut headers = HeaderMap::new();

    let encoded = encode_codex_official_upstream_body(
        &mut headers,
        &Bytes::from(original.clone()),
        /* enabled */ false,
    )
    .expect("prepare third-party request");

    assert!(!headers.contains_key(http::header::CONTENT_ENCODING));
    assert_eq!(encoded, original);
}

#[tokio::test(start_paused = true)]
async fn managed_replay_auth_refreshes_pinned_account_after_capacity_wait() {
    let default_account = Arc::new(RwLock::new("account-a".to_string()));
    let observed_accounts = Arc::new(RwLock::new(Vec::new()));
    let token = Arc::new(RwLock::new("<redacted-before>".to_string()));
    let selected_account = default_account.read().await.clone();
    let auth = managed_replay_auth_for_account(selected_account, {
        let observed_accounts = Arc::clone(&observed_accounts);
        let token = Arc::clone(&token);
        move |account_id| {
            let observed_accounts = Arc::clone(&observed_accounts);
            let token = Arc::clone(&token);
            async move {
                observed_accounts.write().await.push(account_id);
                Ok(ManagedReplayCredentials {
                    access_token: token.read().await.clone(),
                    workspace_id: Some("workspace-a".to_string()),
                })
            }
        }
    });
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer <redacted-before>"),
    );
    headers.insert(
        "chatgpt-account-id",
        HeaderValue::from_static("workspace-a"),
    );
    headers.insert("session_id", HeaderValue::from_static("session-a"));
    let payload = FinalizedRequestPayload::from_transformed_json(
        34,
        br#"{"model":"gpt-test","input":[]}"#.to_vec(),
        &mut headers,
        true,
    )
    .unwrap();
    let frozen_body = payload.replay_body();
    let frozen_hash = payload.wire_hash();
    let frozen_headers = headers.clone();
    tokio::time::advance(Duration::from_secs(5 * 60)).await;
    *default_account.write().await = "account-b".to_string();
    *token.write().await = "<redacted-after>".to_string();

    let refreshed = refresh_managed_replay_headers(headers, Some(&auth))
        .await
        .unwrap();

    assert_eq!(
        refreshed[http::header::AUTHORIZATION],
        "Bearer <redacted-after>"
    );
    assert!(refreshed[http::header::AUTHORIZATION].is_sensitive());
    for (name, value) in &frozen_headers {
        if name != http::header::AUTHORIZATION {
            assert_eq!(refreshed.get(name), Some(value));
        }
    }
    assert_eq!(*observed_accounts.read().await, vec!["account-a"]);
    assert_eq!(*default_account.read().await, "account-b");
    assert_eq!(payload.replay_body(), frozen_body);
    assert_eq!(payload.wire_hash(), frozen_hash);
}

#[tokio::test]
async fn managed_replay_auth_rejects_workspace_drift_and_invalid_tokens() {
    for (token, workspace) in [
        ("<redacted>", Some("workspace-b")),
        ("", Some("workspace-a")),
        (
            "<redacted>\r
invalid",
            Some("workspace-a"),
        ),
    ] {
        let auth = managed_replay_auth_for_account("account-a".to_string(), move |_| async move {
            Ok(ManagedReplayCredentials {
                access_token: token.to_string(),
                workspace_id: workspace.map(str::to_string),
            })
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "chatgpt-account-id",
            HeaderValue::from_static("workspace-a"),
        );
        assert!(matches!(
            refresh_managed_replay_headers(headers, Some(&auth)).await,
            Err(ProxyError::AuthError(_))
        ));
    }
}

#[tokio::test]
async fn managed_replay_auth_reuses_initial_credentials_before_refreshing() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (strategy, workspace_id) in [
        (AuthStrategy::GitHubCopilot, None),
        (AuthStrategy::CodexOAuth, Some("workspace-a")),
        (AuthStrategy::XaiOAuth, None),
    ] {
        let fetches = Arc::new(AtomicUsize::new(0));
        let default_account = Arc::new(RwLock::new("account-a".to_string()));
        let observed_accounts = Arc::new(RwLock::new(Vec::new()));
        let selected_account = default_account.read().await.clone();
        let replay_auth = managed_replay_auth_for_account(selected_account, {
            let fetches = Arc::clone(&fetches);
            let observed_accounts = Arc::clone(&observed_accounts);
            move |account_id| {
                let fetches = Arc::clone(&fetches);
                let observed_accounts = Arc::clone(&observed_accounts);
                async move {
                    let attempt = fetches.fetch_add(1, Ordering::SeqCst) + 1;
                    observed_accounts.write().await.push(account_id);
                    Ok(ManagedReplayCredentials {
                        access_token: format!("<redacted-{attempt}>"),
                        workspace_id: workspace_id.map(str::to_string),
                    })
                }
            }
        });
        let (initial_auth, initial_workspace, replay_auth) =
            initialize_managed_replay_auth(replay_auth, strategy)
                .await
                .unwrap();

        assert_eq!(initial_auth.api_key, "<redacted-1>");
        assert_eq!(initial_auth.strategy, strategy);
        assert!(initial_auth.access_token.is_none());
        assert_eq!(initial_workspace.as_deref(), workspace_id);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        *default_account.write().await = "account-b".to_string();
        let first_send = replay_auth().await.unwrap();
        assert_eq!(first_send.access_token, initial_auth.api_key);
        assert_eq!(first_send.workspace_id, initial_workspace);
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert_eq!(*observed_accounts.read().await, vec!["account-a"]);

        let refreshed = replay_auth().await.unwrap();
        assert_eq!(refreshed.access_token, "<redacted-2>");
        assert_eq!(refreshed.workspace_id.as_deref(), workspace_id);
        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        assert_eq!(
            *observed_accounts.read().await,
            vec!["account-a", "account-a"]
        );
        assert_eq!(*default_account.read().await, "account-b");
    }
}

#[tokio::test]
async fn managed_replay_auth_preserves_static_credentials_and_refresh_errors() {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer <redacted-static>"),
    );
    assert_eq!(
        refresh_managed_replay_headers(headers.clone(), None)
            .await
            .unwrap(),
        headers
    );
    let auth = managed_replay_auth_for_account("account-a".to_string(), |_| async {
        Err(ProxyError::AuthError(
            "Managed account requires sign-in".to_string(),
        ))
    });
    assert!(matches!(
        refresh_managed_replay_headers(headers, Some(&auth)).await,
        Err(ProxyError::AuthError(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn managed_replay_auth_off_during_refresh_prevents_dispatch() {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    let budget = Arc::new(AtomicU32::new(5));
    let dispatches = Arc::new(AtomicUsize::new(0));
    let refreshes = Arc::new(AtomicUsize::new(0));
    let auth = managed_replay_auth_for_account("account-a".to_string(), {
        let refreshes = Arc::clone(&refreshes);
        move |_| {
            let refreshes = Arc::clone(&refreshes);
            async move {
                refreshes.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(ManagedReplayCredentials {
                    access_token: "<redacted-refreshed>".to_string(),
                    workspace_id: None,
                })
            }
        }
    });
    assert!(matches!(
        prepare_stream_replay_headers(HeaderMap::new(), Some(&auth), None, || 0).await,
        Err(ProxyError::InvalidRequest(_))
    ));
    assert_eq!(refreshes.load(Ordering::SeqCst), 0);
    let attempt = tokio::spawn({
        let budget = Arc::clone(&budget);
        let dispatches = Arc::clone(&dispatches);
        async move {
            let _headers =
                prepare_stream_replay_headers(HeaderMap::new(), Some(&auth), None, || {
                    budget.load(Ordering::SeqCst)
                })
                .await?;
            dispatches.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ProxyError>(())
        }
    });
    tokio::task::yield_now().await;
    budget.store(0, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(matches!(
        attempt.await.unwrap(),
        Err(ProxyError::InvalidRequest(_))
    ));
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(dispatches.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn managed_replay_auth_rechecks_dns_cooldown_and_retry_switch_after_refresh() {
    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    admission.reacquire_before_send().await.unwrap();
    let cooldown = router.codex_provider_cooldown(&provider).unwrap();
    let auth = managed_replay_auth_for_account("fixture".to_string(), move |_| {
        let cooldown = cooldown.clone();
        async move {
            cooldown.extend_dns_failure();
            Ok(ManagedReplayCredentials {
                access_token: "<redacted>".to_string(),
                workspace_id: None,
            })
        }
    });
    let budget = std::cell::Cell::new(1);
    let replay =
        prepare_stream_replay_headers(HeaderMap::new(), Some(&auth), Some(&admission), || {
            budget.get()
        });
    tokio::pin!(replay);
    assert!(futures::poll!(replay.as_mut()).is_pending());
    assert_eq!(router.codex_admission_snapshot().await.active, 0);
    budget.set(0);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(replay.await, Err(ProxyError::InvalidRequest(_))));
}

#[test]
fn official_codex_responses_request_selects_zstd() {
    assert!(should_zstd_compress_codex_official_upstream(
        &AppType::Codex,
        &http::Method::POST,
        "https://chatgpt.com/backend-api/codex/responses",
        /* official_auth */ true,
        /* transformed */ false,
        /* trusted_native_passthrough */ false,
        /* inbound_encoding */ None,
    ));
}

#[test]
fn third_party_or_transformed_responses_request_does_not_select_zstd() {
    assert!(!should_zstd_compress_codex_official_upstream(
        &AppType::Codex,
        &http::Method::POST,
        "https://api.deepseek.com/v1/responses",
        /* official_auth */ true,
        /* transformed */ false,
        /* trusted_native_passthrough */ false,
        /* inbound_encoding */ None,
    ));
    assert!(!should_zstd_compress_codex_official_upstream(
        &AppType::Codex,
        &http::Method::POST,
        "https://chatgpt.com/backend-api/codex/responses",
        /* official_auth */ true,
        /* transformed */ true,
        /* trusted_native_passthrough */ false,
        /* inbound_encoding */ None,
    ));
}

#[test]
fn trusted_native_passthrough_follows_inbound_encoding_choice() {
    let url = "https://chatgpt.com/backend-api/codex/responses";
    let select = |trusted, encoding| {
        should_zstd_compress_codex_official_upstream(
            &AppType::Codex,
            &http::Method::POST,
            url,
            true,
            false,
            trusted,
            encoding,
        )
    };

    assert!(!select(true, Some(CodexInboundEncoding::Plain)));
    assert!(select(true, Some(CodexInboundEncoding::Compressed)));
    assert!(select(true, None));
    assert!(select(false, Some(CodexInboundEncoding::Plain)));
}

#[test]
fn trusted_native_responses_and_compact_finalize_the_selected_encoding() {
    let json = br#"{"model":"test-model","input":[]}"#;
    for endpoint in ["responses", "responses/compact"] {
        let url = format!("https://chatgpt.com/backend-api/codex/{endpoint}");
        for encoding in [
            CodexInboundEncoding::Plain,
            CodexInboundEncoding::Compressed,
        ] {
            let mut headers = HeaderMap::new();
            let compress = should_zstd_compress_codex_official_upstream(
                &AppType::Codex,
                &http::Method::POST,
                &url,
                true,
                false,
                true,
                Some(encoding),
            );
            let payload = FinalizedRequestPayload::from_transformed_json(
                json.len(),
                json.to_vec(),
                &mut headers,
                compress,
            )
            .unwrap();
            match encoding {
                CodexInboundEncoding::Plain => {
                    assert!(!headers.contains_key(http::header::CONTENT_ENCODING));
                    assert_eq!(payload.wire_body(), json);
                }
                CodexInboundEncoding::Compressed => {
                    assert_eq!(headers[http::header::CONTENT_ENCODING], "zstd");
                    assert_eq!(zstd::stream::decode_all(payload.wire_body()).unwrap(), json);
                }
            }
        }
    }
}

#[test]
fn codex_oauth_responses_passthrough_normalizer_is_scoped() {
    let codex_oauth = test_provider_with_type(Some("codex_oauth"));
    let regular = test_provider_with_type(None);
    let official_url = "https://chatgpt.com/backend-api/codex/responses";

    assert!(should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &codex_oauth,
        official_url,
        false,
        false,
        false
    ));
    assert!(!should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &regular,
        official_url,
        false,
        false,
        false
    ));
    assert!(!should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &codex_oauth,
        "https://api.openai.com/v1/responses",
        false,
        false,
        false
    ));
    assert!(!should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Claude,
        &codex_oauth,
        official_url,
        false,
        false,
        false
    ));
    assert!(!should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &codex_oauth,
        official_url,
        true,
        false,
        false
    ));
    assert!(!should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &codex_oauth,
        official_url,
        false,
        true,
        false
    ));
}

#[test]
fn native_openai_official_responses_uses_the_same_replay_normalizer() {
    // Switching the top-level Codex provider back from DeepSeek/Qwen uses
    // the built-in native-auth OpenAI Official provider, not a provider
    // whose meta.provider_type is codex_oauth. It still targets the same
    // ChatGPT Codex Responses backend, so third-party reasoning/content
    // history must cross the same target-transport replay boundary.
    let native_official = test_codex_official_provider();

    assert!(should_normalize_codex_oauth_responses_passthrough_body(
        &AppType::Codex,
        &native_official,
        "https://chatgpt.com/backend-api/codex/responses",
        false,
        false,
        false
    ));
}

#[test]
fn codex_responses_passthrough_control_message_normalizer_is_scoped() {
    let codex_oauth = test_provider_with_type(Some("codex_oauth"));
    let regular = test_provider_with_type(None);

    assert!(
        should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &regular,
            "/v1/responses",
            false,
            false,
            false
        )
    );
    assert!(
        should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &regular,
            "/responses/compact?conversation=1",
            false,
            false,
            false
        )
    );
    assert!(
        !should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &codex_oauth,
            "/v1/responses",
            false,
            false,
            false
        )
    );
    assert!(
        !should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Claude,
            &regular,
            "/v1/responses",
            false,
            false,
            false
        )
    );
    assert!(
        !should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &regular,
            "/v1/chat/completions",
            false,
            false,
            false
        )
    );
    assert!(
        !should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &regular,
            "/v1/responses",
            true,
            false,
            false
        )
    );
    assert!(
        !should_normalize_codex_responses_passthrough_control_messages(
            &AppType::Codex,
            &regular,
            "/v1/responses",
            false,
            true,
            false
        )
    );
}

#[test]
fn lm_studio_native_responses_adds_missing_text_format() {
    let mut lm_studio = test_provider_with_type(Some("lmstudio"));
    lm_studio.id = "lmstudio".to_string();
    lm_studio.name = "LM Studio".to_string();

    let normalized = normalize_lm_studio_responses_request(
        &AppType::Codex,
        &lm_studio,
        "/v1/responses",
        true,
        json!({"model": "local-model", "text": {"verbosity": "low"}}),
    );

    assert_eq!(normalized["text"]["verbosity"], "low");
    assert_eq!(normalized["text"]["format"], json!({"type": "text"}));
}

#[test]
fn lm_studio_responses_preserves_explicit_format_and_scope() {
    let mut lm_studio = test_provider_with_type(Some("lmstudio"));
    lm_studio.name = "LM Studio".to_string();
    let explicit_format = json!({
        "type": "json_schema",
        "name": "answer",
        "schema": {"type": "object"}
    });

    let explicit = normalize_lm_studio_responses_request(
        &AppType::Codex,
        &lm_studio,
        "/responses",
        true,
        json!({"text": {"format": explicit_format.clone()}}),
    );
    assert_eq!(explicit["text"]["format"], explicit_format);

    let unrelated = test_provider_with_type(None);
    let unrelated_body = normalize_lm_studio_responses_request(
        &AppType::Codex,
        &unrelated,
        "/responses",
        true,
        json!({"text": {"verbosity": "low"}}),
    );
    assert!(unrelated_body["text"].get("format").is_none());

    let transformed = normalize_lm_studio_responses_request(
        &AppType::Codex,
        &lm_studio,
        "/responses",
        false,
        json!({"text": {"verbosity": "low"}}),
    );
    assert!(transformed["text"].get("format").is_none());
}

#[test]
fn local_proxy_body_overrides_deep_merge_final_body_without_stream() {
    let mut body = json!({
        "model": "before",
        "stream": false,
        "metadata": {
            "keep": true,
            "temperature": 1
        },
        "messages": [{ "role": "user", "content": "hello" }]
    });
    let overrides = LocalProxyRequestOverrides {
        headers: HashMap::new(),
        body: Some(json!({
            "model": "after",
            "stream": true,
            "metadata": {
                "temperature": 0.2,
                "top_p": 0.9
            },
            "messages": []
        })),
    };

    assert!(apply_local_proxy_body_overrides(
        &mut body, &overrides, false
    ));

    assert_eq!(body["model"], "after");
    assert_eq!(body["stream"], false);
    assert_eq!(body["metadata"]["keep"], true);
    assert_eq!(body["metadata"]["temperature"], 0.2);
    assert_eq!(body["metadata"]["top_p"], 0.9);
    assert_eq!(body["messages"], json!([]));
}

#[test]
fn local_proxy_route_model_only_override_does_not_trigger_refiltering() {
    let overrides = LocalProxyRequestOverrides {
        headers: HashMap::new(),
        body: Some(json!({"model": "client-route-alias"})),
    };
    for size in [8, 256 * 1024] {
        let undoctored = json!({"model": "wire-model", "input": "x".repeat(size)});
        let mut body = undoctored.clone();
        // Both finalizers run a second whole-body filter only when the patch changes it.
        assert!(!apply_local_proxy_body_overrides(
            &mut body, &overrides, true
        ));
        assert_eq!(body, undoctored);
    }
}

#[test]
fn local_proxy_header_overrides_replace_allowed_headers_only() {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        http::HeaderValue::from_static("original"),
    );
    headers.insert(
        http::header::AUTHORIZATION,
        http::HeaderValue::from_static("Bearer good"),
    );
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );

    let overrides = LocalProxyRequestOverrides {
        headers: HashMap::from([
            ("User-Agent".to_string(), "custom".to_string()),
            ("X-Test".to_string(), "ok".to_string()),
            ("Authorization".to_string(), "Bearer bad".to_string()),
            ("Content-Type".to_string(), "text/plain".to_string()),
            (
                "X-Bad".to_string(),
                "bad
value"
                    .to_string(),
            ),
        ]),
        body: None,
    };

    apply_local_proxy_header_overrides(&mut headers, Some(&overrides), false);

    assert_eq!(
        headers
            .get(http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
        Some("custom")
    );
    assert_eq!(
        headers
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer good")
    );
    assert_eq!(
        headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        headers.get("x-test").and_then(|value| value.to_str().ok()),
        Some("ok")
    );
    assert!(headers.get("x-bad").is_none());
}

#[test]
fn local_proxy_header_overrides_are_skipped_for_copilot() {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        http::HeaderValue::from_static("copilot"),
    );
    let overrides = LocalProxyRequestOverrides {
        headers: HashMap::from([("User-Agent".to_string(), "custom".to_string())]),
        body: None,
    };

    apply_local_proxy_header_overrides(&mut headers, Some(&overrides), true);

    assert_eq!(
        headers
            .get(http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
        Some("copilot")
    );
}

#[tokio::test]
async fn non_streaming_success_is_buffered_before_marking_provider_successful() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::once(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"{\"ok\":true}"))
        }),
    );

    let prepared = forwarder
        .prepare_success_response_for_failover(response, false, StreamPrimingPolicy::Failover)
        .await
        .expect("response should be buffered");

    assert_eq!(
        prepared
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
        Bytes::from_static(b"{\"ok\":true}")
    );
}

#[tokio::test]
async fn non_streaming_body_read_error_is_pending_before_success_record() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::once(async {
            Err::<Bytes, std::io::Error>(std::io::Error::other("body boom"))
        }),
    );

    let err = match forwarder
        .prepare_success_response_for_failover(response, false, StreamPrimingPolicy::Failover)
        .await
    {
        Ok(_) => panic!("body read errors should fail the attempt"),
        Err(err) => err,
    };

    assert!(matches!(err, ProxyError::ResponsePending(_)));
}

#[tokio::test]
async fn streaming_success_primes_first_chunk_and_replays_it() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"first")),
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"second")),
        ]),
    );

    let prepared = forwarder
        .prepare_success_response_for_failover(response, true, StreamPrimingPolicy::Failover)
        .await
        .expect("stream should be primed");

    assert_eq!(
        prepared
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
        Bytes::from_static(b"firstsecond")
    );
}

#[tokio::test]
async fn streaming_first_chunk_error_is_retryable_before_success_record() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::once(async {
            Err::<Bytes, std::io::Error>(std::io::Error::other("first chunk boom"))
        }),
    );

    let err = match forwarder
        .prepare_success_response_for_failover(response, true, StreamPrimingPolicy::Failover)
        .await
    {
        Ok(_) => panic!("first chunk errors should fail the attempt"),
        Err(err) => err,
    };

    assert!(matches!(err, ProxyError::ForwardFailed(_)));
}

#[tokio::test]
async fn streaming_first_sse_error_event_is_retryable_before_response_is_returned() {
    let mut forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    forwarder.capacity_retry_enabled = false;
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::once(async {
            Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"event: error
data: {\"error\":{\"message\":\"We're currently experiencing high demand\",\"type\":\"server_error\"}}

",
                ))
        }),
    );

    let err = match forwarder
        .prepare_success_response_for_failover(response, true, StreamPrimingPolicy::Failover)
        .await
    {
        Ok(_) => panic!("first SSE error event should fail the attempt before streaming"),
        Err(err) => err,
    };

    assert!(matches!(
        err,
        ProxyError::UpstreamError {
            status: 503,
            body: Some(message),
        } if message.contains("high demand")
    ));
}

#[tokio::test]
async fn streaming_first_capacity_failure_is_replayed_to_capacity_retry_when_enabled() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let first = Bytes::from_static(
            b"event: response.created
data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-capacity\"}}

event: response.failed
data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp-capacity\",\"status\":\"failed\",\"error\":{\"type\":\"server_is_overloaded\",\"message\":\"Please try again later\"}}}

",
        );
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::once({
            let first = first.clone();
            async move { Ok::<Bytes, std::io::Error>(first) }
        }),
    );

    let prepared = forwarder
        .prepare_success_response_for_failover(response, true, StreamPrimingPolicy::Failover)
        .await
        .expect("capacity retry must receive the original SSE terminal event");

    assert_eq!(
        prepared
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
        first
    );
}

#[tokio::test]
async fn streaming_first_normal_sse_event_is_replayed_to_client() {
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from_static(
                b"event: response.created
data: {\"type\":\"response.created\"}

",
            )),
            Ok::<Bytes, std::io::Error>(Bytes::from_static(
                b"event: response.completed
data: {\"type\":\"response.completed\"}

",
            )),
        ]),
    );

    let prepared = forwarder
        .prepare_success_response_for_failover(response, true, StreamPrimingPolicy::Failover)
        .await
        .expect("normal first SSE event should be replayed");

    let body = prepared
        .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("response.created"));
    assert!(String::from_utf8_lossy(&body).contains("response.completed"));
}

#[tokio::test]
async fn codex_native_sse_failure_reaches_client_with_real_status_and_cause() {
    for capacity_retry in [false, true] {
        for event in ["error", "response.error", "response.failed"] {
            for split in [false, true] {
                let mut forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
                forwarder.capacity_retry_enabled = capacity_retry;
                let error = json!({
                    "type":"invalid_request_error", "code":"invalid_prompt", "param":"tools",
                    "message":"response protection is unavailable for this request"
                });
                let payload = if event == "response.failed" {
                    json!({"type":event,"response":{"status":"failed","error":error}})
                } else {
                    json!({"type":event,"error":error})
                };
                let bytes = Bytes::from(format!(
                    "event: {event}\r
data: {payload}\r
\r
"
                ));
                let chunks = if split {
                    vec![bytes.slice(..11), bytes.slice(11..)]
                } else {
                    vec![bytes]
                };
                let mut headers = HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                let response = ProxyResponse::streamed(
                    StatusCode::OK,
                    headers,
                    futures::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>)),
                );
                let prepared = forwarder
                    .prepare_success_response_for_failover(
                        response,
                        true,
                        StreamPrimingPolicy::Preserve,
                    )
                    .await
                    .expect("preserve native stream failure instead of synthesizing 503");
                assert_eq!(prepared.status(), StatusCode::OK);
                let stream = super::super::providers::streaming_retry::create_resilient_responses_sse_stream_with_context(
                        Box::pin(prepared.bytes_stream()), None, None, capacity_retry
                    );
                let chunks: Vec<_> = stream.collect().await;
                let output =
                    chunks
                        .into_iter()
                        .map(Result::unwrap)
                        .fold(Vec::new(), |mut output, chunk| {
                            output.extend_from_slice(&chunk);
                            output
                        });
                let text = String::from_utf8(output).unwrap();
                assert!(text.contains("response.failed"));
                let data = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                let failed: Value = serde_json::from_str(data).unwrap();
                assert_eq!(failed["response"]["error"], error);
                assert!(!text.contains("response.completed"));
            }
        }
    }
}

#[tokio::test]
async fn codex_forwarder_preserves_early_native_sse_failure_on_wire() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let failure = "event: response.failed
data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"invalid_prompt\",\"message\":\"response protection is unavailable for this request\",\"param\":\"tools\"}}}

";
    let response = Bytes::from(format!(
        "HTTP/1.1 200 OK\r
content-type: text/event-stream\r
content-length: {}\r
connection: close\r
\r
{failure}",
        failure.len()
    ));
    let capture = tokio::spawn(capture_single_http_request_with_response(
        listener, response,
    ));
    let mut provider = test_provider_with_type(None);
    provider.settings_config = json!({"base_url":upstream,"api_key":"test-key"});
    provider.meta = Some(ProviderMeta {
        api_format: Some("openai_responses".to_string()),
        ..Default::default()
    });
    let mut forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    forwarder.capacity_retry_enabled = false;
    let adapter = get_adapter(&AppType::Codex);
    let result = forwarder
        .forward(
            &AppType::Codex,
            &http::Method::POST,
            &provider,
            "/v1/responses",
            &json!({"model":"gpt-6.1-sol","input":[],"stream":true}),
            &HeaderMap::new(),
            &Extensions::new(),
            adapter.as_ref(),
            None,
        )
        .await
        .expect("native failure must retain the actual upstream HTTP 200");
    assert_eq!(result.0.status(), StatusCode::OK);
    assert_eq!(
        result
            .0
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
        Bytes::from(failure)
    );
    capture.await.unwrap();
}

#[test]
fn codex_oauth_session_headers_match_codex_cache_identity() {
    let headers = build_codex_oauth_session_headers("session-123");
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(name, value);
    }

    assert_eq!(
        map.get("session-id"),
        Some(&HeaderValue::from_static("session-123"))
    );
    assert_eq!(
        map.get("thread-id"),
        Some(&HeaderValue::from_static("session-123"))
    );
    assert_eq!(
        map.get("x-client-request-id"),
        Some(&HeaderValue::from_static("session-123"))
    );
    assert_eq!(
        map.get("x-codex-window-id"),
        Some(&HeaderValue::from_static("session-123:0"))
    );
}

#[test]
fn opencode_go_identity_preserves_client_session_and_sets_own_user_agent() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-opencode-session",
        HeaderValue::from_static("client-session"),
    );
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("upstream-client/1.0"),
    );

    apply_opencode_go_identity(
        &mut headers,
        "https://opencode.ai/zen/go/v1/responses",
        "derived-session",
        true,
    );

    assert_eq!(
        headers.get("x-opencode-session"),
        Some(&HeaderValue::from_static("client-session"))
    );
    assert_eq!(
        headers.get(http::header::USER_AGENT),
        Some(&HeaderValue::from_static(concat!(
            "CCSwitchMulti/",
            env!("CARGO_PKG_VERSION")
        )))
    );
}

#[test]
fn opencode_go_identity_derives_session_only_from_stable_client_identity() {
    let mut stable = HeaderMap::new();
    apply_opencode_go_identity(
        &mut stable,
        "https://opencode.ai/zen/go/v1/chat/completions",
        "stable-session",
        true,
    );
    assert_eq!(
        stable.get("x-opencode-session"),
        Some(&HeaderValue::from_static("stable-session"))
    );

    let mut generated = HeaderMap::new();
    apply_opencode_go_identity(
        &mut generated,
        "https://opencode.ai/zen/go/v1/messages",
        "random-per-request-uuid",
        false,
    );
    assert!(!generated.contains_key("x-opencode-session"));
}

#[test]
/// 可信本地 Codex OAuth 请求应保留唯一的官方 first-party 来源。
fn codex_oauth_originator_preserves_trusted_first_party_identity() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));

    enforce_codex_oauth_originator(&mut headers, true, true);

    let values = headers
        .get_all("originator")
        .iter()
        .map(|value| value.to_str().expect("valid originator"))
        .collect::<Vec<_>>();
    assert_eq!(values, vec!["Codex Desktop"]);
}

#[test]
/// 官方 Codex 的 User-Agent 已表达构建版本，不能额外合成 version 头。
fn codex_oauth_identity_does_not_synthesize_version_from_native_user_agent() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("Codex Desktop/0.151.0 (Windows 11; x86_64) codex-terminal/1.0"),
    );

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
}

#[test]
fn codex_official_identity_does_not_synthesize_alpha_version_from_user_agent() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("Codex Desktop/0.158.0-alpha.2.1 (Windows 11; x86_64)"),
    );

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("Codex Desktop"))
    );
}

#[test]
/// 官方 Codex 的 User-Agent 描述进程身份，originator 允许被线程级来源覆盖；
/// 两者不相同时也不额外合成 version。
fn codex_oauth_identity_keeps_thread_originator_without_synthesizing_version() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("codex_vscode"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("codex_cli_rs/0.151.0 (Windows 11; x86_64) codex-terminal/1.0"),
    );

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("codex_vscode"))
    );
}

#[test]
/// 本地 Codex 的线程来源头即使损坏并回退到 CLI，也不额外合成 version。
fn codex_oauth_identity_falls_back_without_synthesizing_version() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("unknown-client"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("codex_cli_rs/0.151.0 (Windows 11; x86_64) codex-terminal/1.0"),
    );

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("codex_cli_rs"))
    );
}

#[test]
fn codex_oauth_identity_does_not_invent_version_for_mismatched_user_agent() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("cc-switch/3.17.0"),
    );

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
}

#[test]
fn codex_official_identity_strips_stale_version_even_with_trusted_user_agent() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("codex_cli_rs"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("codex_cli_rs/0.151.0 (Windows 11; x86_64) terminal/1.0"),
    );
    headers.insert("version", HeaderValue::from_static("0.150.2"));

    enforce_codex_oauth_originator(&mut headers, true, true);

    assert!(headers.get("version").is_none());
}

#[test]
fn codex_official_identity_strips_external_api_version_claim() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("external-agent/1.0"),
    );
    headers.insert("version", HeaderValue::from_static("999.0.0"));
    headers.insert(
        "x-oai-attestation",
        HeaderValue::from_static("untrusted-external-attestation"),
    );

    enforce_codex_oauth_originator(&mut headers, true, false);

    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("codex_cli_rs"))
    );
    assert!(headers.get("version").is_none());
    assert!(headers.get("x-oai-attestation").is_none());
}

#[test]
fn codex_native_auth_passthrough_does_not_synthesize_version() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static("Codex Desktop/0.151.0 (Windows 11; x86_64)"),
    );

    let is_managed_oauth = false;
    let is_native_auth_passthrough = true;
    enforce_codex_oauth_originator(
        &mut headers,
        is_managed_oauth || is_native_auth_passthrough,
        true,
    );

    assert!(headers.get("version").is_none());
}

#[test]
fn raw_native_codex_auth_rebuild_preserves_desktop_bearer_and_account() {
    let mut source = HeaderMap::new();
    source.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer desktop-oauth"),
    );
    source.insert("chatgpt-account-id", HeaderValue::from_static("account-1"));
    let mut auth_headers = vec![(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer stale-managed"),
    )];

    replace_with_native_codex_auth_headers(&mut auth_headers, &source);
    let rebuilt = build_raw_passthrough_headers(&source, &auth_headers, None, None);

    assert_eq!(
        rebuilt.get(http::header::AUTHORIZATION),
        Some(&HeaderValue::from_static("Bearer desktop-oauth"))
    );
    assert_eq!(
        rebuilt.get("chatgpt-account-id"),
        Some(&HeaderValue::from_static("account-1"))
    );
}

#[test]
fn managed_codex_oauth_does_not_forward_desktop_account_header() {
    let account_header = http::HeaderName::from_static("chatgpt-account-id");

    assert!(
        should_strip_inbound_codex_account_header(true, &account_header),
        "a managed OAuth bearer must not be sent together with the Desktop account id"
    );
    assert!(
        !should_strip_inbound_codex_account_header(false, &account_header),
        "native OAuth routes must retain the Desktop account id that belongs to their bearer"
    );
}

#[test]
/// 官方 CLI、VS Code、TUI 和 ChatGPT Desktop 身份都属于可保留白名单。
fn codex_oauth_originator_accepts_official_first_party_values() {
    for originator in [
        "codex_cli_rs",
        "codex_vscode",
        "codex-tui",
        "Codex Desktop",
        "codex_atlas",
        "codex_chatgpt_desktop",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "originator",
            HeaderValue::from_str(originator).expect("valid originator"),
        );

        enforce_codex_oauth_originator(&mut headers, true, true);

        assert_eq!(
            headers
                .get("originator")
                .and_then(|value| value.to_str().ok()),
            Some(originator)
        );
    }
}

#[test]
/// 缺失、未知、重复或不在官方 first-party 分类中的来源必须回退到 CLI 默认值。
fn codex_oauth_originator_falls_back_for_untrusted_values() {
    let mut cases = vec![HeaderMap::new()];

    for originator in ["cc-switch", "third-party-client", "codex_exec"] {
        let mut headers = HeaderMap::new();
        headers.insert(
            "originator",
            HeaderValue::from_str(originator).expect("valid originator"),
        );
        cases.push(headers);
    }

    let mut duplicate_headers = HeaderMap::new();
    duplicate_headers.append("originator", HeaderValue::from_static("codex_vscode"));
    duplicate_headers.append("originator", HeaderValue::from_static("Codex Desktop"));
    cases.push(duplicate_headers);

    for mut headers in cases {
        enforce_codex_oauth_originator(&mut headers, true, true);

        let values = headers
            .get_all("originator")
            .iter()
            .map(|value| value.to_str().expect("valid originator"))
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["codex_cli_rs"]);
    }
}

#[test]
/// External API 和协议转换请求即使伪造官方来源，也只能使用受控 CLI 回退值。
fn codex_oauth_originator_does_not_preserve_external_identity() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("Codex Desktop"));

    enforce_codex_oauth_originator(&mut headers, true, false);

    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("codex_cli_rs"))
    );
}

#[test]
/// 非 OAuth 第三方请求的来源头属于调用方，不能被 CCSwitchMulti 改写。
fn non_codex_oauth_originator_is_not_rewritten() {
    let mut headers = HeaderMap::new();
    headers.insert("originator", HeaderValue::from_static("third-party-client"));

    enforce_codex_oauth_originator(&mut headers, false, true);

    assert_eq!(
        headers.get("originator"),
        Some(&HeaderValue::from_static("third-party-client"))
    );
}

#[test]
fn managed_account_upstream_rejects_proxy_managed_placeholder_header() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer PROXY_MANAGED"),
    );

    let err = reject_proxy_placeholder_for_managed_account_upstream(
        "https://api.githubcopilot.com/chat/completions",
        &headers,
    )
    .expect_err("placeholder should be rejected before upstream");

    assert!(matches!(
        err,
        ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
    ));

    let xai_err = reject_proxy_placeholder_for_managed_account_upstream(
        "https://api.x.ai/v1/responses",
        &headers,
    )
    .expect_err("xAI placeholder should be rejected before upstream");
    assert!(matches!(
        xai_err,
        ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
    ));
}

#[test]
fn codex_oauth_upstream_rejects_proxy_managed_placeholder_header() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer PROXY_MANAGED"),
    );

    let err = reject_proxy_placeholder_for_managed_account_upstream(
        "https://chatgpt.com/backend-api/codex/responses",
        &headers,
    )
    .expect_err("placeholder should be rejected before upstream");

    assert!(matches!(
        err,
        ProxyError::AuthError(message) if message.contains("PROXY_MANAGED")
    ));
}

#[test]
fn non_managed_upstream_allows_proxy_managed_placeholder_guard() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer PROXY_MANAGED"),
    );

    reject_proxy_placeholder_for_managed_account_upstream(
        "https://api.example.com/v1/messages",
        &headers,
    )
    .expect("guard is scoped to managed-account upstreams");
}

#[test]
fn source_codex_oauth_credentials_reads_native_codex_request_bearer() {
    let provider = test_codex_official_provider();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer token-from-codex"),
    );
    headers.insert("chatgpt-account-id", HeaderValue::from_static("acct_1"));

    let (token, account_id) =
        source_codex_oauth_credentials(&provider, &headers).expect("oauth credentials");

    assert_eq!(token, "token-from-codex");
    assert_eq!(account_id.as_deref(), Some("acct_1"));
}

#[test]
fn source_codex_oauth_credentials_rejects_proxy_placeholder() {
    let provider = test_codex_official_provider();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer PROXY_MANAGED"),
    );

    assert!(source_codex_oauth_credentials(&provider, &headers).is_none());
}

#[test]
fn source_codex_oauth_credentials_does_not_reuse_third_party_bearer() {
    let provider = test_provider_with_type(None);
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer third-party-api-key"),
    );

    assert!(source_codex_oauth_credentials(&provider, &headers).is_none());
}

#[test]
fn streaming_auto_tool_choice_enables_hosted_loop_by_default() {
    let request = serde_json::json!({
        "stream": true,
        "tool_choice": "auto",
        "tools": [
            {"type": "web_search"},
            {"type": "function", "name": "shell", "parameters": {"type": "object"}}
        ]
    });

    // 默认（未配置 streamingAuto）：流式 auto 也接管 hosted loop，
    // 让第三方模型在流式下能用官方 web_search / image_generation。
    let default_settings = serde_json::json!({});
    assert!(should_enable_hosted_tool_loop(
        &request,
        true,
        &default_settings
    ));
}

#[test]
fn hosted_tool_choice_name_only_matches_explicit_ccsm_tools() {
    assert_eq!(
        hosted_tool_choice_name(&serde_json::json!({
            "tool_choice": {"type": "web_search"}
        })),
        Some("web_search")
    );
    assert_eq!(
        hosted_tool_choice_name(&serde_json::json!({
            "tool_choice": {
                "type": "function",
                "function": {"name": "web_search"}
            }
        })),
        Some("web_search")
    );
    assert_eq!(
        hosted_tool_choice_name(&serde_json::json!({
            "tool_choice": "auto"
        })),
        None
    );
    assert_eq!(
        hosted_tool_choice_name(&serde_json::json!({
            "tool_choice": {
                "type": "function",
                "function": {"name": "lookup"}
            }
        })),
        None
    );
}

#[test]
fn streaming_auto_disabled_via_settings_omits_hosted_loop() {
    let request = serde_json::json!({
        "stream": true,
        "tool_choice": "auto",
        "tools": [
            {"type": "web_search"},
            {"type": "function", "name": "shell", "parameters": {"type": "object"}}
        ]
    });

    // 显式关闭 streamingAuto：回退到「流式 auto 不接管」，托管工具从投影省略，
    // 用于规避 Qwen 长上下文 blank-thinking 回归。
    let disabled_settings = serde_json::json!({
        "hostedTools": { "streamingAuto": { "enabled": false } }
    });
    assert!(!should_enable_hosted_tool_loop(
        &request,
        true,
        &disabled_settings
    ));

    // 关闭后，显式 tool_choice 指向 hosted tool 仍接管（调用方明确要这个桥）。
    let explicit_request = serde_json::json!({
        "stream": true,
        "tool_choice": {"type": "web_search"},
        "tools": [{"type": "web_search"}]
    });
    assert!(should_enable_hosted_tool_loop(
        &explicit_request,
        true,
        &disabled_settings
    ));
}

#[test]
fn explicit_hosted_tool_choice_may_use_buffered_hosted_loop() {
    for hosted_type in ["web_search", "image_generation"] {
        let request = serde_json::json!({
            "stream": true,
            "tool_choice": {"type": hosted_type},
            "tools": [{"type": hosted_type}]
        });

        let settings = serde_json::json!({});
        assert!(should_enable_hosted_tool_loop(&request, true, &settings));
    }
}

#[test]
fn non_streaming_auto_request_keeps_hosted_tool_loop() {
    let request = serde_json::json!({
        "stream": false,
        "tool_choice": "auto",
        "tools": [{"type": "web_search"}]
    });

    let settings = serde_json::json!({});
    assert!(should_enable_hosted_tool_loop(&request, false, &settings));
}

/// 验证 hosted web_search loop 会消费第一轮工具调用、回灌 tool output 并返回最终 Chat 响应。
#[tokio::test]
async fn hosted_web_search_loop_appends_tool_output_and_marks_response() {
    use crate::proxy::providers::hosted_tools::web_search::HostedWebSearchConfig;

    let initial_response = ProxyResponse::buffered(
        StatusCode::OK,
        HeaderMap::new(),
        Bytes::from(
            json!({
                "id": "chatcmpl_search",
                "object": "chat.completion",
                "created": 1,
                "model": "deepseek-v4-flash",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_search",
                            "type": "function",
                            "function": {
                                "name": "web_search",
                                "arguments": "{\"query\":\"\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        ),
    );
    let mut chat_request = json!({
        "model": "deepseek-v4-flash",
        "messages": [{ "role": "user", "content": "Search." }],
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_bodies_for_closure = sent_bodies.clone();

    let final_response = run_hosted_tool_chat_loop(
        initial_response,
        &mut chat_request,
        &HostedToolLoopConfig {
            web_search: Some(HostedWebSearchConfig::default()),
            image_generation: None,
        },
        &Err("test no credentials".to_string()),
        move |body| {
            let sent_bodies = sent_bodies_for_closure.clone();
            let body = body.clone();
            async move {
                sent_bodies.lock().unwrap().push(body);
                Ok(ProxyResponse::buffered(
                    StatusCode::OK,
                    HeaderMap::new(),
                    Bytes::from(
                        json!({
                            "id": "chatcmpl_final",
                            "object": "chat.completion",
                            "created": 2,
                            "model": "deepseek-v4-flash",
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "Search was unavailable."
                                },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    ),
                ))
            }
        },
        None,
        true,
        None,
        "session",
        "deepseek-v4-flash",
        "provider",
        false,
    )
    .await
    .expect("hosted web_search loop should finish");

    assert_eq!(final_response.status(), StatusCode::OK);
    assert!(final_response
        .headers()
        .contains_key(HOSTED_TOOL_LOOP_HEADER));
    let final_body = serde_json::from_slice::<Value>(
        &final_response
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
    )
    .expect("final chat response json");
    assert_eq!(
        final_body["choices"][0]["message"]["content"],
        "Search was unavailable."
    );

    let sent = sent_bodies.lock().unwrap();
    assert_eq!(sent.len(), 1, "loop should resend Chat request once");
    assert_eq!(sent[0]["stream"], false);
    assert!(sent[0].get("stream_options").is_none());
    let messages = sent[0]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_search");
    let tool_content: Value = serde_json::from_str(
        messages[2]["content"]
            .as_str()
            .expect("tool content should be JSON string"),
    )
    .expect("tool content json");
    assert!(tool_content.get("error").is_some());
    assert_eq!(tool_content["sources"], json!([]));
}

/// 验证 hosted image_generation loop 会消费第一轮工具调用并回灌错误或结果。
#[tokio::test]
async fn hosted_image_generation_loop_appends_tool_output_and_marks_response() {
    use crate::proxy::providers::hosted_tools::image_generation::HostedImageGenerationConfig;

    let initial_response = ProxyResponse::buffered(
        StatusCode::OK,
        HeaderMap::new(),
        Bytes::from(
            json!({
                "id": "chatcmpl_image",
                "object": "chat.completion",
                "created": 1,
                "model": "kimi-k3",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_image",
                            "type": "function",
                            "function": {
                                "name": "generate_image",
                                "arguments": "{\"prompt\":\"a robot\"}"
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
        ),
    );
    let mut chat_request = json!({
        "model": "kimi-k3",
        "messages": [{ "role": "user", "content": "Generate." }],
        "stream": true,
        "stream_options": { "include_usage": true }
    });
    let sent_bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent_bodies_for_closure = sent_bodies.clone();

    let final_response = run_hosted_tool_chat_loop(
        initial_response,
        &mut chat_request,
        &HostedToolLoopConfig {
            web_search: None,
            image_generation: Some(HostedImageGenerationConfig::default()),
        },
        &Err("test no credentials".to_string()),
        move |body| {
            let sent_bodies = sent_bodies_for_closure.clone();
            let body = body.clone();
            async move {
                sent_bodies.lock().unwrap().push(body);
                Ok(ProxyResponse::buffered(
                    StatusCode::OK,
                    HeaderMap::new(),
                    Bytes::from(
                        json!({
                            "id": "chatcmpl_image_final",
                            "object": "chat.completion",
                            "created": 2,
                            "model": "kimi-k3",
                            "choices": [{
                                "message": {
                                    "role": "assistant",
                                    "content": "Image generation was unavailable."
                                },
                                "finish_reason": "stop"
                            }]
                        })
                        .to_string(),
                    ),
                ))
            }
        },
        None,
        true,
        None,
        "session",
        "kimi-k3",
        "provider",
        false,
    )
    .await
    .expect("hosted image_generation loop should finish");

    assert_eq!(final_response.status(), StatusCode::OK);
    assert!(final_response
        .headers()
        .contains_key(HOSTED_TOOL_LOOP_HEADER));
    let final_body = serde_json::from_slice::<Value>(
        &final_response
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap(),
    )
    .expect("final chat response json");
    assert_eq!(
        final_body["choices"][0]["message"]["content"],
        "Image generation was unavailable."
    );

    let sent = sent_bodies.lock().unwrap();
    assert_eq!(sent.len(), 1, "loop should resend Chat request once");
    assert_eq!(sent[0]["stream"], false);
    assert!(sent[0].get("stream_options").is_none());
    let messages = sent[0]["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_image");
    let tool_content: Value = serde_json::from_str(
        messages[2]["content"]
            .as_str()
            .expect("tool content should be JSON string"),
    )
    .expect("tool content json");
    assert!(tool_content.get("error").is_some());
    assert_eq!(tool_content["artifact_path"], "");
}

#[test]
fn exact_header_case_preserved_for_native_claude_only() {
    let provider = test_provider_with_type(None);

    assert!(should_preserve_exact_header_case(
        "Claude",
        &provider,
        Some("anthropic"),
        false
    ));
    assert!(!should_preserve_exact_header_case(
        "Claude",
        &provider,
        Some("openai_responses"),
        false
    ));
    assert!(!should_preserve_exact_header_case(
        "Codex", &provider, None, false
    ));
    assert!(!should_preserve_exact_header_case(
        "Gemini", &provider, None, false
    ));
}

#[test]
fn exact_header_case_skipped_for_codex_oauth_and_copilot() {
    let codex_oauth = test_provider_with_type(Some("codex_oauth"));
    let copilot = test_provider_with_type(Some("github_copilot"));

    assert!(!should_preserve_exact_header_case(
        "Claude",
        &codex_oauth,
        Some("openai_responses"),
        false
    ));
    assert!(!should_preserve_exact_header_case(
        "Claude",
        &copilot,
        Some("openai_chat"),
        true
    ));
}

#[test]
fn rewrite_claude_transform_endpoint_strips_beta_for_chat_completions() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/v1/messages?beta=true&foo=bar",
        "openai_chat",
        false,
        &json!({ "model": "gpt-5.4" }),
    );

    assert_eq!(endpoint, "/v1/chat/completions?foo=bar");
    assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
}

#[test]
fn rewrite_claude_transform_endpoint_strips_beta_for_responses() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/claude/v1/messages?beta=true&x-id=1",
        "openai_responses",
        false,
        &json!({ "model": "gpt-5.4" }),
    );

    assert_eq!(endpoint, "/v1/responses?x-id=1");
    assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
}

#[test]
fn rewrite_codex_responses_endpoint_to_chat_preserves_query() {
    let (endpoint, passthrough_query) =
        rewrite_codex_responses_endpoint_to_chat("/v1/responses?foo=bar");

    assert_eq!(endpoint, "/chat/completions?foo=bar");
    assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
}

#[test]
fn prepend_claude_code_system_prompt_from_string() {
    let mut body = json!({ "system": "You are a Codex agent." });
    prepend_claude_code_system_prompt(&mut body);
    let system = body["system"].as_array().unwrap();
    assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
    assert_eq!(system[1]["text"], "You are a Codex agent.");
}

#[test]
fn prepend_claude_code_system_prompt_when_absent() {
    let mut body = json!({});
    prepend_claude_code_system_prompt(&mut body);
    let system = body["system"].as_array().unwrap();
    assert_eq!(system.len(), 1);
    assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
}

#[test]
fn prepend_claude_code_system_prompt_is_idempotent() {
    let mut body = json!({ "system": "orig" });
    prepend_claude_code_system_prompt(&mut body);
    prepend_claude_code_system_prompt(&mut body);
    let system = body["system"].as_array().unwrap();
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"], CLAUDE_CODE_SYSTEM_IDENTITY);
    assert_eq!(system[1]["text"], "orig");
}

#[test]
fn rewrite_codex_responses_endpoint_to_anthropic_preserves_query() {
    let (endpoint, passthrough_query) =
        rewrite_codex_responses_endpoint_to_anthropic("/responses?x=1");
    assert_eq!(endpoint, "/v1/messages?x=1");
    assert_eq!(passthrough_query.as_deref(), Some("x=1"));

    let (endpoint, _) = rewrite_codex_responses_endpoint_to_anthropic("/v1/responses");
    assert_eq!(endpoint, "/v1/messages");
}

#[test]
fn codex_anthropic_full_endpoint_guard_avoids_double_messages() {
    // On the Codex→Anthropic path a base URL already ending in `/v1/messages` (switch
    // off) must be treated as a full endpoint by the real `base_url_is_full_endpoint`.
    // The pasted URL is used verbatim (plus preserved query). Includes
    // query/fragment/whitespace suffixes, which must not hide the endpoint (fix: a base
    // like `.../v1/messages?beta=true` previously evaded the suffix check).
    for base in [
        "https://host.example/v1/messages",
        "https://host.example/v1/messages/",
        "https://host.example/api/v1/messages", // prefixed gateway
        "https://host.example/v1/messages?beta=true",
        "https://host.example/v1/messages/?beta=true",
        "https://host.example/v1/messages#frag",
        "  https://host.example/v1/messages  ",
    ] {
        assert!(
            base_url_is_full_endpoint(base, "/v1/messages"),
            "expected full-endpoint match: {base:?}"
        );
    }
    assert_eq!(
        append_query_to_full_url("https://host.example/v1/messages", Some("x=1")),
        "https://host.example/v1/messages?x=1"
    );
    // A base URL that already carries its own query is preserved verbatim (no double
    // `/v1/messages`, query kept).
    assert_eq!(
        append_query_to_full_url("https://host.example/v1/messages?beta=true", None),
        "https://host.example/v1/messages?beta=true"
    );

    // A non-endpoint base (origin/prefix) must NOT match, so build_url still appends.
    assert!(!base_url_is_full_endpoint(
        "https://host.example",
        "/v1/messages"
    ));
    assert!(!base_url_is_full_endpoint(
        "https://host.example/v1",
        "/v1/messages"
    ));
    // The shared helper also backs the Chat path's `/chat/completions` guard.
    assert!(base_url_is_full_endpoint(
        "https://host.example/v1/chat/completions?api-version=2024",
        "/chat/completions"
    ));
}

#[test]
fn codex_client_fingerprint_headers_are_dropped_for_anthropic_upstreams() {
    // Codex/OpenAI fingerprints a native Claude Code client never sends → must drop.
    for header in [
        "originator",
        "session_id",
        "session-id",
        "thread-id",
        "conversation_id",
        "chatgpt-account-id",
        "x-openai-subagent",
        "x-client-request-id",
        "x-codex-window-id",
        "openai-beta",
        "version",
        "openai-organization",
        "openai-project",
        "x-stainless-lang",
        "x-stainless-runtime",
        "x-codex-turn-id",
    ] {
        assert!(
            is_codex_client_fingerprint_header(header),
            "expected {header} to be dropped while impersonating Claude Code"
        );
    }

    // Headers a real Claude Code client sends (or that the forwarder rebuilds) must
    // NOT be caught by the denylist.
    for header in [
        "anthropic-version",
        "anthropic-beta",
        "user-agent",
        "accept",
        "content-type",
        "x-app",
    ] {
        assert!(
            !is_codex_client_fingerprint_header(header),
            "{header} must be preserved while impersonating Claude Code"
        );
    }
}

#[test]
fn codex_anthropic_2xx_error_envelope_is_detected_for_failover() {
    let body = br#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#;
    assert_eq!(
        codex_anthropic_error_envelope_message(body).as_deref(),
        Some("overloaded_error: busy")
    );
    assert!(
        codex_anthropic_error_envelope_message(br#"{"type":"message","content":[]}"#).is_none()
    );
}

#[test]
fn responses_2xx_failure_is_detected_for_failover() {
    assert_eq!(
        responses_error_envelope_message(
            br#"{"status":"failed","error":{"type":"server_error","message":"busy"},"output":[]}"#
        )
        .as_deref(),
        Some("server_error: busy")
    );
    assert_eq!(
        responses_error_envelope_message(br#"{"status":"cancelled","output":[]}"#).as_deref(),
        Some("cancelled: response generation was cancelled")
    );
    assert!(responses_error_envelope_message(
            br#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}"#
        )
        .is_none());
    assert!(responses_error_envelope_message(
        br#"{"status":"completed","error":null,"output":[]}"#
    )
    .is_none());
}

#[tokio::test]
async fn codex_anthropic_streaming_adaptation_replays_fragmented_sse_with_json_mime() {
    let mut forwarder = test_forwarder(Duration::ZERO, Duration::from_secs(1));
    forwarder.streaming_idle_timeout = Duration::from_secs(1);
    let prefix = b"event:";
    let tail = Bytes::from_static(b" message_start\ndata: {}\n\n");
    for chunk_size in [1, 2, prefix.len()] {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("Application/JSON; charset=utf-8"),
        );
        headers.insert("x-request-id", http::HeaderValue::from_static("fixture"));
        let (release_tail, receive_tail) = tokio::sync::oneshot::channel();
        let chunks = prefix
            .chunks(chunk_size)
            .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)));
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            headers,
            futures::stream::iter(chunks).chain(futures::stream::once(async move {
                Ok(receive_tail.await.expect("test releases the body tail"))
            })),
        );
        let response = forwarder
            .prepare_success_response_for_failover(
                response,
                true,
                StreamPrimingPolicy::CodexAdapted,
            )
            .await
            .expect("first chunk is ready");
        let prepared = forwarder.prepare_codex_anthropic_success_response(response, true);
        tokio::pin!(prepared);
        let std::task::Poll::Ready(prepared) = futures::poll!(prepared.as_mut()) else {
            panic!("SSE recognition must not wait for the body tail (chunk size {chunk_size})");
        };
        let prepared = prepared.expect("SSE mislabeled as JSON must remain a stream");
        assert_eq!(prepared.status(), StatusCode::OK);
        assert_eq!(
            prepared.headers()[http::header::CONTENT_TYPE],
            "text/event-stream",
        );
        assert_eq!(prepared.headers()["x-request-id"], "fixture");
        release_tail.send(tail.clone()).unwrap();
        let mut body = prepared.bytes_stream().boxed();
        let mut expected = prefix.to_vec();
        expected.extend_from_slice(&tail);
        let mut actual = Vec::new();
        while let Some(item) = body.next().await {
            actual.extend_from_slice(&item.unwrap());
        }
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn codex_anthropic_streaming_adaptation_preserves_plain_and_gzip_json() {
    use std::io::Write;

    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    for gzip in [false, true] {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        let mut body = br#"{"type":"message","content":[]}"#.to_vec();
        if gzip {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&body).unwrap();
            body = encoder.finish().unwrap();
            headers.insert("content-encoding", http::HeaderValue::from_static("gzip"));
        }
        let chunks = body
            .chunks(2)
            .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            headers.clone(),
            futures::stream::iter(chunks),
        );
        let prepared = forwarder
            .prepare_codex_anthropic_success_response(response, true)
            .await
            .expect("a gateway may return genuine 2xx JSON despite stream:true");
        assert_eq!(prepared.status(), StatusCode::OK);
        assert_eq!(prepared.headers(), &headers);
        assert_eq!(
            prepared.bytes_with_limit(1024).await.unwrap().as_ref(),
            body.as_slice(),
        );
    }
}

#[tokio::test]
async fn adapted_2xx_terminal_exclusions_survive_decoding_without_failover() {
    use std::io::Write;

    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let provider = test_provider_with_type(None);
    for anthropic in [false, true] {
        for (code, pending, retryable) in [
            ("cancelled", false, false),
            ("ccswitch_response_result_unknown", true, false),
            ("overloaded_error", false, true),
        ] {
            let mut envelope = if anthropic {
                json!({"type":"error"})
            } else {
                json!({"status":"failed"})
            };
            // The adapter's message extraction alone keeps this auth-like
            // type and loses the actual cancellation/unknown code.
            envelope["error"] = json!({
                "type": if retryable { "overloaded_error" } else { "authentication_error" },
                "code": code,
                "message": "provider rejected the request",
            });
            for gzip in [false, true] {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                let mut bytes = serde_json::to_vec(&envelope).unwrap();
                if gzip {
                    let mut encoder =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                    encoder.write_all(&bytes).unwrap();
                    bytes = encoder.finish().unwrap();
                    headers.insert("content-encoding", http::HeaderValue::from_static("gzip"));
                }
                let response = ProxyResponse::buffered(StatusCode::OK, headers, Bytes::from(bytes));
                let error = match if anthropic {
                    forwarder
                        .prepare_codex_anthropic_success_response(response, true)
                        .await
                } else {
                    forwarder
                        .validate_responses_success_response(response)
                        .await
                } {
                    Ok(_) => panic!("expected an explicit terminal error"),
                    Err(error) => error,
                };
                assert_eq!(
                    forwarder.categorize_proxy_error(&error, &provider),
                    if retryable {
                        ErrorCategory::Retryable
                    } else {
                        ErrorCategory::NonRetryable
                    },
                    "{code}; anthropic={anthropic}; gzip={gzip}",
                );
                if pending {
                    assert!(matches!(error, ProxyError::ResponsePending(_)));
                } else if retryable {
                    assert!(matches!(error, ProxyError::TransformError(_)));
                } else {
                    let ProxyError::UpstreamError {
                        body: Some(body), ..
                    } = error
                    else {
                        panic!("expected a typed cancellation");
                    };
                    let payload: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(payload["error"]["code"], "cancelled");
                }
            }
        }
    }
}

#[tokio::test]
async fn adapted_2xx_explicit_retry_denial_is_non_retryable_for_both_protocols() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    for anthropic in [false, true] {
        let envelope = if anthropic {
            json!({
                "type": "error",
                "error": {
                    "type": "server_error",
                    "code": "overloaded_error",
                    "message": "do not replay",
                    "retryable": false
                }
            })
        } else {
            json!({
                "status": "failed",
                "error": {
                    "type": "server_error",
                    "code": "overloaded_error",
                    "message": "do not replay",
                    "retryable": false
                }
            })
        };
        let response = ProxyResponse::buffered(
            StatusCode::OK,
            http::HeaderMap::new(),
            Bytes::from(serde_json::to_vec(&envelope).unwrap()),
        );
        let error = match if anthropic {
            forwarder
                .validate_codex_anthropic_success_response(response)
                .await
        } else {
            forwarder
                .validate_responses_success_response(response)
                .await
        } {
            Err(error) => error,
            Ok(_) => panic!("explicit retry denial must fail before adapter conversion"),
        };
        assert!(matches!(
            error,
            ProxyError::UpstreamError { status: 400, .. }
        ));
        let ProxyError::UpstreamError {
            body: Some(body), ..
        } = &error
        else {
            unreachable!();
        };
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["error"]["retryable"], false);
    }
}

#[tokio::test]
async fn codex_adapted_priming_passes_through_complete_and_fragmented_terminal_sse() {
    let terminal = concat!(
            "event: response.failed\n",
            "data: {\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"ccswitch_response_result_unknown\"}}}\n\n"
        );
    let retryable = concat!(
            "event: response.failed\n",
            "data: {\"response\":{\"status\":\"failed\",\"error\":{\"type\":\"server_error\",\"message\":\"busy\",\"retryable\":true}}}\n\n"
        );
    let forwarder = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));

    for chunks in [
        vec![Bytes::from_static(terminal.as_bytes())],
        terminal
            .as_bytes()
            .chunks(7)
            .map(Bytes::copy_from_slice)
            .collect::<Vec<_>>(),
    ] {
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>)),
        );
        let prepared = forwarder
            .prepare_success_response_for_failover(
                response,
                true,
                StreamPrimingPolicy::CodexAdapted,
            )
            .await
            .expect("canonical no-replay terminal must reach the adapter");
        assert_eq!(
            prepared
                .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                .await
                .unwrap()
                .as_ref(),
            terminal.as_bytes(),
        );
    }

    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            retryable.as_bytes(),
        ))]),
    );
    assert!(matches!(
        forwarder
            .prepare_success_response_for_failover(
                response,
                true,
                StreamPrimingPolicy::CodexAdapted,
            )
            .await,
        Err(ProxyError::UpstreamError { status: 503, .. })
    ));
}

#[tokio::test]
async fn stream_priming_preserves_output_before_or_inside_a_failure() {
    let mut forwarder = test_forwarder(Duration::ZERO, Duration::from_secs(1));
    forwarder.capacity_retry_enabled = false;
    let scaffold = r#"{"type":"response.created","response":{"id":"fixture"}}"#;
    let settled = r#"{"type":"error","error":{"code":"overloaded_error"}}"#;
    for (policy, decisive) in [
        (
            StreamPrimingPolicy::Failover,
            r#"{"type":"response.output_text.delta","delta":"fixture"}"#,
        ),
        (
            StreamPrimingPolicy::Failover,
            r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"overloaded_error"},"output":[{"type":"message"}]}}"#,
        ),
        (
            StreamPrimingPolicy::CodexAdapted,
            r#"{"choices":[{"delta":{"content":"fixture"}}]}"#,
        ),
        (
            StreamPrimingPolicy::CodexAdapted,
            r#"{"type":"error","error":{"code":"overloaded_error"},"choices":[{"delta":{"content":"fixture"}}]}"#,
        ),
        (
            StreamPrimingPolicy::CodexAdapted,
            r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"fixture"}}"#,
        ),
        (
            StreamPrimingPolicy::CodexAdapted,
            r#"{"type":"error","error":{"code":"overloaded_error"},"message":{"content":[{"type":"text","text":"fixture"}]}}"#,
        ),
    ] {
        for trailing_frames in [1, 1024] {
            RESPONSES_PRIMING_WORK.with(|work| {
                *work.borrow_mut() = ResponsesPrimingWork::default();
            });
            let first = Bytes::from(format!(
                "data: {scaffold}\r\n\ndata: {decisive}\n\n{}",
                format!("data: {settled}\n\n").repeat(trailing_frames),
            ));
            let response = ProxyResponse::buffered(StatusCode::OK, HeaderMap::new(), first.clone());
            let prepared = forwarder
                .prepare_success_response_for_failover(response, true, policy)
                .await
                .expect("model output must preclude provider replay");
            let work = RESPONSES_PRIMING_WORK.with(|work| *work.borrow());
            assert_eq!(work.first_chunk_sse_json_parses, 2, "{work:?}");
            assert_eq!(
                work.first_chunk_sse_json_parse_bytes,
                scaffold.len() + decisive.len(),
                "{work:?}",
            );
            assert_eq!(
                prepared
                    .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                    .await
                    .unwrap(),
                first,
            );
        }
    }
}

#[tokio::test]
async fn responses_stream_priming_preserves_fragmented_failure_with_output() {
    let mixed = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"overloaded_error"},"output":[{"type":"message"}],"usage":{"input_tokens":5}}}"#;
    let wire = format!("event: response.failed\r\ndata: {mixed}\r\n\n");
    let forwarder = test_forwarder(Duration::ZERO, Duration::from_secs(1));
    for chunk_size in [1, wire.len()] {
        RESPONSES_PRIMING_WORK.with(|work| {
            *work.borrow_mut() = ResponsesPrimingWork::default();
        });
        let chunks = wire
            .as_bytes()
            .chunks(chunk_size)
            .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
            .collect::<Vec<_>>();
        let expected_appends = chunks.len();
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter(chunks),
        );
        let prepared = forwarder
            .validate_responses_stream_start(response)
            .await
            .expect("same-frame output must preclude provider replay");
        let work = RESPONSES_PRIMING_WORK.with(|work| *work.borrow());
        assert_eq!(work.sse_json_parses, 1, "{work:?}");
        assert_eq!(work.sse_json_parse_bytes, mixed.len(), "{work:?}");
        assert_eq!(work.scanned_bytes, wire.len(), "{work:?}");
        assert_eq!(work.replay_appends, expected_appends, "{work:?}");
        assert_eq!(
            prepared
                .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                .await
                .unwrap()
                .as_ref(),
            wire.as_bytes(),
        );
    }
}

#[tokio::test]
async fn adapted_2xx_json_failure_with_output_is_pending() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let responses =
        r#"{"status":"failed","error":{"code":"overloaded_error"},"output":[{"type":"message"}]}"#;
    let anthropic = r#"{"type":"error","error":{"code":"overloaded_error"},"content":[{"type":"text","text":"fixture"}]}"#;
    assert!(matches!(
        inspect_responses_json_document(responses),
        Some(Err(ProxyError::ResponsePending(_))),
    ));
    for (body, is_anthropic) in [(responses, false), (anthropic, true)] {
        let response = ProxyResponse::buffered(
            StatusCode::OK,
            HeaderMap::new(),
            Bytes::from_static(body.as_bytes()),
        );
        let result = if is_anthropic {
            forwarder
                .validate_codex_anthropic_success_response(response)
                .await
        } else {
            forwarder
                .validate_responses_success_response(response)
                .await
        };
        assert!(matches!(result, Err(ProxyError::ResponsePending(_))));
    }
}

#[test]
fn responses_stream_priming_does_not_merge_mixed_line_endings() {
    let created = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\"}\n\r\n",
    );
    let failed = concat!(
            "event: response.failed\r\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"type\":\"server_error\",\"message\":\"fixture\"}}}\r\n\n",
        );
    let delta = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ignored\"}\n\n",
    );
    let wire = format!("{created}{failed}{delta}");
    let failure_end = created.len() + failed.len();
    for chunk_size in [1, 7, wire.len()] {
        let mut inspector = ResponsesStreamStartInspection::default();
        let outcome = wire
            .as_bytes()
            .chunks(chunk_size)
            .find_map(|chunk| inspector.push(chunk));
        assert!(matches!(outcome, Some(Err(_))));
        assert_eq!(inspector.scanned_bytes, failure_end);
        assert_eq!(inspector.frame_bytes, failure_end);
        assert!(inspector.peak_pending_bytes <= created.len().max(failed.len()));
    }
}

#[test]
fn responses_stream_priming_explicit_retry_denial_is_non_retryable() {
    let failed = concat!(
            "event: response.failed\n",
            "data: {\"response\":{\"status\":\"failed\",\"error\":{\"type\":\"server_error\",\"retryable\":false}}}"
        );
    assert!(matches!(
        inspect_responses_start_event(failed),
        Some(Err(ProxyError::UpstreamError { status: 400, .. }))
    ));
}

#[test]
fn responses_stream_priming_preserves_pending_and_cancelled_terminals() {
    let mixed = concat!(
            "event: response.cancelled
",
            "data: {\"response\":{\"status\":\"cancelled\",\"error\":{\"code\":\"ccswitch_response_result_unknown\"}}}"
        );
    assert!(matches!(
        inspect_responses_start_event(mixed),
        Some(Err(ProxyError::ResponsePending(_)))
    ));
    let cancelled = "event: response.cancelled
data: {}";
    assert!(matches!(
        inspect_responses_start_event(cancelled),
        Some(Err(ProxyError::UpstreamError { status: 400, .. }))
    ));
}

#[test]
fn responses_stream_priming_fragmented_work_is_linear() {
    for size in [32, 64 * 1024] {
        let json = format!(
            r#"{{"status":"completed","output":["{}"]}}"#,
            "x".repeat(size)
        );
        let sse = format!(
            "event: response.output_text.delta
data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}

",
            "x".repeat(size),
        );
        for wire in [&json, &sse] {
            for chunk_size in [1, 97, 8192] {
                for _poll in 0..3 {
                    let mut inspector = ResponsesStreamStartInspection::default();
                    let mut outcome = None;
                    let mut chunks = 0;
                    for chunk in wire.as_bytes().chunks(chunk_size) {
                        chunks += 1;
                        if let Some(result) = inspector.push(chunk) {
                            outcome = Some(result);
                            break;
                        }
                    }
                    assert!(matches!(outcome, Some(Ok(()))));
                    assert!(
                        inspector.scanned_bytes <= wire.len(),
                        "priming rescanned a growing prefix: {} > {}",
                        inspector.scanned_bytes,
                        wire.len(),
                    );
                    assert!(
                        inspector.json_bytes <= wire.len(),
                        "priming reparsed a growing JSON prefix: {} > {}",
                        inspector.json_bytes,
                        wire.len(),
                    );
                    assert!(
                        inspector.frame_bytes <= wire.len(),
                        "priming reinspected a complete frame",
                    );
                    assert_eq!(inspector.received_bytes, wire.len());
                    assert!(inspector.peak_pending_bytes <= wire.len());
                    assert!(
                        inspector.replay_accounting_steps <= chunks,
                        "priming recounted previously retained chunks: {} > {}",
                        inspector.replay_accounting_steps,
                        chunks,
                    );
                }
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn responses_stream_priming_wrapper_work_is_linear() {
    let created_data = r#"{"type":"response.created"}"#;
    let created = format!(
        "event: response.created\r
data: {created_data}\r
\r
"
    );
    let delta_data = r#"{"type":"response.output_text.delta","delta":"hi"}"#;
    let delta = format!(
        "event: response.output_text.delta
data: {delta_data}

"
    );
    for size in [32, 64 * 1024] {
        let json = format!(
            r#"{{"status":"completed","output":["{}"]}}"#,
            "x".repeat(size)
        );
        let lifecycle_count = if size == 32 { 1 } else { 1024 };
        let sse = format!("{}{delta}", created.repeat(lifecycle_count));
        for (wire, is_json) in [(&json, true), (&sse, false)] {
            for chunk_size in [1, 97, wire.len()] {
                for _attempt in 0..3 {
                    RESPONSES_PRIMING_WORK.with(|work| {
                        *work.borrow_mut() = ResponsesPrimingWork::default();
                    });
                    let chunks = wire
                        .as_bytes()
                        .chunks(chunk_size)
                        .map(|bytes| Ok::<_, std::io::Error>(Bytes::copy_from_slice(bytes)))
                        .collect::<Vec<_>>();
                    let expected_appends = chunks.len();
                    let response = ProxyResponse::streamed(
                        StatusCode::OK,
                        HeaderMap::new(),
                        futures::stream::iter(chunks),
                    );
                    let prepared = test_forwarder(Duration::ZERO, Duration::ZERO)
                        .validate_responses_stream_start(response)
                        .await
                        .expect("wrapper must inspect then replay the complete response");
                    let work = RESPONSES_PRIMING_WORK.with(|work| *work.borrow());
                    assert_eq!(work.finished_inspectors, 1, "{work:?}");
                    assert_eq!(work.scanned_bytes, wire.len(), "{work:?}");
                    assert_eq!(work.replay_accounting_steps, expected_appends, "{work:?}");
                    assert_eq!(work.replay_appends, expected_appends, "{work:?}");
                    assert_eq!(work.replay_bytes, wire.len(), "{work:?}");
                    if is_json {
                        assert_eq!(work.json_parses, 1, "{work:?}");
                        assert_eq!(work.json_parse_bytes, wire.len(), "{work:?}");
                        assert_eq!(work.sse_json_parses, 0, "{work:?}");
                        assert_eq!(work.sse_json_parse_bytes, 0, "{work:?}");
                        assert_eq!(work.frame_bytes, 0, "{work:?}");
                        assert_eq!(work.peak_pending_bytes, wire.len(), "{work:?}");
                    } else {
                        assert_eq!(work.json_parses, 0, "{work:?}");
                        assert_eq!(work.json_parse_bytes, 0, "{work:?}");
                        assert_eq!(work.sse_json_parses, lifecycle_count + 1, "{work:?}");
                        assert_eq!(
                            work.sse_json_parse_bytes,
                            lifecycle_count * created_data.len() + delta_data.len(),
                            "{work:?}"
                        );
                        assert_eq!(work.frame_bytes, wire.len(), "{work:?}");
                        assert_eq!(
                            work.peak_pending_bytes,
                            created.len().max(delta.len()),
                            "{work:?}"
                        );
                    }
                    assert_eq!(
                        prepared
                            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                            .await
                            .unwrap()
                            .as_ref(),
                        wire.as_bytes()
                    );
                }
            }
        }
    }
}

#[test]
fn responses_stream_priming_many_lifecycle_frames_are_inspected_once() {
    let created = concat!(
        "event: response.created\r\n",
        "data: {\"type\":\"response.created\"}\n\r\n",
    );
    let delta = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\r\n\n",
    );
    for count in [1, 1024] {
        let wire = format!("{}{delta}", created.repeat(count));
        for chunk_size in [1, 97, wire.len()] {
            let mut inspector = ResponsesStreamStartInspection::default();
            let mut outcome = None;
            for chunk in wire.as_bytes().chunks(chunk_size) {
                if let Some(result) = inspector.push(chunk) {
                    outcome = Some(result);
                    break;
                }
            }
            assert!(matches!(outcome, Some(Ok(()))));
            assert_eq!(inspector.scanned_bytes, wire.len());
            assert_eq!(inspector.frame_bytes, wire.len());
            assert_eq!(inspector.json_bytes, 0);
            assert!(inspector.peak_pending_bytes <= created.len().max(delta.len()));
            assert_eq!(inspector.received_bytes, wire.len());
        }
    }
}

#[tokio::test]
async fn responses_stream_priming_preserves_fragmented_json_sse_and_raw_replay() {
    let json = json!({
        "status": "completed",
        "output": [{"text": "brace } [ quote \" slash \\ Unicode café 🦀"}],
    });
    let pretty_json = serde_json::to_string_pretty(&json).unwrap().replace(
        "]
", "]

",
    );
    let delta = format!(
        "event: response.output_text.delta\r
data: {}\r
\r
",
        json!({"type": "response.output_text.delta", "delta": "café 🦀"}),
    );
    let lifecycle = "event: response.created
data: {\"type\":\"response.created\"}

";
    let later_failure = "event: response.failed
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"after output\"}}}

";
    let sse = format!(
        "{lifecycle}: heartbeat

{delta}{later_failure}"
    );
    let unterminated = delta.trim_end().to_string();
    for wire in [pretty_json, sse, unterminated, format!("\u{2003}{}", json)] {
        for chunk_size in [1, 7, wire.len()] {
            let chunks: Vec<_> = wire
                .as_bytes()
                .chunks(chunk_size)
                .map(|bytes| Ok::<_, std::io::Error>(Bytes::copy_from_slice(bytes)))
                .collect();
            let response = ProxyResponse::streamed(
                StatusCode::OK,
                HeaderMap::new(),
                futures::stream::iter(chunks),
            );
            let prepared = test_forwarder(Duration::ZERO, Duration::ZERO)
                .validate_responses_stream_start(response)
                .await
                .expect("complete JSON or productive SSE must commit");
            assert_eq!(
                prepared
                    .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                    .await
                    .unwrap()
                    .as_ref(),
                wire.as_bytes(),
                "original fragmented bytes must be replayed unchanged",
            );
        }
    }
}

#[tokio::test]
async fn responses_stream_priming_semantic_failure_allows_a_fresh_attempt() {
    let failures = [
        "{
\"status\":\"failed\",

\"error\":{\"message\":\"fixture busy\"}}",
        "event: response.created
data: {\"type\":\"response.created\"}

event: response.failed
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"fixture busy\"}}}

",
    ];
    for wire in failures {
        for chunk_size in [1, 97] {
            let response = ProxyResponse::streamed(
                StatusCode::OK,
                HeaderMap::new(),
                futures::stream::iter(
                    wire.as_bytes()
                        .chunks(chunk_size)
                        .map(|bytes| Ok::<_, std::io::Error>(Bytes::copy_from_slice(bytes)))
                        .collect::<Vec<_>>(),
                ),
            );
            let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
            let error = forwarder.validate_responses_stream_start(response).await;
            assert!(matches!(error,
                Err(ProxyError::TransformError(message)) if message.contains("fixture busy")
            ));
            let next_wire = b"{\"status\":\"completed\",\"output\":[]}";
            let next = ProxyResponse::streamed(
                StatusCode::OK,
                HeaderMap::new(),
                futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(next_wire))]),
            );
            let prepared = forwarder
                .validate_responses_stream_start(next)
                .await
                .unwrap();
            assert_eq!(
                prepared
                    .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
                    .await
                    .unwrap()
                    .as_ref(),
                next_wire
            );
        }
    }
}

#[tokio::test]
async fn responses_stream_priming_rejects_truncation_and_same_chunk_json_junk() {
    for wire in [
        "{\"status\":\"completed\",\"output\":[",
        "{\"status\":\"completed\"} trailing junk",
        "{\"output\":]}",
        "event: response.created
data: {\"type\":\"response.created\"}

",
    ] {
        // Keep JSON trailing junk in the same transport chunk: as before,
        // bytes arriving only after a committed document cannot undo it.
        let response = ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::copy_from_slice(
                wire.as_bytes(),
            ))]),
        );
        assert!(matches!(
            test_forwarder(Duration::ZERO, Duration::ZERO)
                .validate_responses_stream_start(response)
                .await,
            Err(ProxyError::ForwardFailed(_))
        ));
    }
}

#[tokio::test]
async fn responses_stream_priming_byte_cap_preserves_buffered_and_remaining_bytes() {
    let wire = format!(
        ":{}

trailing raw bytes",
        "x".repeat(256 * 1024)
    );
    let response = ProxyResponse::streamed(
        StatusCode::OK,
        HeaderMap::new(),
        futures::stream::iter(
            wire.as_bytes()
                .chunks(997)
                .map(|bytes| Ok::<_, std::io::Error>(Bytes::copy_from_slice(bytes)))
                .collect::<Vec<_>>(),
        ),
    );
    let prepared = test_forwarder(Duration::ZERO, Duration::ZERO)
        .validate_responses_stream_start(response)
        .await
        .expect("priming cap must preserve passthrough");
    assert_eq!(
        prepared
            .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
            .await
            .unwrap()
            .as_ref(),
        wire.as_bytes()
    );
}

#[test]
fn responses_stream_start_semantic_failure_is_retryable() {
    let created = concat!(
        "event: response.created
",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}"
    );
    assert!(inspect_responses_start_event(created).is_none());

    let failed = concat!(
            "event: response.failed
",
            "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"type\":\"server_error\",\"message\":\"boom\"}}}"
        );
    assert!(matches!(
        inspect_responses_start_event(failed),
        Some(Err(ProxyError::TransformError(message))) if message.contains("boom")
    ));

    let delta = concat!(
        "event: response.output_text.delta
",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}"
    );
    assert!(matches!(inspect_responses_start_event(delta), Some(Ok(()))));
}

#[test]
fn responses_stream_start_accepts_unlabelled_whole_json() {
    assert!(matches!(
        inspect_responses_json_document(
            r#"{
                    "status": "completed",

                    "output": []
                }"#
        ),
        Some(Ok(()))
    ));
    assert!(inspect_responses_json_document(r#"{"status":"completed""#).is_none());

    let failed = inspect_responses_json_document(
        r#"{"status":"failed","error":{"message":"backend unavailable"}}"#,
    );
    assert!(
        matches!(failed, Some(Err(ProxyError::TransformError(message))) if message.contains("backend unavailable"))
    );
}

#[test]
fn codex_anthropic_cache_is_default_on_but_honors_sub_switch() {
    let default = codex_anthropic_cache_config(&OptimizerConfig::default());
    assert!(default.enabled);
    assert!(default.cache_injection);

    let disabled = codex_anthropic_cache_config(&OptimizerConfig {
        cache_injection: false,
        ..OptimizerConfig::default()
    });
    assert!(disabled.enabled);
    assert!(!disabled.cache_injection);
}

#[test]
fn invalid_client_history_is_not_retryable() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let provider = test_provider_with_type(None);
    assert_eq!(
        forwarder.categorize_proxy_error(
            &ProxyError::InvalidRequest("invalid historical tool arguments".to_string()),
            &provider,
        ),
        ErrorCategory::NonRetryable
    );
}

#[test]
fn official_codex_auth_failures_are_not_retryable() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let mut provider = test_provider_with_type(None);
    provider.id = "codex-official".to_string();
    provider.category = Some("official".to_string());

    for error in [
        ProxyError::AuthError("restart Codex".to_string()),
        ProxyError::UpstreamError {
            status: 401,
            body: None,
        },
        ProxyError::UpstreamError {
            status: 403,
            body: None,
        },
    ] {
        assert_eq!(
            forwarder.categorize_proxy_error(&error, &provider),
            ErrorCategory::NonRetryable
        );
    }
}

#[test]
fn xai_oauth_token_auth_failures_are_not_retryable() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let provider = test_provider_with_type(Some("xai_oauth"));

    // 本地取 token 失败 = 账号级问题（需重新登录），failover 无济于事
    assert_eq!(
        forwarder.categorize_proxy_error(
            &ProxyError::AuthError("xAI OAuth 认证失败".to_string()),
            &provider,
        ),
        ErrorCategory::NonRetryable
    );
    // 上游 401/403 保持 Retryable：换 provider 可能持有可用的 key
    assert_eq!(
        forwarder.categorize_proxy_error(
            &ProxyError::UpstreamError {
                status: 401,
                body: None,
            },
            &provider,
        ),
        ErrorCategory::Retryable
    );
}

#[test]
fn response_pending_is_not_retryable() {
    let forwarder = test_forwarder(Duration::ZERO, Duration::ZERO);
    let provider = test_provider_with_type(None);
    assert_eq!(
        forwarder.categorize_proxy_error(
            &ProxyError::ResponsePending(
                "upstream may still be processing the request".to_string(),
            ),
            &provider,
        ),
        ErrorCategory::NonRetryable
    );
}

#[test]
fn reqwest_connect_timeout_is_forward_failed_not_response_pending() {
    let err =
        map_reqwest_send_error_class(true, true, false, true, "error_sending_request".to_string());

    assert!(matches!(
        err,
        ProxyError::ForwardFailed(message) if message.contains("上游连接失败")
    ));
}

#[test]
fn dns_resolution_failures_are_the_only_transport_errors_that_trigger_shared_cooldown() {
    assert!(is_dns_resolution_failure(&ProxyError::ForwardFailed(
        "上游连接失败: dns error: failed to lookup host (os error 11001)".to_string(),
    )));
    assert!(is_dns_resolution_failure(&ProxyError::ForwardFailed(
        "no such host".to_string(),
    )));
    assert!(!is_dns_resolution_failure(&ProxyError::ForwardFailed(
        "TLS handshake failed".to_string(),
    )));
    assert!(!is_dns_resolution_failure(&ProxyError::ResponsePending(
        "connection reset by peer".to_string(),
    )));
}

#[test]
fn reqwest_in_flight_timeout_stays_response_pending() {
    let err = map_reqwest_send_error_class(false, true, false, true, "late result".to_string());

    assert!(matches!(
        err,
        ProxyError::ResponsePending(message) if message.contains("上游响应等待超时")
    ));
}

#[test]
fn reqwest_send_request_disconnect_is_not_treated_as_pre_send_build_failure() {
    let err = map_reqwest_send_error_class(
        false,
        false,
        false,
        true,
        "client_error (SendRequest): connection_closed_before_message_completed".to_string(),
    );

    assert!(matches!(
        err,
        ProxyError::ResponsePending(message)
            if message.contains("connection_closed_before_message_completed")
    ));
}

#[test]
fn official_codex_rejects_stale_proxy_placeholder_with_restart_hint() {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer PROXY_MANAGED"),
    );
    let error = validate_codex_official_authorization(&headers)
        .expect_err("stale placeholder must be rejected");
    assert!(matches!(error, ProxyError::AuthError(message) if message.contains("重启 Codex")));
}

#[test]
fn rewrite_codex_responses_compact_endpoint_to_chat_preserves_query() {
    let (endpoint, passthrough_query) =
        rewrite_codex_responses_endpoint_to_chat("/v1/responses/compact?foo=bar");

    assert_eq!(endpoint, "/chat/completions?foo=bar");
    assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
}

#[test]
fn rewrite_codex_responses_compact_endpoint_to_messages_preserves_query() {
    let (endpoint, passthrough_query) =
        rewrite_codex_responses_endpoint_to_messages("/responses/compact?foo=bar");

    assert_eq!(endpoint, "/v1/messages?foo=bar");
    assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
}

#[test]
fn codex_metadata_summary_detects_local_compaction_from_header() {
    let mut headers = HeaderMap::new();
    headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(
                r#"{"request_kind":"compaction","compaction":{"trigger":"auto","reason":"token_limit","implementation":"responses","phase":"pre_turn"}}"#,
            ),
        );

    let summary = CodexRequestMetadataSummary::from_request(
        &AppType::Codex,
        "/v1/responses",
        &json!({"model":"gpt-5.5"}),
        &headers,
    );

    assert_eq!(summary.request_kind, "compaction");
    assert_eq!(summary.compaction_trigger.as_deref(), Some("auto"));
    assert_eq!(summary.compaction_reason.as_deref(), Some("token_limit"));
    assert_eq!(
        summary.compaction_implementation.as_deref(),
        Some("responses")
    );
    assert_eq!(summary.compaction_phase.as_deref(), Some("pre_turn"));
}

#[test]
fn codex_metadata_summary_marks_compaction_by_endpoint_without_metadata() {
    let summary = CodexRequestMetadataSummary::from_request(
        &AppType::Codex,
        "/v1/responses/compact?conversation=1",
        &json!({"model":"gpt-5.5"}),
        &HeaderMap::new(),
    );

    assert_eq!(summary.request_kind, "compaction");
}

#[test]
fn codex_request_v2_compaction_only_matches_remote_v2_contract() {
    let mut v2_headers = HeaderMap::new();
    v2_headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(
                r#"{"request_kind":"compaction","compaction":{"trigger":"auto","implementation":"responses_compaction_v2","phase":"pre_turn"}}"#,
            ),
        );
    assert!(codex_request_is_v2_compaction(
        &AppType::Codex,
        "/v1/responses",
        &json!({"input":[{"type":"compaction_trigger"}]}),
        &v2_headers,
    ));

    assert!(!codex_request_is_v2_compaction(
        &AppType::Codex,
        "/v1/responses/compact",
        &json!({"model":"gpt-5.5"}),
        &HeaderMap::new(),
    ));

    let mut local_headers = HeaderMap::new();
    local_headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(
                r#"{"request_kind":"compaction","compaction":{"trigger":"auto","implementation":"responses","phase":"pre_turn"}}"#,
            ),
        );
    assert!(!codex_request_is_v2_compaction(
        &AppType::Codex,
        "/v1/responses",
        &json!({"input":[{"type":"compaction_trigger"}]}),
        &local_headers,
    ));

    let mut legacy_v2_headers = HeaderMap::new();
    legacy_v2_headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static(
            r#"{"request_kind":"compaction","compaction":{"trigger":"auto"}}"#,
        ),
    );
    assert!(codex_request_is_v2_compaction(
        &AppType::Codex,
        "/v1/responses",
        &json!({"input":[{"type":"compaction_trigger"}]}),
        &legacy_v2_headers,
    ));
}

#[test]
fn codex_metadata_summary_falls_back_to_body_when_header_is_invalid() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-codex-turn-metadata",
        HeaderValue::from_static("not-json"),
    );
    let summary = CodexRequestMetadataSummary::from_request(
        &AppType::Codex,
        "/v1/responses/compact",
        &json!({
            "client_metadata": {
                "x-codex-turn-metadata": {
                    "request_kind": "compaction",
                    "compaction": {"reason": "model_downshift", "phase": "post_turn"}
                }
            }
        }),
        &headers,
    );

    assert_eq!(summary.request_kind, "compaction");
    assert_eq!(
        summary.compaction_reason.as_deref(),
        Some("model_downshift")
    );
    assert_eq!(summary.compaction_phase.as_deref(), Some("post_turn"));
}

#[test]
fn rewrite_claude_transform_endpoint_uses_copilot_path() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/v1/messages?beta=true&x-id=1",
        "anthropic",
        true,
        &json!({ "model": "claude-sonnet-4-6" }),
    );

    assert_eq!(endpoint, "/chat/completions?x-id=1");
    assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
}

#[test]
fn rewrite_claude_transform_endpoint_uses_copilot_responses_path() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/v1/messages?beta=true&x-id=1",
        "openai_responses",
        true,
        &json!({ "model": "gpt-5.4" }),
    );

    assert_eq!(endpoint, "/v1/responses?x-id=1");
    assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
}

#[test]
fn rewrite_claude_transform_endpoint_maps_gemini_generate_content() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/v1/messages?beta=true&x-id=1",
        "gemini_native",
        false,
        &json!({ "model": "gemini-2.5-pro" }),
    );

    assert_eq!(
        endpoint,
        "/v1beta/models/gemini-2.5-pro:generateContent?x-id=1"
    );
    assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
}

/// Regression: body.model arriving as the resource-name form
/// `models/gemini-2.5-pro` must not produce a doubled
/// `/v1beta/models/models/...` path.
#[test]
fn rewrite_claude_transform_endpoint_strips_gemini_model_resource_prefix() {
    let (endpoint, _) = rewrite_claude_transform_endpoint(
        "/v1/messages",
        "gemini_native",
        false,
        &json!({ "model": "models/gemini-2.5-pro" }),
    );

    assert_eq!(endpoint, "/v1beta/models/gemini-2.5-pro:generateContent");
}

#[test]
fn rewrite_claude_transform_endpoint_maps_gemini_streaming() {
    let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
        "/v1/messages?beta=true",
        "gemini_native",
        false,
        &json!({ "model": "gemini-2.5-flash", "stream": true }),
    );

    assert_eq!(
        endpoint,
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(passthrough_query.as_deref(), Some("alt=sse"));
}

#[test]
fn append_query_to_full_url_preserves_existing_query_string() {
    let url = append_query_to_full_url("https://relay.example/api?foo=bar", Some("x-id=1"));

    assert_eq!(url, "https://relay.example/api?foo=bar&x-id=1");
}

#[test]
fn upstream_protocol_alpha_search_rewrites_only_known_full_responses_urls() {
    assert_eq!(
        rewrite_codex_alpha_search_full_url(
            "https://relay.example/v1/responses?api-version=2026-07",
            Some("client_version=0.144.6"),
        )
        .unwrap(),
        "https://relay.example/v1/alpha/search?api-version=2026-07&client_version=0.144.6"
    );
    assert_eq!(
        rewrite_codex_alpha_search_full_url(
            "https://relay.example/backend-api/codex/responses/compact/",
            None,
        )
        .unwrap(),
        "https://relay.example/backend-api/codex/alpha/search"
    );

    let error = rewrite_codex_alpha_search_full_url(
        "https://relay.example/custom/rpc-endpoint",
        Some("client_version=0.144.6"),
    )
    .expect_err("an opaque full URL must not receive an Alpha Search payload");
    assert!(matches!(
        error,
        ProxyError::ConfigError(message) if message.contains("cannot derive /alpha/search")
    ));
}

#[test]
fn build_gemini_native_url_uses_origin_when_base_ends_with_v1beta() {
    let url = crate::proxy::gemini_url::build_gemini_native_url(
        "https://generativelanguage.googleapis.com/v1beta",
        "/v1beta/models/gemini-2.5-pro:generateContent",
    );

    assert_eq!(
        url,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent"
    );
}

#[test]
fn build_gemini_native_url_uses_origin_when_base_already_contains_models_prefix() {
    let url = crate::proxy::gemini_url::build_gemini_native_url(
        "https://generativelanguage.googleapis.com/v1beta/models",
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
    );

    assert_eq!(
            url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
}

#[test]
fn resolve_gemini_native_url_keeps_opaque_full_url_as_is() {
    let url = crate::proxy::gemini_url::resolve_gemini_native_url(
        "https://relay.example/custom/generate-content",
        "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse",
        true,
    );

    assert_eq!(url, "https://relay.example/custom/generate-content?alt=sse");
}

#[test]
fn force_identity_for_stream_flag_requests() {
    let headers = HeaderMap::new();

    assert!(should_force_identity_encoding(
        "/v1/responses",
        &json!({ "stream": true }),
        &headers
    ));
}

#[test]
fn force_identity_for_gemini_stream_endpoints() {
    let headers = HeaderMap::new();

    assert!(should_force_identity_encoding(
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
        &json!({ "model": "gemini-2.5-pro" }),
        &headers
    ));
}

#[test]
fn streaming_request_detects_gemini_sse_without_body_stream_flag() {
    let headers = HeaderMap::new();

    assert!(is_streaming_request(
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
        &json!({ "model": "gemini-2.5-pro" }),
        &headers
    ));
}

#[test]
fn force_identity_for_sse_accept_header() {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

    assert!(should_force_identity_encoding(
        "/v1/responses",
        &json!({ "model": "gpt-5" }),
        &headers
    ));
}

#[test]
fn non_streaming_requests_allow_automatic_compression() {
    let headers = HeaderMap::new();

    assert!(!should_force_identity_encoding(
        "/v1/responses",
        &json!({ "model": "gpt-5" }),
        &headers
    ));
}

// ==================== Copilot 动态 endpoint 路由相关测试 ====================

/// 验证 is_copilot 检测逻辑：通过 provider_type 判断
#[test]
fn copilot_detection_via_provider_type() {
    use crate::provider::{Provider, ProviderMeta};

    let provider = Provider {
        id: "test".to_string(),
        name: "Test Copilot".to_string(),
        settings_config: serde_json::json!({}),
        website_url: None,
        category: None,
        created_at: None,
        sort_index: None,
        notes: None,
        meta: Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        }),
        icon: None,
        icon_color: None,
        in_failover_queue: false,
    };

    let is_copilot = provider
        .meta
        .as_ref()
        .and_then(|m| m.provider_type.as_deref())
        == Some("github_copilot");

    assert!(is_copilot, "应该通过 provider_type 检测为 Copilot");
}

/// 验证 is_copilot 检测逻辑：通过 base_url 判断
#[test]
fn copilot_detection_via_base_url() {
    let base_url = "https://api.githubcopilot.com";
    let is_copilot = base_url.contains("githubcopilot.com");
    assert!(is_copilot, "应该通过 base_url 检测为 Copilot");

    let non_copilot_url = "https://api.anthropic.com";
    let is_not_copilot = non_copilot_url.contains("githubcopilot.com");
    assert!(!is_not_copilot, "非 Copilot URL 不应被检测为 Copilot");
}

/// 验证企业版 endpoint（不包含 githubcopilot.com）场景下 is_copilot 仍然正确
#[test]
fn copilot_detection_for_enterprise_endpoint() {
    use crate::provider::{Provider, ProviderMeta};

    // 企业版场景：provider_type 是 github_copilot，但 base_url 可能是企业内部域名
    let provider = Provider {
        id: "enterprise".to_string(),
        name: "Enterprise Copilot".to_string(),
        settings_config: serde_json::json!({}),
        website_url: None,
        category: None,
        created_at: None,
        sort_index: None,
        notes: None,
        meta: Some(ProviderMeta {
            provider_type: Some("github_copilot".to_string()),
            ..Default::default()
        }),
        icon: None,
        icon_color: None,
        in_failover_queue: false,
    };

    let enterprise_base_url = "https://copilot-api.corp.example.com";

    // is_copilot 应该通过 provider_type 检测成功，即使 base_url 不包含 githubcopilot.com
    let is_copilot = provider
        .meta
        .as_ref()
        .and_then(|m| m.provider_type.as_deref())
        == Some("github_copilot")
        || enterprise_base_url.contains("githubcopilot.com");

    assert!(
        is_copilot,
        "企业版 Copilot 应该通过 provider_type 被正确检测"
    );
}

/// 验证动态 endpoint 替换条件
#[test]
fn dynamic_endpoint_replacement_conditions() {
    // 条件：is_copilot && !is_full_url
    let test_cases = [
        (true, false, true, "Copilot + 非 full_url 应该替换"),
        (true, true, false, "Copilot + full_url 不应替换"),
        (false, false, false, "非 Copilot 不应替换"),
        (false, true, false, "非 Copilot + full_url 不应替换"),
    ];

    for (is_copilot, is_full_url, should_replace, desc) in test_cases {
        let will_replace = is_copilot && !is_full_url;
        assert_eq!(will_replace, should_replace, "{desc}");
    }
}

// ===== P3: forwarder 层 media 开关回归测试 =====
// 验证 gate 在 forwarder 这一层的"接线"，而非 media_sanitizer 纯函数本身。

fn forwarder_with_rectifier(config: RectifierConfig) -> RequestForwarder {
    let mut fwd = test_forwarder(Duration::from_secs(1), Duration::from_secs(1));
    fwd.rectifier_config = config;
    fwd
}

fn provider_with_settings(settings_config: Value) -> Provider {
    let mut p = test_provider_with_type(Some("anthropic"));
    p.settings_config = settings_config;
    p
}

fn body_with_image(model: &str) -> Value {
    json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "abc" } }
            ]
        }]
    })
}

fn body_with_codex_input_image(model: &str) -> Value {
    json!({
        "model": model,
        "input": [{
            "role": "user",
            "content": [
                { "type": "input_image", "image_url": "data:image/png;base64,abc" }
            ]
        }]
    })
}

#[test]
fn raw_passthrough_prefers_official_route_over_nonofficial_default_route() {
    let provider = provider_with_settings(json!({
        "codexRouting": {
            "enabled": true,
            "defaultRouteId": "deepseek",
            "routes": [
                {
                    "id": "official",
                    "label": "OpenAI Official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "targetProviderId": "codex-official",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                },
                {
                    "id": "deepseek",
                    "label": "DeepSeek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.com",
                        "apiKey": "sk-deepseek"
                    }
                }
            ]
        }
    }));

    let resolved =
        resolve_codex_raw_passthrough_route_provider(&provider, &json!({ "model": "gpt-image-1" }))
            .expect("raw route should resolve");

    assert_eq!(resolved.settings_config["codexResolvedRouteId"], "official");
    assert_eq!(
        resolved.settings_config["codexResolvedRouteMatched"], false,
        "OpenAI 原生 endpoint 的 fallback 不是模型显式命中"
    );
}

#[test]
fn raw_passthrough_empty_body_uses_official_route_not_default_route() {
    let provider = provider_with_settings(json!({
        "codexRouting": {
            "enabled": true,
            "defaultRouteId": "deepseek",
            "routes": [
                {
                    "id": "official",
                    "label": "OpenAI Official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "targetProviderId": "codex-official",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                },
                {
                    "id": "deepseek",
                    "label": "DeepSeek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.com",
                        "apiKey": "sk-deepseek"
                    }
                }
            ]
        }
    }));

    let resolved = resolve_codex_raw_passthrough_route_provider(&provider, &json!({}))
        .expect("empty realtime body should still resolve official");

    assert_eq!(resolved.settings_config["codexResolvedRouteId"], "official");
    assert_eq!(
        resolved.settings_config["codexResolvedRouteMatched"], false,
        "空 body 的 GPT-Live 端点不是模型显式命中"
    );
}

#[test]
fn raw_passthrough_recognizes_v2_auth_policy_for_custom_official_target() {
    let provider = provider_with_settings(json!({
        "codexRouting": {
            "schemaVersion": 2,
            "enabled": true,
            "routes": [{
                "id": "official-custom-id",
                "enabled": true,
                "targetProviderId": "desktop-account-provider",
                "modelSelection": {"mode": "all"},
                "authPolicy": {"source": "native_codex_auth"}
            }]
        }
    }));

    let resolved = resolve_codex_raw_passthrough_route_provider(&provider, &json!({}))
        .expect("v2 native auth route must own raw official endpoints");

    assert_eq!(
        resolved.settings_config["codexResolvedRouteId"],
        "official-custom-id"
    );
}

#[test]
fn raw_passthrough_keeps_explicit_nonofficial_model_match() {
    let provider = provider_with_settings(json!({
        "codexRouting": {
            "enabled": true,
            "defaultRouteId": "official",
            "routes": [
                {
                    "id": "official",
                    "label": "OpenAI Official",
                    "match": { "models": ["gpt-5.5"] },
                    "upstream": {
                        "targetProviderId": "codex-official",
                        "auth": { "source": "managed_codex_oauth" }
                    }
                },
                {
                    "id": "deepseek",
                    "label": "DeepSeek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.com",
                        "apiKey": "sk-deepseek"
                    }
                }
            ]
        }
    }));

    let resolved = resolve_codex_raw_passthrough_route_provider(
        &provider,
        &json!({ "model": "deepseek-v4-flash" }),
    )
    .expect("raw route should resolve");

    assert_eq!(resolved.settings_config["codexResolvedRouteId"], "deepseek");
    assert_eq!(
        resolved.settings_config["codexResolvedRouteMatched"], true,
        "显式匹配第三方模型时不能被 raw official fallback 抢走"
    );
}

#[test]
fn raw_passthrough_unknown_model_does_not_use_nonofficial_default_route() {
    let provider = provider_with_settings(json!({
        "codexRouting": {
            "enabled": true,
            "defaultRouteId": "deepseek",
            "routes": [
                {
                    "id": "deepseek",
                    "label": "DeepSeek",
                    "match": { "models": ["deepseek-v4-flash"] },
                    "upstream": {
                        "baseUrl": "https://api.deepseek.com",
                        "apiKey": "sk-deepseek"
                    }
                }
            ]
        }
    }));

    let resolved =
        resolve_codex_raw_passthrough_route_provider(&provider, &json!({ "model": "gpt-image-1" }));

    assert!(
        resolved.is_none(),
        "raw passthrough 未知 GPT App 原生请求不能退到非 official defaultRouteId"
    );
}

#[test]
fn codex_realtime_live_path_normalizes_local_aliases_and_call_ids() {
    assert_eq!(
        codex_realtime_live_path("/v1/live").as_deref(),
        Some("/v1/live")
    );
    assert_eq!(
        codex_realtime_live_path("/codex/v1/live").as_deref(),
        Some("/v1/live")
    );
    assert_eq!(
        codex_realtime_live_path("/v1/v1/live/rtc_123").as_deref(),
        Some("/v1/live/rtc_123")
    );
    assert_eq!(
        codex_realtime_live_path("/live/rtc_123").as_deref(),
        Some("/v1/live/rtc_123")
    );
    assert_eq!(codex_realtime_live_path("/v1/responses").as_deref(), None);
    assert!(!codex_realtime_live_call_path("/v1/live/rtc_123"));
    assert!(codex_realtime_live_call_path("/codex/v1/live"));
}

#[test]
fn codex_realtime_multipart_parses_sdp_and_session() {
    let boundary = "codex-realtime-call-boundary";
    let body = format!(
        "--{boundary}\r
\
             Content-Disposition: form-data; name=\"sdp\"\r
\
             Content-Type: application/sdp\r
\
             \r
\
             v=offer\r
\
             o=- 1 1 IN IP4 127.0.0.1\r
\
             s=codex\r
\
             \r
\
             --{boundary}\r
\
             Content-Disposition: form-data; name=\"session\"\r
\
             Content-Type: application/json\r
\
             \r
\
             {{\"model\":\"gpt-live-1-codex\",\"delegation\":{{\"type\":\"client\"}}}}\r
\
             --{boundary}--\r
"
    );
    let (sdp, session) = codex_realtime_multipart_payload(
        body.as_bytes(),
        &format!("multipart/form-data; boundary={boundary}"),
    )
    .expect("parse realtime multipart");
    assert!(sdp.starts_with("v=offer"));
    assert_eq!(session["model"], "gpt-live-1-codex");
    assert_eq!(session["delegation"]["type"], "client");
}

#[tokio::test]
async fn codex_realtime_websocket_connects_to_official_backend() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind realtime ws mock");
    let addr = listener.local_addr().expect("realtime ws mock addr");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept realtime ws mock");
        let mut ws = tokio_tungstenite::accept_async(stream)
            .await
            .expect("accept realtime websocket");
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            "hello".into(),
        ))
        .await
        .expect("send realtime ws message");
    });
    let db = Arc::new(Database::memory().expect("memory db"));
    db.save_provider(
        "codex",
        &Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "base_url": format!("ws://{addr}/backend-api/codex"),
                "api_key": "sk-official"
            }),
            None,
        ),
    )
    .expect("save official provider");
    db.save_provider(
        "codex",
        &Provider::with_id(
            "router".to_string(),
            "Codex Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "deepseek",
                    "routes": [
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "enabled": true,
                            "targetProviderId": "codex-official",
                            "match": { "models": ["gpt-5.6-sol"] },
                            "upstream": { "apiFormat": "openai_responses" }
                        },
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "enabled": true,
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.com",
                                "apiKey": "sk-deepseek"
                            }
                        }
                    ]
                }
            }),
            None,
        ),
    )
    .expect("save router provider");
    let mut proxy_config = db
        .get_proxy_config_for_app("codex")
        .await
        .expect("read codex proxy config");
    proxy_config.enabled = true;
    proxy_config.auto_failover_enabled = true;
    db.update_proxy_config_for_app(proxy_config)
        .await
        .expect("enable codex failover queue");
    db.add_to_failover_queue("codex", "router")
        .expect("add router to failover queue");
    let forwarder = RequestForwarder {
        router: Arc::new(ProviderRouter::new(db.clone())),
        status: Arc::new(RwLock::new(ProxyStatus::default())),
        current_providers: Arc::new(RwLock::new(HashMap::new())),
        gemini_shadow: Arc::new(GeminiShadowStore::new()),
        codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
        failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        app_handle: None,
        codex_oauth_test_manager: None,
        current_provider_id_at_start: String::new(),
        session_id: String::new(),
        session_client_provided: false,
        request_health_trace: String::new(),
        codex_effort: None,
        preserve_codex_client_originator: false,
        codex_desktop_reasoning: false,
        rectifier_config: RectifierConfig::default(),
        optimizer_config: OptimizerConfig::default(),
        copilot_optimizer_config: CopilotOptimizerConfig::default(),
        codex_responses_lite_fallbacks: Arc::new(RwLock::new(HashMap::new())),
        non_streaming_timeout: Duration::ZERO,
        streaming_first_byte_timeout: Duration::ZERO,
        streaming_idle_timeout: Duration::ZERO,
        capacity_retry_enabled: true,
        max_attempts: 1,
    };

    let mut stream = forwarder
        .open_codex_realtime_websocket(&AppType::Codex, "/v1/live", &json!({}), &HeaderMap::new())
        .await
        .expect("connect realtime websocket");
    let message = stream
        .0
        .next()
        .await
        .expect("realtime ws message")
        .expect("realtime ws message ok");
    assert_eq!(message.into_text().expect("text message"), "hello");
    server.await.expect("realtime ws mock task");
}

fn body_with_codex_tool_output_image(stringified: bool) -> Value {
    let output = json!({
        "content": [{
            "type": "input_image",
            "image_url": "data:image/png;base64,TOOL_OUTPUT_SENTINEL"
        }]
    });
    json!({
        "model": "any-model",
        "input": [{
            "type": "function_call_output",
            "call_id": "call_1",
            "output": if stringified {
                Value::String(output.to_string())
            } else {
                output
            }
        }]
    })
}

fn body_with_stringified_chat_tool_image() -> Value {
    let content = json!({
        "content": [{
            "type": "image",
            "mimeType": "image/png",
            "data": "CHAT_TOOL_SENTINEL"
        }]
    })
    .to_string();
    json!({
        "model": "any-model",
        "messages": [{
            "role": "tool",
            "tool_call_id": "call_1",
            "content": content
        }]
    })
}

fn body_with_gemini_image() -> Value {
    json!({
        "contents": [{
            "role": "user",
            "parts": [{
                "inlineData": {
                    "mimeType": "image/png",
                    "data": "GEMINI_SENTINEL"
                }
            }]
        }]
    })
}

fn image_unsupported_error() -> ProxyError {
    ProxyError::UpstreamError {
        status: 400,
        body: Some(
            r#"{"error":{"message":"This model does not support image input"}}"#.to_string(),
        ),
    }
}

fn minimax_sensitive_image_error() -> ProxyError {
    ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"base_resp":{"status_code":1026,"status_msg":"input new_sensitive, messages[61]'s content[0] image is sensitive, please check your input"}}"#
                    .to_string(),
            ),
        }
}
#[test]
fn prevention_replaces_when_all_switches_on_and_model_in_heuristic_list() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let provider = provider_with_settings(json!({}));
    let mut body = body_with_image("deepseek-v4-pro");

    let replaced = fwd.apply_media_prevention(&mut body, &provider);

    assert_eq!(replaced, 1, "默认全开 + 名单内模型应预替换");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
}

#[test]
fn prevention_skipped_when_media_fallback_off() {
    // 关闭 request_media_fallback：即使名单命中也不预替换。
    let fwd = forwarder_with_rectifier(RectifierConfig {
        request_media_fallback: false,
        ..RectifierConfig::default()
    });
    let provider = provider_with_settings(json!({}));
    let mut body = body_with_image("deepseek-v4-pro");

    let replaced = fwd.apply_media_prevention(&mut body, &provider);

    assert_eq!(replaced, 0);
    assert_eq!(body["messages"][0]["content"][0]["type"], "image");
}

#[test]
fn prevention_skipped_when_master_switch_off() {
    let fwd = forwarder_with_rectifier(RectifierConfig {
        enabled: false,
        ..RectifierConfig::default()
    });
    let provider = provider_with_settings(json!({}));
    let mut body = body_with_image("deepseek-v4-pro");

    assert_eq!(fwd.apply_media_prevention(&mut body, &provider), 0);
    assert_eq!(body["messages"][0]["content"][0]["type"], "image");
}

#[test]
fn prevention_heuristic_off_skips_list_but_keeps_explicit_text_only() {
    // 关闭 request_media_heuristic：名单预测失效，但显式声明 text-only 仍预替换。
    let fwd = forwarder_with_rectifier(RectifierConfig {
        request_media_heuristic: false,
        ..RectifierConfig::default()
    });

    // (a) 名单内模型、无显式声明 → 不再预替换
    let bare_provider = provider_with_settings(json!({}));
    let mut list_body = body_with_image("deepseek-v4-pro");
    assert_eq!(
        fwd.apply_media_prevention(&mut list_body, &bare_provider),
        0,
        "heuristic 关闭后名单模型不应被预替换"
    );
    assert_eq!(list_body["messages"][0]["content"][0]["type"], "image");

    // (b) 显式声明 text-only → 仍预替换（声明驱动，不受 heuristic 开关影响）
    let declared_provider = provider_with_settings(json!({
        "models": [ { "id": "some-text-model", "input": ["text"] } ]
    }));
    let mut declared_body = body_with_image("some-text-model");
    assert_eq!(
        fwd.apply_media_prevention(&mut declared_body, &declared_provider),
        1,
        "显式 text-only 即使关闭 heuristic 也应预替换"
    );
    assert_eq!(declared_body["messages"][0]["content"][0]["type"], "text");
}

#[test]
fn reactive_triggers_when_all_switches_on() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let body = body_with_image("any-model");
    assert!(fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
}

#[test]
fn reactive_triggers_for_codex_image_url_deserialize_errors() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let body = body_with_codex_input_image("deepseek-v4-flash");
    let error = ProxyError::UpstreamError {
            status: 400,
            body: Some(
                r#"{"error":{"message":"Failed to deserialize the JSON body into the target type: messages[11]: unknown variant image_url, expected text"}}"#
                    .to_string(),
            ),
        };

    assert!(fwd.media_retry_should_trigger("Codex", false, &body, &error));
}

#[test]
fn reactive_triggers_for_codex_sensitive_image_errors() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let body = body_with_codex_input_image("MiniMax-M3");

    assert!(fwd.media_retry_should_trigger(
        "Codex",
        false,
        &body,
        &minimax_sensitive_image_error()
    ));
}

#[test]
fn reactive_triggers_for_structured_and_stringified_codex_tool_images() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());

    for stringified in [false, true] {
        let body = body_with_codex_tool_output_image(stringified);
        assert!(
            fwd.media_retry_should_trigger("Codex", false, &body, &image_unsupported_error()),
            "tool-output image should trigger retry (stringified={stringified})"
        );
    }
}

#[test]
fn reactive_triggers_for_chat_tool_and_gemini_images() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());

    assert!(fwd.media_retry_should_trigger(
        "Claude",
        false,
        &body_with_stringified_chat_tool_image(),
        &image_unsupported_error()
    ));
    assert!(fwd.media_retry_should_trigger(
        "Claude",
        false,
        &body_with_gemini_image(),
        &image_unsupported_error()
    ));
}

#[test]
fn reactive_sensitive_image_error_still_requires_image_body() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let body = json!({
        "model": "MiniMax-M3",
        "input": [{
            "role": "user",
            "content": [{ "type": "input_text", "text": "hello" }]
        }]
    });

    assert!(!fwd.media_retry_should_trigger(
        "Codex",
        false,
        &body,
        &minimax_sensitive_image_error()
    ));
}

#[test]
fn reactive_does_not_treat_context_limit_as_image_rejection() {
    let fwd = forwarder_with_rectifier(RectifierConfig::default());
    let body = body_with_codex_tool_output_image(false);
    let context_error = ProxyError::UpstreamError {
        status: 400,
        body: Some(r#"{"error":{"message":"maximum context length exceeded"}}"#.to_string()),
    };

    assert!(!fwd.media_retry_should_trigger("Codex", false, &body, &context_error));
}

#[test]
fn reactive_skipped_when_media_fallback_off() {
    // 关闭 request_media_fallback：上游报图片错误也不触发兜底重试。
    let fwd = forwarder_with_rectifier(RectifierConfig {
        request_media_fallback: false,
        ..RectifierConfig::default()
    });
    let body = body_with_image("any-model");
    assert!(!fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
}

#[test]
fn reactive_skipped_when_master_switch_off() {
    let fwd = forwarder_with_rectifier(RectifierConfig {
        enabled: false,
        ..RectifierConfig::default()
    });
    let body = body_with_image("any-model");
    assert!(!fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
}

#[test]
fn reactive_unaffected_by_heuristic_switch() {
    // 关闭 request_media_heuristic 不影响反应式兜底——它是上游实测错误后的恢复，不是预测。
    let fwd = forwarder_with_rectifier(RectifierConfig {
        request_media_heuristic: false,
        ..RectifierConfig::default()
    });
    let body = body_with_image("any-model");
    assert!(fwd.media_retry_should_trigger("Claude", false, &body, &image_unsupported_error()));
}

#[tokio::test]
async fn upstream_transport_retry_recovers_after_connect_failure() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_upstream_request_with_transport_retry("test", true, || {
        let attempts = attempts_for_send.clone();
        async move {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Err(ProxyError::ForwardFailed(
                    "上游连接失败: error_sending_request".to_string(),
                ))
            } else {
                Ok(ProxyResponse::buffered(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    Bytes::new(),
                ))
            }
        }
    })
    .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test]
async fn upstream_transport_retry_never_replays_consumed_hyper_fallback_post() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri: http::Uri = format!("http://{}/fixture", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let payload = b"{\"model\":\"fixture-model\",\"input\":\"test-only\"}";
    // Consume the entire POST, then close without response headers. A
    // retry cannot know whether this operation already ran upstream.
    let server = tokio::spawn(capture_single_http_request_with_response(
        listener,
        Bytes::new(),
    ));
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        send_upstream_request_with_transport_retry("test", true, || {
            let uri = uri.clone();
            let attempts = attempts_for_send.clone();
            async move {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                    // A second call is already the regression. Finish it
                    // locally so the failing test never leaves a server.
                    return Ok(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        Bytes::new(),
                    ));
                }
                crate::proxy::hyper_client::send_request(
                    uri,
                    "loopback-fixture",
                    http::Method::POST,
                    http::HeaderMap::new(),
                    // No original-case extension selects hyper-util.
                    http::Extensions::new(),
                    Bytes::from_static(payload),
                    Duration::from_secs(5),
                    None,
                )
                .await
            }
        }),
    )
    .await
    .expect("bounded fixture send");
    let (_, consumed) = server.await.expect("fixture server completed");
    assert_eq!(consumed, payload);
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a consumed POST with an unknown outcome must not be submitted again"
    );
    assert!(matches!(result, Err(ProxyError::ResponsePending(_))));
}

#[tokio::test(start_paused = true)]
async fn json_admission_timeout_releases_half_open_probe() {
    let (forwarder, provider, _gate) = half_open_admission_timeout_fixture().await;
    let fallback = Provider::with_id(
        "admission-fallback".to_string(),
        "Admission fallback".to_string(),
        json!({"base_url":"https://fallback.example.test"}),
        None,
    );
    let error = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/v1/chat/completions",
            json!({"model":"fixture-model","messages":[]}),
            HeaderMap::new(),
            Extensions::new(),
            vec![provider.clone(), fallback],
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("admission queue must time out"),
    };
    assert!(matches!(
        error.error,
        ProxyError::AdmissionQueueTimeout { .. }
    ));
    let probe = forwarder
        .router
        .allow_provider_request(&provider.id, "codex")
        .await;
    assert!(probe.allowed && probe.used_half_open_permit);
}

#[tokio::test(start_paused = true)]
async fn raw_admission_timeout_releases_half_open_probe() {
    let (forwarder, provider, _gate) = half_open_admission_timeout_fixture().await;
    let fallback = Provider::with_id(
        "admission-fallback".to_string(),
        "Admission fallback".to_string(),
        json!({"base_url":"https://fallback.example.test"}),
        None,
    );
    let error = match forwarder
        .forward_raw_with_retry(
            &AppType::Codex,
            http::Method::POST,
            "/v1/fixture",
            json!({"model":"fixture-model"}),
            Bytes::from_static(b"raw fixture body"),
            HeaderMap::new(),
            Extensions::new(),
            vec![provider.clone(), fallback],
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("admission queue must time out"),
    };
    assert!(matches!(
        error.error,
        ProxyError::AdmissionQueueTimeout { .. }
    ));
    let probe = forwarder
        .router
        .allow_provider_request(&provider.id, "codex")
        .await;
    assert!(probe.allowed && probe.used_half_open_permit);
}

async fn cooldown_fixture_send(
    admission: Arc<CodexAdmissionRetryHandle>,
    status: StatusCode,
    retry_after: Option<&'static str>,
    sends: &std::cell::Cell<usize>,
) -> Result<ProxyResponse, ProxyError> {
    send_upstream_request_with_transport_retry_admission("test", false, Some(admission), || {
        sends.set(sends.get() + 1);
        std::future::ready(Ok::<ProxyResponse, ProxyError>(
            retry_policy_fixture_response(status, retry_after, b"{}"),
        ))
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn codex_shared_cooldown_crosses_sessions_and_routes_without_blocking_other_providers() {
    let mut first = test_forwarder(Duration::ZERO, Duration::ZERO);
    first.session_id = "cooldown-session-a".to_string();
    let mut second = test_forwarder(Duration::ZERO, Duration::ZERO);
    second.session_id = "cooldown-session-b".to_string();
    second.router = first.router.clone();
    assert_ne!(first.session_id, second.session_id);
    let mut target = admission_test_provider();
    target
        .meta
        .as_mut()
        .unwrap()
        .codex_traffic_policy
        .as_mut()
        .unwrap()
        .admission_enabled = Some(false);
    let mut route = target.clone();
    route.id = "router::different-model-route".to_string();
    route.settings_config["codexResolvedTargetProviderId"] = json!(target.id);
    let first_handle = CodexAdmissionRetryHandle::new(first.router.clone(), &target, "codex", None);
    let sends = std::cell::Cell::new(0);
    let started = tokio::time::Instant::now();
    let response = cooldown_fixture_send(
        first_handle.clone(),
        StatusCode::TOO_MANY_REQUESTS,
        Some("17"),
        &sends,
    )
    .await
    .unwrap();
    assert_eq!(response.headers()[http::header::RETRY_AFTER], "17");
    let second_handle =
        CodexAdmissionRetryHandle::new(second.router.clone(), &route, "codex", None);
    let sibling_sends = std::cell::Cell::new(0);
    let sibling = cooldown_fixture_send(second_handle, StatusCode::OK, None, &sibling_sends);
    tokio::pin!(sibling);
    assert!(futures::poll!(sibling.as_mut()).is_pending());
    assert_eq!(sibling_sends.get(), 0);

    let mut independent = target.clone();
    independent.id = "unrelated-provider-same-model".to_string();
    let independent_sends = std::cell::Cell::new(0);
    let independent_response = cooldown_fixture_send(
        CodexAdmissionRetryHandle::new(second.router.clone(), &independent, "codex", None),
        StatusCode::OK,
        None,
        &independent_sends,
    )
    .await
    .unwrap();
    assert_eq!(independent_response.status(), StatusCode::OK);
    assert_eq!(independent_sends.get(), 1);

    tokio::time::advance(Duration::from_secs(5)).await;
    let cooldown = first_handle.cooldown().unwrap().unwrap();
    // A second upstream 429 extends the deadline while another session sleeps.
    for hint in ["30", "1"] {
        observe_codex_provider_cooldown(
            Some(&cooldown),
            &retry_policy_fixture_response(StatusCode::TOO_MANY_REQUESTS, Some(hint), b"{}"),
        );
    }
    tokio::time::advance(Duration::from_secs(12)).await;
    assert!(futures::poll!(sibling.as_mut()).is_pending());
    assert_eq!(
        sibling_sends.get(),
        0,
        "the original deadline cannot bypass an extension"
    );
    tokio::time::advance(Duration::from_secs(18)).await;
    assert_eq!(sibling.await.unwrap().status(), StatusCode::OK);
    assert!(
        (Duration::from_secs(35)..=Duration::from_millis(35_001)).contains(&started.elapsed()),
        "the send must resume at the extended deadline, allowing timer rounding"
    );
    assert_eq!(sibling_sends.get(), 1);
    assert_eq!(
        sends.get(),
        1,
        "cooldown waits do not synthesize upstream sends"
    );
}

#[tokio::test(start_paused = true)]
async fn codex_shared_cooldown_requires_a_valid_retry_after_on_http_429() {
    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let sends = std::cell::Cell::new(0);
    let started = tokio::time::Instant::now();
    for (status, hint) in [
        (StatusCode::TOO_MANY_REQUESTS, None),
        (StatusCode::TOO_MANY_REQUESTS, Some("not a delay")),
        (StatusCode::SERVICE_UNAVAILABLE, Some("60")),
        (StatusCode::OK, None),
    ] {
        let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
        assert_eq!(
            cooldown_fixture_send(admission, status, hint, &sends)
                .await
                .unwrap()
                .status(),
            status
        );
    }
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(sends.get(), 4);
}

#[tokio::test(start_paused = true)]
async fn codex_shared_cooldown_releases_permits_and_rechecks_after_queue_admission() {
    for already_admitted in [false, true] {
        let provider = admission_test_provider();
        let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
        let mut held = router
            .acquire_codex_route_admission(&provider, "codex")
            .await
            .unwrap();
        let admission = CodexAdmissionRetryHandle::new(
            router.clone(),
            &provider,
            "codex",
            if already_admitted { held.take() } else { None },
        );
        let cooldown = router.codex_provider_cooldown(&provider).unwrap();
        if already_admitted {
            cooldown.extend(Duration::from_secs(10));
        }
        let sends = std::cell::Cell::new(0);
        let send = cooldown_fixture_send(admission, StatusCode::OK, None, &sends);
        tokio::pin!(send);
        assert!(futures::poll!(send.as_mut()).is_pending());
        if !already_admitted {
            // The queued sibling did not see this deadline before admission.
            cooldown.extend(Duration::from_secs(10));
            drop(held.take());
            assert!(futures::poll!(send.as_mut()).is_pending());
        }
        let competitor = router
            .acquire_codex_route_admission(&provider, "codex")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sends.get(),
            0,
            "a sleeping request must return admission capacity"
        );
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(
            futures::poll!(send.as_mut()).is_pending(),
            "dispatch must reacquire admission"
        );
        drop(competitor);
        assert_eq!(send.await.unwrap().status(), StatusCode::OK);
        assert_eq!(sends.get(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn codex_stream_reconnect_releases_admission_during_capacity_backoff() {
    use crate::proxy::providers::streaming_retry::{
        create_resilient_responses_sse_frames, StreamReconnector,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    admission.reacquire_before_send().await.unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let send_attempts = attempts.clone();
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    let reconnector = StreamReconnector::new_with_retry_attempt(
        Box::new(move |_| {
            send_attempts.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ProxyResponse::buffered(
                StatusCode::OK,
                headers.clone(),
                Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"),
            ))))
        }),
        Duration::from_secs(10),
    )
    .with_capacity_retry(true)
    .with_codex_admission(Some(admission.clone()));
    let failure = Bytes::from([
        b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture\"}}\n\n".as_slice(),
        b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_is_overloaded\",\"type\":\"server_is_overloaded\",\"message\":\"Servers are currently overloaded\"}}}\n\n".as_slice(),
    ].concat());
    let mut stream = Box::pin(create_resilient_responses_sse_frames(
        Box::pin(futures::stream::iter([Ok(failure)])),
        Some(200),
        Some(reconnector),
        None,
        true,
        false,
    ));
    let _created = stream.next().await.unwrap().unwrap();
    let heartbeat = stream.next().await.unwrap().unwrap();
    assert!(heartbeat.bytes.starts_with(b":"));
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    let sibling = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .expect("backing-off stream must free its slot");
    drop(sibling);
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    drop(stream);
}

#[tokio::test(start_paused = true)]
async fn codex_gateway_concurrency_limit_downgrades_shared_budget_and_enters_cooldown_without_replay(
) {
    use crate::proxy::providers::streaming_retry::{
        create_resilient_responses_sse_frames, StreamReconnector,
    };
    use futures::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let mut provider = admission_test_provider();
    let policy = provider
        .meta
        .as_mut()
        .unwrap()
        .codex_traffic_policy
        .as_mut()
        .unwrap();
    policy.max_in_flight = Some(2);
    policy.max_queue_wait_ms = Some(50);

    let warmup = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    drop(warmup);
    router.record_codex_route_success(&provider).await;
    tokio::time::advance(Duration::from_secs(120)).await;
    for _ in 1..6 {
        router.record_codex_route_success(&provider).await;
    }
    let first_slot = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    let second_slot = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    drop(first_slot);
    drop(second_slot);

    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    admission.reacquire_before_send().await.unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let send_attempts = attempts.clone();
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    let reconnector = StreamReconnector::new_with_retry_attempt(
        Box::new(move |_| {
            send_attempts.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ProxyResponse::buffered(
                StatusCode::OK,
                headers.clone(),
                Bytes::from_static(
                    b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                ),
            ))))
        }),
        Duration::from_secs(10),
    )
    .with_capacity_retry(true)
    .with_codex_admission(Some(admission.clone()));
    let failure = Bytes::from(
        [
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture\"}}\n\n".as_slice(),
            b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"gateway_concurrency_limit\",\"message\":\"Concurrency limit exceeded for account, please retry later\"}}}\n\n".as_slice(),
        ]
        .concat(),
    );
    let mut stream = Box::pin(create_resilient_responses_sse_frames(
        Box::pin(futures::stream::iter([Ok(failure)])),
        Some(200),
        Some(reconnector),
        None,
        true,
        false,
    ));
    let mut output = Vec::new();
    while let Some(frame) = stream.next().await {
        output.extend_from_slice(&frame.unwrap().bytes);
    }
    assert!(String::from_utf8_lossy(&output).contains("gateway_concurrency_limit"));
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    assert_eq!(
        router
            .codex_provider_cooldown(&provider)
            .unwrap()
            .remaining(),
        Duration::from_secs(15)
    );

    let held = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    let blocked = router.acquire_codex_route_admission(&provider, "codex");
    tokio::pin!(blocked);
    assert!(futures::poll!(blocked.as_mut()).is_pending());
    tokio::time::advance(Duration::from_millis(51)).await;
    assert!(blocked.await.is_err(), "budget must downgrade back to one");
    drop(held);
    drop(admission);
}

#[tokio::test(start_paused = true)]
async fn completed_codex_streams_probe_adaptive_budget_after_sustained_window() {
    use crate::proxy::providers::streaming_retry::{
        create_resilient_responses_sse_frames, StreamReconnector,
    };
    use futures::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let mut provider = admission_test_provider();
    let policy = provider
        .meta
        .as_mut()
        .unwrap()
        .codex_traffic_policy
        .as_mut()
        .unwrap();
    policy.max_in_flight = Some(2);
    policy.max_queue_wait_ms = Some(50);
    const COMPLETED: &[u8] = b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"fixture\",\"model\":\"gpt-test\"}}\n\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";

    for index in 0..6 {
        let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
        admission.reacquire_before_send().await.unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let send_attempts = attempts.clone();
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                send_attempts.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Err(ProxyError::ForwardFailed(
                    "unexpected reconnect".to_string(),
                ))))
            }),
            Duration::ZERO,
        )
        .with_capacity_retry(true)
        .with_codex_admission(Some(admission.clone()));
        let mut stream = Box::pin(create_resilient_responses_sse_frames(
            Box::pin(futures::stream::iter([Ok(Bytes::from_static(COMPLETED))])),
            Some(200),
            Some(reconnector),
            None,
            true,
            false,
        ));
        while stream.next().await.is_some() {}
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        drop(stream);
        drop(admission);
        if index == 0 {
            tokio::time::advance(Duration::from_secs(120)).await;
        }
    }

    let first = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    let second = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    drop(first);
    drop(second);
}

#[tokio::test(start_paused = true)]
async fn http_gateway_concurrency_limit_does_not_replay_and_extends_cooldown() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    let mut policy = safe_test_codex_traffic_policy();
    policy.rate_limit_max_retries = 5;
    let mut headers = HeaderMap::new();
    let attempts = Arc::new(AtomicUsize::new(0));
    let send_attempts = attempts.clone();
    let response = send_codex_request_with_credential_retry_admission(
        "test",
        policy,
        || CodexCapacityRetryPolicy {
            enabled: true,
            unlimited: false,
            max_wait: Duration::ZERO,
        },
        &mut headers,
        None,
        Some(admission),
        |_| {
            send_attempts.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(retry_policy_fixture_response(
                StatusCode::TOO_MANY_REQUESTS,
                Some("300"),
                br#"{"error":{"code":"gateway_concurrency_limit","message":"Concurrency limit exceeded for account, please retry later"}}"#,
            )))
        },
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        router
            .codex_provider_cooldown(&provider)
            .unwrap()
            .remaining(),
        Duration::from_secs(15)
    );
}

#[tokio::test(start_paused = true)]
async fn hosted_tool_dns_failure_delays_dispatch_and_prevents_turn_replay() {
    use crate::proxy::providers::hosted_tools::web_search::HostedWebSearchConfig;

    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    admission.reacquire_before_send().await.unwrap();
    let cooldown = router.codex_provider_cooldown(&provider).unwrap();
    cooldown.extend(Duration::from_secs(3));
    let sends = std::cell::Cell::new(0);
    let initial = retry_policy_fixture_response(
        StatusCode::OK,
        None,
        br#"{"choices":[{"message":{"role":"assistant","tool_calls":[{"id":"call_test","type":"function","function":{"name":"web_search","arguments":"{}"}}]}}]}"#,
    );
    let mut request = json!({"messages":[]});
    let config = HostedToolLoopConfig {
        web_search: Some(HostedWebSearchConfig::default()),
        image_generation: None,
    };
    let client = Err("offline fixture".to_string());
    let turn = run_hosted_tool_chat_loop(
        initial,
        &mut request,
        &config,
        &client,
        |_| {
            send_with_codex_provider_cooldown(Some(&cooldown), Some(&admission), || {
                sends.set(sends.get() + 1);
                std::future::ready(Err(ProxyError::ForwardFailed("dns error".into())))
            })
        },
        None,
        false,
        None,
        "fixture",
        "model",
        "provider",
        false,
    );
    tokio::pin!(turn);
    assert!(futures::poll!(turn.as_mut()).is_pending());
    assert_eq!(sends.get(), 0);
    assert_eq!(router.codex_admission_snapshot().await.active, 0);
    tokio::time::advance(Duration::from_secs(3)).await;
    let error = turn.await.err().expect("continuation failed");
    assert!(is_terminal_outcome_forward_error(&error));
    assert_eq!(sends.get(), 1);
    assert_eq!(cooldown.remaining(), Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn codex_late_send_cooldown_observes_429_with_retained_admission() {
    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let retained_permit = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .unwrap()
        .unwrap();
    let cooldown = router.codex_provider_cooldown(&provider).unwrap();
    cooldown.extend(Duration::from_secs(10));
    let sends = std::cell::Cell::new(0);
    let reconnect = send_with_codex_provider_cooldown(Some(&cooldown), None, || {
        sends.set(sends.get() + 1);
        std::future::ready(Ok::<_, ProxyError>(retry_policy_fixture_response(
            StatusCode::TOO_MANY_REQUESTS,
            Some("20"),
            b"{}",
        )))
    });
    tokio::pin!(reconnect);
    assert!(futures::poll!(reconnect.as_mut()).is_pending());
    assert_eq!(sends.get(), 0);
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(
        reconnect.await.unwrap().headers()[http::header::RETRY_AFTER],
        "20"
    );
    assert_eq!(
        sends.get(),
        1,
        "retained admission cannot deadlock reconnect"
    );
    let sibling_sends = std::cell::Cell::new(0);
    let sibling = cooldown_fixture_send(
        CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None),
        StatusCode::OK,
        None,
        &sibling_sends,
    );
    tokio::pin!(sibling);
    assert!(futures::poll!(sibling.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(19)).await;
    assert!(futures::poll!(sibling.as_mut()).is_pending());
    assert_eq!(sibling_sends.get(), 0);
    drop(retained_permit);
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(sibling.await.unwrap().status(), StatusCode::OK);
    assert_eq!(sibling_sends.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn codex_shared_cooldown_overflow_hints_never_replay_early_and_waits_cancel() {
    for hint in ["18446744073709551615", "184467440737095516160000000000000"] {
        let provider = admission_test_provider();
        let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
        let cooldown = router.codex_provider_cooldown(&provider).unwrap();
        observe_codex_provider_cooldown(
            Some(&cooldown),
            &retry_policy_fixture_response(StatusCode::TOO_MANY_REQUESTS, Some(hint), b"{}"),
        );
        let sends = std::cell::Cell::new(0);
        {
            let send = cooldown_fixture_send(
                CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None),
                StatusCode::OK,
                None,
                &sends,
            );
            tokio::pin!(send);
            assert!(futures::poll!(send.as_mut()).is_pending());
            tokio::time::advance(Duration::from_secs(7200)).await;
            assert!(futures::poll!(send.as_mut()).is_pending());
            assert_eq!(sends.get(), 0);
        }
        assert!(
            router
                .acquire_codex_route_admission(&provider, "codex")
                .await
                .unwrap()
                .is_some(),
            "cancelling a cooldown wait leaves no admission permit held"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn raw_transport_retry_reacquires_admission_before_resending() {
    let provider = admission_test_provider();
    let router = std::sync::Arc::new(ProviderRouter::new(Arc::new(
        Database::memory().expect("memory db"),
    )));
    let permit = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .expect("initial admission")
        .expect("admission permit");
    let admission =
        CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", Some(permit));
    let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let competing_router = router.clone();
    let competing_provider = provider.clone();
    let competitor = tokio::spawn(async move {
        let permit = competing_router
            .acquire_codex_route_admission(&competing_provider, "codex")
            .await
            .expect("competing admission")
            .expect("competing permit");
        let _ = acquired_tx.send(());
        let _ = release_rx.await;
        drop(permit);
    });
    tokio::task::yield_now().await;

    let mut sends = 0usize;
    let retry = tokio::spawn(async move {
        let result = send_upstream_request_with_transport_retry_admission(
            "test",
            true,
            Some(admission),
            || {
                sends += 1;
                std::future::ready(if sends == 1 {
                    Err(ProxyError::ForwardFailed("retry fixture".to_string()))
                } else {
                    Ok(ProxyResponse::buffered(
                        StatusCode::OK,
                        HeaderMap::new(),
                        Bytes::new(),
                    ))
                })
            },
        )
        .await;
        (result, sends)
    });
    acquired_rx
        .await
        .expect("competitor acquired released permit");
    let (result, sends) = retry.await.expect("retry completed");
    assert!(matches!(
        result,
        Err(ProxyError::AdmissionQueueTimeout { .. })
    ));
    assert_eq!(sends, 1, "retry must reacquire before another send");
    let _ = release_tx.send(());
    competitor.await.expect("competitor released permit");
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_reacquires_admission_before_resending() {
    let provider = admission_test_provider();
    let router = std::sync::Arc::new(ProviderRouter::new(Arc::new(
        Database::memory().expect("memory db"),
    )));
    let permit = router
        .acquire_codex_route_admission(&provider, "codex")
        .await
        .expect("initial admission")
        .expect("admission permit");
    let admission =
        CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", Some(permit));
    let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let competing_router = router.clone();
    let competing_provider = provider.clone();
    let competitor = tokio::spawn(async move {
        let permit = competing_router
            .acquire_codex_route_admission(&competing_provider, "codex")
            .await
            .expect("competing admission")
            .expect("competing permit");
        let _ = acquired_tx.send(());
        let _ = release_rx.await;
        drop(permit);
    });
    tokio::task::yield_now().await;

    let mut policy = safe_test_codex_traffic_policy();
    policy.rate_limit_max_retries = 1;
    let mut headers = HeaderMap::new();
    let mut sends = 0usize;
    let retry = tokio::spawn(async move {
        let result = send_codex_request_with_credential_retry_admission(
            "test",
            policy,
            || CodexCapacityRetryPolicy {
                enabled: true,
                unlimited: false,
                max_wait: Duration::ZERO,
            },
            &mut headers,
            None,
            Some(admission),
            |_| {
                sends += 1;
                std::future::ready(Ok(if sends == 1 {
                    retry_policy_fixture_response(
                        StatusCode::TOO_MANY_REQUESTS,
                        None,
                        br#"{"error":{"type":"rate_limit_exceeded","message":"slow down"}}"#,
                    )
                } else {
                    retry_policy_fixture_response(StatusCode::OK, None, b"{}")
                }))
            },
        )
        .await;
        (result, sends)
    });
    acquired_rx
        .await
        .expect("competitor acquired released permit");
    let (result, sends) = retry.await.expect("retry completed");
    assert!(matches!(
        result,
        Err(ProxyError::AdmissionQueueTimeout { .. })
    ));
    assert_eq!(sends, 1, "retry must reacquire before another send");
    let _ = release_tx.send(());
    competitor.await.expect("competitor released permit");
}

#[tokio::test(start_paused = true)]
async fn upstream_transport_retry_records_dns_on_disabled_and_exhausted_sends() {
    for retry_enabled in [false, true] {
        let provider = admission_test_provider();
        let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
        let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
        let mut sends = 0;
        let attempts = if retry_enabled {
            UPSTREAM_TRANSPORT_RETRY_LIMIT + 1
        } else {
            1
        };
        let result = send_upstream_request_with_transport_retry_admission(
            "test",
            retry_enabled,
            Some(admission),
            || {
                sends += 1;
                let detail = if sends == attempts {
                    "DNS error (os error 11001)"
                } else {
                    "connection refused"
                };
                std::future::ready(Err(ProxyError::ForwardFailed(detail.into())))
            },
        )
        .await;
        assert!(matches!(result, Err(ProxyError::ForwardFailed(_))));
        assert_eq!(sends, attempts);
        let cooldown = router.codex_provider_cooldown(&provider).unwrap();
        assert_eq!(cooldown.remaining(), Duration::from_secs(2));
        let sibling_sends = std::cell::Cell::new(0);
        let sibling = cooldown_fixture_send(
            CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None),
            StatusCode::OK,
            None,
            &sibling_sends,
        );
        tokio::pin!(sibling);
        assert!(futures::poll!(sibling.as_mut()).is_pending());
        assert_eq!(router.codex_admission_snapshot().await.active, 0);
        tokio::time::advance(Duration::from_millis(1999)).await;
        assert!(futures::poll!(sibling.as_mut()).is_pending());
        assert_eq!(sibling_sends.get(), 0);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(sibling.await.unwrap().status(), StatusCode::OK);
        assert_eq!(sibling_sends.get(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn upstream_transport_retry_pending_dns_text_never_cools_or_replays() {
    let provider = admission_test_provider();
    let router = Arc::new(ProviderRouter::new(Arc::new(Database::memory().unwrap())));
    let admission = CodexAdmissionRetryHandle::new(router.clone(), &provider, "codex", None);
    let mut sends = 0;
    let result =
        send_upstream_request_with_transport_retry_admission("test", true, Some(admission), || {
            sends += 1;
            std::future::ready(Err(ProxyError::ResponsePending("dns error".into())))
        })
        .await;
    assert!(matches!(result, Err(ProxyError::ResponsePending(_))));
    assert_eq!(sends, 1);
    assert_eq!(router.codex_admission_snapshot().await.cooling_routes, 0);
}

#[tokio::test(start_paused = true)]
async fn upstream_transport_retry_never_replays_response_pending() {
    let _metrics = retries::TestRetries::new(true);
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_upstream_request_with_transport_retry("test", true, || {
        let attempts = attempts_for_send.clone();
        async move {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Err(ProxyError::ResponsePending(
                    "SendRequest: connection closed before message completed".to_string(),
                ))
            } else {
                Ok(ProxyResponse::buffered(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    Bytes::new(),
                ))
            }
        }
    })
    .await;

    assert!(matches!(result, Err(ProxyError::ResponsePending(_))));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        retries::snapshot(),
        retries::RequestRetrySnapshot::default()
    );
}

#[tokio::test]
async fn upstream_transport_retry_disabled_sends_once() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let result = send_upstream_request_with_transport_retry("test", false, || {
        let attempts = attempts_for_send.clone();
        async move {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ProxyError::ForwardFailed(
                "disabled transport retry".to_string(),
            ))
        }
    })
    .await;
    assert!(matches!(result, Err(ProxyError::ForwardFailed(_))));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn upstream_transport_retry_stops_after_bounded_attempts() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_upstream_request_with_transport_retry("test", true, || {
        let attempts = attempts_for_send.clone();
        async move {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ProxyError::ForwardFailed(
                "上游请求构造失败: error_sending_request".to_string(),
            ))
        }
    })
    .await;

    assert!(matches!(result, Err(ProxyError::ForwardFailed(_))));
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        UPSTREAM_TRANSPORT_RETRY_LIMIT + 1
    );
}

#[tokio::test(start_paused = true)]
async fn upstream_transport_retry_survives_five_safe_connect_failures() {
    let _metrics = retries::TestRetries::new(true);
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_upstream_request_with_transport_retry("test", true, || {
        let attempts = attempts_for_send.clone();
        async move {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 5 {
                Err(ProxyError::ForwardFailed(
                    "上游连接失败: unexpected EOF during handshake".to_string(),
                ))
            } else {
                Ok(ProxyResponse::buffered(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    Bytes::new(),
                ))
            }
        }
    })
    .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 6);
    let metrics = retries::snapshot();
    assert_eq!(metrics.transport_retries, 5);
    assert_eq!(metrics.stream_dispatched, 0);
    assert!(metrics.latest_at.is_some());
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_recovers_same_request_after_transient_429() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_codex_request_with_rate_limit_retry(
        "test",
        true,
        safe_test_codex_traffic_policy(),
        || {
            let attempts = attempts_for_send.clone();
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if attempt == 0 {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::TOO_MANY_REQUESTS,
                        http::HeaderMap::new(),
                        Bytes::from_static(
                            br#"{"error":{"type":"rate_limit_exceeded","message":"slow down"}}"#,
                        ),
                    ))
                } else {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        Bytes::new(),
                    ))
                }
            }
        },
    )
    .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

fn retry_policy_fixture_response(
    status: http::StatusCode,
    retry_after: Option<&'static str>,
    body: &'static [u8],
) -> ProxyResponse {
    let mut headers = http::HeaderMap::new();
    if let Some(value) = retry_after {
        headers.insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static(value),
        );
    }
    ProxyResponse::buffered(status, headers, Bytes::from_static(body))
}

const RETRY_POLICY_FIXTURE_CAPACITY: &[u8] =
    br#"{"error":{"type":"overloaded_error","message":"Servers are currently overloaded"}}"#;

#[tokio::test(start_paused = true)]
async fn codex_terminal_http_outcomes_precede_capacity_and_rate_limit_retries() {
    let cases = [
            (
                br#"{"error":{"type":"overloaded_error","code":"response_pending","message":"provider still working","retryable":false}}"#.as_slice(),
                "response_pending",
            ),
            (
                br#"{"error":{"type":"overloaded_error","code":"cancelled","message":"user stopped","retryable":false}}"#.as_slice(),
                "cancelled",
            ),
            (
                br#"{"error":{"type":"overloaded_error","message":"provider declined retry","retryable":false}}"#.as_slice(),
                "ccswitch_upstream_retry_denied",
            ),
        ];

    for (body, expected_code) in cases {
        let mut sends = 0;
        let result = send_codex_request_with_capacity_retry_policy(
            "terminal-precedence",
            safe_test_codex_traffic_policy(),
            || CodexCapacityRetryPolicy {
                enabled: true,
                unlimited: true,
                max_wait: Duration::ZERO,
            },
            || {
                sends += 1;
                std::future::ready(Ok(retry_policy_fixture_response(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    Some("0"),
                    body,
                )))
            },
        )
        .await;

        let error = match result {
            Ok(_) => panic!("terminal outcome must not be replayed"),
            Err(error) => error,
        };
        assert_eq!(sends, 1, "terminal outcome must stop before capacity retry");
        assert!(is_terminal_outcome_forward_error(&error));
        assert_eq!(
            classify_codex_pool_attempt(&error),
            CodexPoolAttemptOutcome::Neutral
        );
        assert!(!matches!(
            test_forwarder(Duration::ZERO, Duration::ZERO)
                .categorize_proxy_error(&error, &test_provider_with_type(None)),
            ErrorCategory::Retryable
        ));
        match error {
            ProxyError::UpstreamError { status, body } => {
                assert_eq!(status, http::StatusCode::SERVICE_UNAVAILABLE.as_u16());
                let body = body.expect("sanitized terminal envelope");
                assert!(body.contains(expected_code));
                assert!(!body.contains("provider still working"));
                assert!(!body.contains("user stopped"));
                assert!(body.contains("\"retryable\":false"));
            }
            other => panic!("expected preserved HTTP terminal error, got {other:?}"),
        }
    }
}

#[test]
fn codex_http_terminal_outcome_preserves_status_outside_retry_loop() {
    let error = codex_http_terminal_outcome(
        &AppType::Codex,
        http::StatusCode::BAD_REQUEST,
        Some(r#"{"status":"cancelled","error":{"message":"secret provider detail"}}"#),
    )
    .expect("cancelled Codex body should be terminal");
    assert!(matches!(
        error,
        ProxyError::UpstreamError { status: 400, body: Some(ref body) }
            if body.contains("cancelled") && !body.contains("secret provider detail")
    ));
    assert_eq!(
        classify_codex_pool_attempt(&error),
        CodexPoolAttemptOutcome::Neutral
    );
}

#[test]
fn codex_http_credential_error_with_output_stops_provider_failover() {
    for (status, code) in [
        (StatusCode::UNAUTHORIZED, "invalid_api_key"),
        (StatusCode::FORBIDDEN, "permission_denied"),
    ] {
        let output = json!({
            "error": { "code": code },
            "output": [{ "type": "function_call" }],
        })
        .to_string();
        let error = codex_http_terminal_outcome(&AppType::Codex, status, Some(&output))
            .expect("a credential rejection with output has an unknown outcome");
        assert!(matches!(error, ProxyError::ResponsePending(_)));
        assert!(is_terminal_outcome_forward_error(&error));
    }
}

#[test]
fn codex_gateway_capacity_error_stops_provider_failover() {
    for code in ["gateway_concurrency_limit", "gateway_queue_full"] {
        let body = json!({
            "error": {
                "code": code,
                "message": "the selected gateway capacity is currently full"
            }
        })
        .to_string();
        let payload: Value = serde_json::from_str(&body).unwrap();
        assert!(
            super::super::providers::streaming_retry::is_gateway_capacity_pressure_payload(
                &payload
            ),
            "gateway payload classifier rejected {body}"
        );
        let error = codex_http_terminal_outcome(
            &AppType::Codex,
            StatusCode::SERVICE_UNAVAILABLE,
            Some(&body),
        )
        .expect("gateway capacity must be classified at the HTTP boundary");

        assert!(is_terminal_outcome_forward_error(&error));
        assert!(!matches!(
            test_forwarder(Duration::ZERO, Duration::ZERO)
                .categorize_proxy_error(&error, &test_provider_with_type(None)),
            ErrorCategory::Retryable
        ));
        assert!(error.to_string().contains(code));
    }
}

#[tokio::test(start_paused = true)]
async fn codex_unlimited_initial_capacity_retries_beyond_bounded_count_and_delay() {
    let started = tokio::time::Instant::now();
    let mut sends = 0;
    let response = send_codex_request_with_capacity_retry_policy(
        "test",
        safe_test_codex_traffic_policy(),
        || CodexCapacityRetryPolicy {
            enabled: true,
            unlimited: true,
            max_wait: Duration::ZERO,
        },
        || {
            sends += 1;
            std::future::ready(Ok(if sends <= 6 {
                retry_policy_fixture_response(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    None,
                    RETRY_POLICY_FIXTURE_CAPACITY,
                )
            } else {
                retry_policy_fixture_response(http::StatusCode::OK, None, b"{}")
            }))
        },
    )
    .await
    .unwrap();

    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(sends, 7);
    assert_eq!(started.elapsed(), Duration::from_secs(235 * 60));
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_rechecks_off_or_revoked_unlimited_after_backoff() {
    // Off stops the first bounded retry; revoking unlimited stops the sixth.
    for (initially_unlimited, revoke_at, expected_sends) in [
        (false, Duration::from_secs(5 * 60), 1),
        (true, Duration::from_secs(235 * 60), 6),
    ] {
        let started = tokio::time::Instant::now();
        let mut sends = 0;
        let response = send_codex_request_with_capacity_retry_policy(
            "test",
            safe_test_codex_traffic_policy(),
            || CodexCapacityRetryPolicy {
                enabled: initially_unlimited || started.elapsed() < revoke_at,
                unlimited: initially_unlimited && started.elapsed() < revoke_at,
                max_wait: Duration::ZERO,
            },
            || {
                sends += 1;
                // The next dispatch incorrectly succeeding would hide the
                // prior classified failure, so make any extra send visible.
                std::future::ready(Ok(if sends > expected_sends {
                    retry_policy_fixture_response(http::StatusCode::OK, None, b"{}")
                } else {
                    retry_policy_fixture_response(
                        http::StatusCode::SERVICE_UNAVAILABLE,
                        None,
                        RETRY_POLICY_FIXTURE_CAPACITY,
                    )
                }))
            },
        )
        .await
        .unwrap();

        assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(sends, expected_sends);
        assert_eq!(
            response.bytes_with_limit(1024).await.unwrap().as_ref(),
            RETRY_POLICY_FIXTURE_CAPACITY
        );
    }
}

#[tokio::test(start_paused = true)]
async fn codex_unlimited_initial_retries_floor_zero_delay_and_keep_generic_429_bounded() {
    let mut traffic_policy = safe_test_codex_traffic_policy();
    traffic_policy.rate_limit_max_retries = 2;
    let rate_limit_retries = traffic_policy.rate_limit_max_retries;
    for (status, body, sends_to_success, expected_status, expected_sends) in [
        (
            http::StatusCode::SERVICE_UNAVAILABLE,
            RETRY_POLICY_FIXTURE_CAPACITY,
            2,
            http::StatusCode::OK,
            2,
        ),
        (
            http::StatusCode::TOO_MANY_REQUESTS,
            br#"{"error":{"type":"rate_limit_exceeded","message":"slow down"}}"#.as_slice(),
            rate_limit_retries + 2,
            http::StatusCode::TOO_MANY_REQUESTS,
            rate_limit_retries + 1,
        ),
    ] {
        let started = tokio::time::Instant::now();
        let mut sends = 0;
        let response = send_codex_request_with_capacity_retry_policy(
            "test",
            traffic_policy.clone(),
            || CodexCapacityRetryPolicy {
                enabled: true,
                unlimited: true,
                max_wait: Duration::ZERO,
            },
            || {
                sends += 1;
                std::future::ready(Ok(if sends == sends_to_success {
                    retry_policy_fixture_response(http::StatusCode::OK, None, b"{}")
                } else {
                    retry_policy_fixture_response(status, Some("0"), body)
                }))
            },
        )
        .await
        .unwrap();

        assert_eq!(response.status(), expected_status);
        assert_eq!(sends, expected_sends);
        if status == http::StatusCode::SERVICE_UNAVAILABLE {
            assert!(
                started.elapsed()
                    >= super::super::providers::streaming_retry::UNLIMITED_RETRY_MIN_DELAY
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_honors_configured_retry_budget() {
    for (configured_retries, expected_attempts) in [(0usize, 1usize), (1, 2), (5, 6)] {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_send = attempts.clone();
        let mut policy = safe_test_codex_traffic_policy();
        policy.rate_limit_max_retries = configured_retries;

        let result = send_codex_request_with_rate_limit_retry("test", true, policy, || {
            let attempts = attempts_for_send.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ProxyResponse::buffered(
                    http::StatusCode::TOO_MANY_REQUESTS,
                    http::HeaderMap::new(),
                    Bytes::from_static(
                        br#"{"error":{"type":"rate_limit_exceeded","message":"slow down"}}"#,
                    ),
                ))
            }
        })
        .await
        .expect("bounded 429 retry should return response");

        assert_eq!(result.status(), http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            expected_attempts,
            "configured rate-limit retry budget must control attempts"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn codex_initial_capacity_wait_cap_preserves_five_retries() {
    let max_wait = Duration::from_secs(45);
    let started = tokio::time::Instant::now();
    let mut send_times = Vec::new();
    let response = send_codex_request_with_capacity_retry_policy(
        "test",
        safe_test_codex_traffic_policy(),
        || CodexCapacityRetryPolicy {
            enabled: true,
            unlimited: false,
            max_wait,
        },
        || {
            send_times.push(started.elapsed());
            std::future::ready(Ok(retry_policy_fixture_response(
                StatusCode::SERVICE_UNAVAILABLE,
                None,
                RETRY_POLICY_FIXTURE_CAPACITY,
            )))
        },
    )
    .await
    .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        send_times,
        (0..=5)
            .map(|attempt| max_wait * attempt)
            .collect::<Vec<_>>()
    );
}

#[tokio::test(start_paused = true)]
async fn codex_initial_http_replay_requires_a_settled_rejection() {
    let overload = StatusCode::from_u16(529).unwrap();
    let mixed = br#"{"status":"in_progress","output":[{"type":"message"}],"error":{"code":"model_at_capacity"}}"#;
    let mixed_throttle =
        br#"{"error":{"message":"Too many requests"},"output":[{"type":"function_call"}]}"#;
    for (status, body, should_retry, ambiguous) in [
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            RETRY_POLICY_FIXTURE_CAPACITY,
            true,
            false,
        ),
        (overload, RETRY_POLICY_FIXTURE_CAPACITY, true, false),
        (overload, b"gateway error", false, false),
        (StatusCode::SERVICE_UNAVAILABLE, mixed, false, true),
        (StatusCode::TOO_MANY_REQUESTS, mixed_throttle, false, true),
    ] {
        let mut sends = 0;
        let response = send_codex_request_with_capacity_retry_policy(
            "test",
            safe_test_codex_traffic_policy(),
            || CodexCapacityRetryPolicy {
                enabled: true,
                unlimited: false,
                max_wait: Duration::from_secs(45),
            },
            || {
                sends += 1;
                std::future::ready(Ok(if sends == 1 {
                    retry_policy_fixture_response(status, None, body)
                } else {
                    retry_policy_fixture_response(StatusCode::OK, None, b"{}")
                }))
            },
        )
        .await;

        assert_eq!(sends, if should_retry { 2 } else { 1 }, "{status}");
        if ambiguous {
            assert!(matches!(response, Err(ProxyError::ResponsePending(_))));
        } else {
            let expected = if should_retry { StatusCode::OK } else { status };
            assert_eq!(response.unwrap().status(), expected);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_initial_capacity_retry_after_is_a_floor() {
    for (max_wait, retry_after, expected_delay) in [
        (45, "20", Some(Duration::from_secs(20))),
        (45, "46", None),
        (0, "301", None),
    ] {
        let started = tokio::time::Instant::now();
        let mut sends = 0;
        let response = send_codex_request_with_capacity_retry_policy(
            "test",
            safe_test_codex_traffic_policy(),
            || CodexCapacityRetryPolicy {
                enabled: true,
                unlimited: false,
                max_wait: Duration::from_secs(max_wait),
            },
            || {
                sends += 1;
                std::future::ready(Ok(if sends == 1 {
                    retry_policy_fixture_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        Some(retry_after),
                        RETRY_POLICY_FIXTURE_CAPACITY,
                    )
                } else {
                    retry_policy_fixture_response(StatusCode::OK, None, b"{}")
                }))
            },
        )
        .await
        .unwrap();

        if let Some(delay) = expected_delay {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(sends, 2);
            assert_eq!(started.elapsed(), delay);
        } else {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(sends, 1);
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert_eq!(
                response
                    .headers()
                    .get(http::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()),
                Some(retry_after)
            );
            assert_eq!(
                response.bytes_with_limit(1024).await.unwrap().as_ref(),
                RETRY_POLICY_FIXTURE_CAPACITY
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_wins_over_unrecognized_opencode_rejection_branch() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let mut policy = safe_test_codex_traffic_policy();
    policy.rejection_retry_mode =
        crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
    policy.rejection_max_retries = 1;
    policy.rejection_initial_delay = Duration::from_millis(100);
    policy.rejection_max_delay = Duration::from_millis(100);

    let result = send_codex_request_with_rate_limit_retry("test", true, policy, || {
            let attempts = attempts_for_send.clone();
            async move {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::SERVICE_UNAVAILABLE,
                        http::HeaderMap::new(),
                        Bytes::from_static(
                            br#"{"error":{"type":"server_is_overloaded","message":"Please try again later"}}"#,
                        ),
                    ))
                } else {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        Bytes::new(),
                    ))
                }
            }
        })
        .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_honors_retry_after_seconds() {
    const BODY: &[u8] = br#"{"error":{"message":"Too many requests"}}"#;
    for (retry_after, expected_wait) in [("17", Some(17)), ("60", Some(60)), ("61", None)] {
        let started = tokio::time::Instant::now();

        let mut sends = 0;
        let response = send_codex_request_with_rate_limit_retry(
            "test",
            true,
            safe_test_codex_traffic_policy(),
            || {
                sends += 1;
                std::future::ready(Ok(if sends == 1 {
                    retry_policy_fixture_response(
                        StatusCode::TOO_MANY_REQUESTS,
                        Some(retry_after),
                        BODY,
                    )
                } else {
                    retry_policy_fixture_response(StatusCode::OK, None, b"{}")
                }))
            },
        )
        .await
        .unwrap();

        if let Some(expected_wait) = expected_wait {
            assert_eq!(sends, 2);
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(started.elapsed(), Duration::from_secs(expected_wait));
        } else {
            assert_eq!(sends, 1);
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(response.headers()[http::header::RETRY_AFTER], retry_after);
            assert_eq!(started.elapsed(), Duration::ZERO);
            assert_eq!(
                response.bytes_with_limit(1024).await.unwrap().as_ref(),
                BODY
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_stops_if_retry_after_exceeds_remaining_wait() {
    let started = tokio::time::Instant::now();
    let mut waits = ["60", "60", "50", "11"].into_iter();
    let mut policy = safe_test_codex_traffic_policy();
    policy.rate_limit_max_retries = 4;
    let response = send_codex_request_with_rate_limit_retry("test", true, policy, || {
        let wait = waits
            .next()
            .expect("a replay cannot send before the Retry-After");
        std::future::ready(Ok(retry_policy_fixture_response(
            StatusCode::TOO_MANY_REQUESTS,
            Some(wait),
            br#"{"error":{"type":"rate_limit_exceeded"}}"#,
        )))
    })
    .await
    .unwrap();

    assert_eq!(waits.len(), 0);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()[http::header::RETRY_AFTER], "11");
    assert_eq!(started.elapsed(), Duration::from_secs(170));
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_does_not_spin_on_usage_limit_reached() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_codex_request_with_rate_limit_retry("test", true, safe_test_codex_traffic_policy(), || {
            let attempts = attempts_for_send.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ProxyResponse::buffered(
                    http::StatusCode::TOO_MANY_REQUESTS,
                    http::HeaderMap::new(),
                    Bytes::from_static(
                        br#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached"}}"#,
                    ),
                ))
            }
        })
        .await;

    assert_eq!(
        result.unwrap().status(),
        http::StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn codex_rate_limit_retry_does_not_spin_on_daily_limit_exceeded() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_codex_request_with_rate_limit_retry(
            "test",
            true,
            safe_test_codex_traffic_policy(),
            || {
                let attempts = attempts_for_send.clone();
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::TOO_MANY_REQUESTS,
                        http::HeaderMap::new(),
                        Bytes::from_static(
                            br#"error: code=429 reason="DAILY_LIMIT_EXCEEDED" message="daily usage limit exceeded" metadata=map[]"#,
                        ),
                    ))
                }
            },
        )
        .await;

    let response = result.unwrap();
    assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
    let body = response
        .bytes_with_limit(MAX_RESPONSE_BODY_BYTES)
        .await
        .expect("daily quota body should be readable");
    let body: Value = serde_json::from_slice(&body).expect("daily quota body should be JSON");
    assert_eq!(
        body.pointer("/error/type").and_then(Value::as_str),
        Some("usage_limit_reached")
    );
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_str),
        Some("usage_limit_reached")
    );
    assert!(body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .is_some_and(|message| message.contains("Daily usage limit exceeded")));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn codex_terminal_quota_normalization_preserves_eligible_periods() {
    use super::super::providers::codex_terminal::{
        deferred_usage_limit_period, terminal_error_code_from_body, terminal_error_payload,
    };

    for (raw, period) in [
        (r#"error: reason="WEEKLY_LIMIT_EXCEEDED""#, Some("Weekly")),
        (
            r#"{"error":{"code":"MONTHLY_LIMIT_EXCEEDED"}}"#,
            Some("Monthly"),
        ),
        (
            "Daily usage limit exceeded. Billing payment required.",
            None,
        ),
        (
            r#"{"error":{"message":"Daily usage limit exceeded.","code":"permission_denied"}}"#,
            None,
        ),
        (
            r#"{"retryable":false,"error":{"message":"Daily usage limit exceeded."}}"#,
            None,
        ),
    ] {
        let body = normalize_codex_terminal_quota_body(Some(raw));
        assert_eq!(
            terminal_error_code_from_body(&body),
            Some("insufficient_quota")
        );
        assert_eq!(
            deferred_usage_limit_period("error", &terminal_error_payload(&body))
                .map(|period| period.as_str()),
            period
        );
    }
}

async fn initial_http_retry_fixture(
    status: http::StatusCode,
    rejection_body: &'static str,
    capacity_enabled: bool,
    traffic_policy: super::super::codex_traffic_policy::ResolvedCodexTrafficPolicy,
) -> (ProxyResponse, usize) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind initial HTTP retry fixture");
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_requests = requests.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let count = socket.read(&mut chunk).await.unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..count]);
                if request
                    .windows(4)
                    .position(|bytes| {
                        bytes
                            == b"\r
\r
"
                    })
                    .is_some_and(|header_end| request.len() >= header_end + 6)
                {
                    // Consume the fixture's two-byte JSON body as well, so
                    // closing the response cannot reset an unread request.
                    break;
                }
            }
            let attempt = server_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (response_status, body) = if attempt == 0 {
                (status, rejection_body)
            } else {
                (http::StatusCode::OK, "{\"ok\":true}")
            };
            let response = format!(
                "HTTP/1.1 {} {}\r
Content-Type: text/plain\r
Content-Length: {}\r
Connection: close\r
\r
{}",
                response_status.as_u16(),
                response_status.canonical_reason().unwrap_or("Fixture"),
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let result = send_codex_request_with_rate_limit_retry(
        "test",
        capacity_enabled,
        traffic_policy,
        || async {
            client
                .post(&endpoint)
                .body("{}")
                .send()
                .await
                .map(ProxyResponse::Reqwest)
                .map_err(|_| {
                    ProxyError::ForwardFailed("initial HTTP fixture request failed".into())
                })
        },
    )
    .await;
    server.abort();
    (
        result.expect("initial HTTP fixture response"),
        requests.load(std::sync::atomic::Ordering::SeqCst),
    )
}

#[tokio::test]
async fn codex_initial_http_plaintext_quota_uses_shared_policy_without_replay() {
    for status in [
        http::StatusCode::TOO_MANY_REQUESTS,
        http::StatusCode::SERVICE_UNAVAILABLE,
    ] {
        for capacity_enabled in [false, true] {
            for body in [
                "Daily quota exhausted",
                "billing payment required",
                r#"{"error":{"type":"server_error","message":"Daily quota exhausted"}}"#,
                r#"{"error":{"details":{"message":"billing payment required"}}}"#,
            ] {
                let (response, requests) = initial_http_retry_fixture(
                    status,
                    body,
                    capacity_enabled,
                    safe_test_codex_traffic_policy(),
                )
                .await;
                assert_eq!(requests, 1, "status={status}, capacity={capacity_enabled}");
                assert_eq!(response.status(), status);
                let bytes = response.bytes_with_limit(16 * 1024).await.unwrap();
                let payload: Value = serde_json::from_slice(&bytes)
                    .expect("quota rejection remains a structured terminal envelope");
                assert_eq!(
                    payload.pointer("/error/type").and_then(Value::as_str),
                    Some("usage_limit_reached")
                );
            }
        }
    }
}

#[tokio::test]
async fn codex_initial_http_quota_precedes_opencode_admission_retry() {
    let mut policy = safe_test_codex_traffic_policy();
    policy.rejection_retry_mode =
        crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
    policy.rejection_max_retries = 1;
    policy.rejection_initial_delay = Duration::from_millis(1);
    policy.rejection_max_delay = Duration::from_millis(1);
    let (response, requests) = initial_http_retry_fixture(
        http::StatusCode::SERVICE_UNAVAILABLE,
        "upstream request failed: endpoint is unavailable; daily quota exhausted",
        true,
        policy,
    )
    .await;
    assert_eq!(requests, 1);
    assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn codex_initial_http_plaintext_transient_rate_limit_still_retries() {
    let (response, requests) = initial_http_retry_fixture(
        http::StatusCode::TOO_MANY_REQUESTS,
        "Too many requests. Please retry shortly.",
        true,
        safe_test_codex_traffic_policy(),
    )
    .await;
    assert_eq!(requests, 2);
    assert_eq!(response.status(), http::StatusCode::OK);
}

#[tokio::test]
async fn codex_initial_http_preserves_shared_terminal_category_precedence() {
    let body = r#"{"error":{"type":"authentication_error","message":"Daily quota exhausted"}}"#;
    let (response, requests) = initial_http_retry_fixture(
        http::StatusCode::TOO_MANY_REQUESTS,
        body,
        true,
        safe_test_codex_traffic_policy(),
    )
    .await;
    assert_eq!(requests, 1);
    assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
    let bytes = response.bytes_with_limit(16 * 1024).await.unwrap();
    assert_eq!(std::str::from_utf8(&bytes).unwrap(), body);
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_respects_stream_retry_mode_before_headers() {
    use crate::settings::{AppSettings, StreamRetryMode};

    for (mode, configured, expected_attempts) in [
        (StreamRetryMode::Off, true, 1),
        (StreamRetryMode::Safe, true, 2),
        (StreamRetryMode::Aggressive, true, 2),
        (StreamRetryMode::Safe, false, 1),
        (StreamRetryMode::Aggressive, false, 1),
    ] {
        let settings = AppSettings {
            stream_retry_mode: mode,
            ..AppSettings::default()
        };
        let enabled = effective_codex_capacity_retry_enabled(
            configured,
            settings
                .stream_retry_budget(crate::proxy::providers::streaming_retry::STREAM_MAX_RETRIES),
        );
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_send = attempts.clone();
        let started_at = tokio::time::Instant::now();
        let response = send_codex_request_with_rate_limit_retry(
                "test",
                enabled,
                safe_test_codex_traffic_policy(),
                || {
                    let attempts = attempts_for_send.clone();
                    async move {
                        if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                            Ok(ProxyResponse::buffered(
                                http::StatusCode::SERVICE_UNAVAILABLE,
                                http::HeaderMap::new(),
                                Bytes::from_static(
                                    br#"{"error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#,
                                ),
                            ))
                        } else {
                            Ok(ProxyResponse::buffered(
                                http::StatusCode::OK,
                                http::HeaderMap::new(),
                                Bytes::new(),
                            ))
                        }
                    }
                },
            )
            .await
            .unwrap();

        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            expected_attempts,
            "mode={mode:?}, capacity retry configured={configured}"
        );
        assert_eq!(
            response.status(),
            if expected_attempts == 1 {
                http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                http::StatusCode::OK
            }
        );
        assert_eq!(
            tokio::time::Instant::now() - started_at,
            if expected_attempts == 1 {
                Duration::ZERO
            } else {
                crate::proxy::providers::streaming_retry::capacity_retry_delay(1)
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_recovers_from_explicit_503_when_enabled() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_codex_request_with_rate_limit_retry("test", true, safe_test_codex_traffic_policy(), || {
            let attempts = attempts_for_send.clone();
            async move {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::SERVICE_UNAVAILABLE,
                        http::HeaderMap::new(),
                        Bytes::from_static(br#"{"error":{"type":"model_at_capacity","message":"Selected model is at capacity"}}"#),
                    ))
                } else {
                    Ok(ProxyResponse::buffered(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        Bytes::new(),
                    ))
                }
            }
        })
        .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_uses_five_minute_exponential_fallback_for_explicit_high_demand() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let started_at = tokio::time::Instant::now();

    let result = send_codex_request_with_rate_limit_retry(
            "test",
            true,
            safe_test_codex_traffic_policy(),
            || {
                let attempts = attempts_for_send.clone();
                async move {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::SERVICE_UNAVAILABLE,
                            http::HeaderMap::new(),
                            Bytes::from_static(
                                br#"{"error":{"type":"server_error","message":"We're currently experiencing high demand"}}"#,
                            ),
                        ))
                    } else {
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::OK,
                            http::HeaderMap::new(),
                            Bytes::new(),
                        ))
                    }
                }
            },
        )
        .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        tokio::time::Instant::now() - started_at,
        crate::proxy::providers::streaming_retry::capacity_retry_delay(1)
    );
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_uses_five_minute_initial_fallback_for_concurrent_limit() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let started_at = tokio::time::Instant::now();

    let result = send_codex_request_with_rate_limit_retry(
            "test",
            true,
            safe_test_codex_traffic_policy(),
            || {
                let attempts = attempts_for_send.clone();
                async move {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::TOO_MANY_REQUESTS,
                            http::HeaderMap::new(),
                            Bytes::from_static(
                                br#"{"error":{"type":"rate_limit_exceeded","message":"concurrent limit reached"}}"#,
                            ),
                        ))
                    } else {
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::OK,
                            http::HeaderMap::new(),
                            Bytes::new(),
                        ))
                    }
                }
            },
        )
        .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        tokio::time::Instant::now() - started_at,
        crate::proxy::providers::streaming_retry::capacity_retry_delay(1)
    );
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_replays_temporary_usage_limit_with_retry_signal() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let started_at = tokio::time::Instant::now();

    let result = send_codex_request_with_rate_limit_retry(
            "test",
            true,
            safe_test_codex_traffic_policy(),
            || {
                let attempts = attempts_for_send.clone();
                async move {
                    if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        let mut headers = http::HeaderMap::new();
                        headers.insert(http::header::RETRY_AFTER, "1".parse().unwrap());
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::TOO_MANY_REQUESTS,
                            headers,
                            Bytes::from_static(
                                br#"{"error":{"type":"usage_limit_reached","message":"You've hit your usage limit. Please try again later."}}"#,
                            ),
                        ))
                    } else {
                        Ok(ProxyResponse::buffered(
                            http::StatusCode::OK,
                            http::HeaderMap::new(),
                            Bytes::new(),
                        ))
                    }
                }
            },
        )
        .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        tokio::time::Instant::now() - started_at,
        Duration::from_secs(1)
    );
}

#[tokio::test(start_paused = true)]
async fn codex_capacity_retry_does_not_replay_503_when_disabled() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();

    let result = send_codex_request_with_rate_limit_retry("test", false, safe_test_codex_traffic_policy(), || {
            let attempts = attempts_for_send.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(br#"{"error":{"type":"server_is_overloaded","message":"Please try again later"}}"#),
                ))
            }
        })
        .await
        .unwrap();

    assert_eq!(result.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn codex_final_retry_preserves_unreadable_vs_empty_error_body_evidence() {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const STATUS: http::StatusCode = http::StatusCode::SERVICE_UNAVAILABLE;
    const FIRST_RESPONSE: &[u8] = b"upstream request failed: endpoint is unavailable";
    const TEXT_BODY: &[u8] = br#"{"error":{"message":"upstream test failure"}}"#;
    let gzip = |body: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(body).unwrap();
        Bytes::from(encoder.finish().unwrap())
    };
    for (wire, encoding, retained_encoding, expected_text) in [
        (Bytes::new(), None, None, Some("")),
        (gzip(b""), Some("gzip"), None, Some("")),
        (Bytes::from_static(&[0xFF]), None, None, None),
        (gzip(&vec![0xFF; 32 * 1024]), Some("gzip"), None, None),
        (
            Bytes::from_static(TEXT_BODY),
            Some("gzip"),
            Some("gzip"),
            None,
        ),
        (
            Bytes::from_static(TEXT_BODY),
            Some("unsupported"),
            Some("unsupported"),
            None,
        ),
        (
            gzip(TEXT_BODY),
            Some("gzip"),
            None,
            Some(std::str::from_utf8(TEXT_BODY).unwrap()),
        ),
    ] {
        let attempts = AtomicUsize::new(0);
        let read_bytes = Arc::new(AtomicUsize::new(0));
        let mut policy = safe_test_codex_traffic_policy();
        policy.rejection_retry_mode =
            crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
        policy.rejection_max_retries = 1;
        let response = send_codex_request_with_rate_limit_retry("test", false, policy, || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let wire = wire.clone();
            let read_bytes = read_bytes.clone();
            async move {
                if attempt == 0 {
                    return Ok(retry_policy_fixture_response(
                        STATUS,
                        Some("0"),
                        FIRST_RESPONSE,
                    ));
                }
                let mut headers = http::HeaderMap::new();
                if let Some(encoding) = encoding {
                    headers.insert(
                        http::header::CONTENT_ENCODING,
                        http::HeaderValue::from_static(encoding),
                    );
                }
                Ok(ProxyResponse::streamed(
                    STATUS,
                    headers,
                    futures::stream::once(async move {
                        read_bytes.fetch_add(wire.len(), Ordering::SeqCst);
                        Ok(wire)
                    }),
                ))
            }
        })
        .await
        .unwrap();

        assert_eq!(response.status(), STATUS);
        assert_eq!(
            get_content_encoding(response.headers()).as_deref(),
            retained_encoding
        );
        assert_eq!(
            read_decoded_error_body(response).await.unwrap().as_deref(),
            expected_text
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(read_bytes.load(Ordering::SeqCst), wire.len());
    }
}

#[tokio::test(start_paused = true)]
async fn codex_recognized_opencode_rejection_replays_with_explicit_policy() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let mut policy = safe_test_codex_traffic_policy();
    policy.rejection_retry_mode =
        crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
    policy.rejection_max_retries = 1;
    policy.rejection_initial_delay = Duration::from_millis(100);
    policy.rejection_max_delay = Duration::from_millis(100);

    let result = send_codex_request_with_rate_limit_retry("test", false, policy, || {
        let attempts = attempts_for_send.clone();
        async move {
            if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(b"upstream request failed: endpoint is unavailable"),
                ))
            } else {
                Ok(ProxyResponse::buffered(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    Bytes::new(),
                ))
            }
        }
    })
    .await;

    assert!(result.is_ok());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn codex_recognized_opencode_rejection_stops_at_its_own_budget() {
    for (configured_retries, expected_attempts) in [(0usize, 1usize), (1, 2)] {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_send = attempts.clone();
        let mut policy = safe_test_codex_traffic_policy();
        policy.rejection_retry_mode =
            crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
        policy.rejection_max_retries = configured_retries;
        policy.rejection_initial_delay = Duration::from_millis(100);
        policy.rejection_max_delay = Duration::from_millis(100);

        let response = send_codex_request_with_rate_limit_retry("test", true, policy, || {
            let attempts = attempts_for_send.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(ProxyResponse::buffered(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    http::HeaderMap::new(),
                    Bytes::from_static(b"upstream request failed: endpoint is unavailable"),
                ))
            }
        })
        .await
        .expect("recognized rejection preserves its final response");

        assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            expected_attempts,
            "exhausted rejection budget must not borrow the capacity retry budget"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn codex_generic_503_is_not_replayed_by_rejection_policy() {
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_send = attempts.clone();
    let mut policy = safe_test_codex_traffic_policy();
    policy.rejection_retry_mode =
        crate::provider::CodexRejectionRetryMode::OpencodeEndpointUnavailable;
    policy.rejection_max_retries = 2;

    let result = send_codex_request_with_rate_limit_retry("test", true, policy, || {
        let attempts = attempts_for_send.clone();
        async move {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ProxyResponse::buffered(
                http::StatusCode::SERVICE_UNAVAILABLE,
                http::HeaderMap::new(),
                Bytes::from_static(b"upstream request failed: temporary overload"),
            ))
        }
    })
    .await
    .unwrap();

    assert_eq!(result.status(), http::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
}
