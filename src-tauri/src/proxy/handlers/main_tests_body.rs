    use super::{
        body_looks_like_sse, build_chat_proxy_error_response, build_codex_proxy_error_response,
        build_external_codex_official_oauth_provider,
        chat_completion_to_response_from_verified_profile, chat_sse_to_response_value,
        classify_body_for_diagnostics, codex_catalog_models_response, codex_proxy_error_json,
        codex_proxy_error_status, codex_request_classification_fields,
        collect_anthropic_message_with_limit, collect_request_body_with_limit,
        create_codex_chat_sse_stream_from_verified_profile,
        decode_and_record_codex_inbound_encoding, decode_codex_request_body_with_limit,
        external_openai_api_models_response, external_openai_api_unsupported_response,
        is_codex_desktop_request, is_verified_codex_desktop_request, mark_external_openai_headers,
        request_is_literal_continue, resolve_codex_image_generation_provider,
        resolve_external_codex_router_raw_target, resolve_external_codex_router_target,
        resolve_forward_error_provider_for_logging, resolve_forward_error_route_provider,
        responses_response_to_compaction_sse, responses_response_to_completed_sse,
        responses_response_to_full_sse, responses_sse_to_response_value,
        should_handle_as_codex_client, should_use_claude_transform_streaming, track_turn,
        transform, upstream_body_parse_error,
    };
    use crate::{
        app_config::AppType,
        database::Database,
        protocol_compatibility::{
            compile_provider_probe_candidate_for_model, ProbeReadiness, ProbeTargetKey,
            ProtocolCompatibilityProbeResult, ProtocolCompatibilityRecord, TransportKind,
        },
        provider::{Provider, ProviderMeta},
        proxy::{
            external_openai_api::{
                self, ExternalOpenAiApiBackendType, ExternalOpenAiApiProfile,
                ExternalOpenAiApiProfileUpdate,
            },
            failover_switch::FailoverSwitchManager,
            handler_context::RequestContext,
            provider_router::ProviderRouter,
            providers::{
                codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore,
                should_convert_codex_responses_to_chat,
            },
            server::ProxyState,
            types::{ProxyConfig, ProxyStatus},
            ProxyError,
        },
    };
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use bytes::Bytes;
    use futures::StreamExt;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn transformed_sse_collection_enforces_response_budget() {
        use crate::proxy::providers::streaming_responses::{
            create_anthropic_event_stream_from_responses,
            create_anthropic_sse_stream_from_responses,
        };

        let json = Bytes::from_static(
            br#"{"id":"resp_1","model":"test","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}]}"#,
        );
        let upstream = || {
            let bytes = json.clone();
            futures::stream::once(async move { Ok::<_, std::io::Error>(bytes) })
        };
        let wire_chunks = create_anthropic_sse_stream_from_responses(upstream())
            .collect::<Vec<_>>()
            .await;
        let wire_size = wire_chunks
            .iter()
            .map(|item| item.as_ref().unwrap().len())
            .sum();
        let events =
            || create_anthropic_event_stream_from_responses(upstream(), None, None, wire_size);
        let message = collect_anthropic_message_with_limit(events(), wire_size)
            .await
            .expect("message at the exact transformed SSE budget");
        assert_eq!(message.pointer("/content/0/text"), Some(&json!("hello")));
        let wire = wire_chunks
            .into_iter()
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect::<Vec<_>>();
        assert_eq!(
            message,
            super::transform_codex_anthropic::anthropic_sse_to_message_value(
                std::str::from_utf8(&wire).expect("UTF-8 SSE"),
            )
            .unwrap()
        );
        let error = collect_anthropic_message_with_limit(events(), wire_size - 1)
            .await
            .expect_err("converted SSE must be bounded");
        assert!(matches!(error, ProxyError::ResponseBodyTooLarge(size) if size == wire_size));
    }

    #[tokio::test]
    async fn raw_request_body_collection_rejects_bytes_over_limit() {
        let body = || {
            axum::body::Body::from_stream(futures::stream::iter([
                Ok::<_, std::convert::Infallible>(Bytes::from_static(b"123")),
                Ok(Bytes::from_static(b"45")),
            ]))
        };
        let accepted = collect_request_body_with_limit(body(), 5).await.unwrap();
        assert_eq!(accepted, Bytes::from_static(b"12345"));
        let error = collect_request_body_with_limit(body(), 4)
            .await
            .expect_err("body over the raw limit must be rejected");
        assert!(
            matches!(error, ProxyError::InvalidRequest(message) if message.contains("size limit"))
        );
    }

    #[test]
    fn compressed_request_body_rejects_expansion_over_limit() {
        let payload = vec![0u8; 32 * 1024];
        let compressed = zstd::stream::encode_all(std::io::Cursor::new(&payload), 0)
            .expect("compress request payload");
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", HeaderValue::from_static("zstd"));
        let error =
            decode_codex_request_body_with_limit(&mut headers, Bytes::from(compressed), 1024)
                .expect_err("decoded request over the limit must be rejected");
        assert!(
            matches!(error, ProxyError::InvalidRequest(message) if message.contains("decompress"))
        );
    }

    #[test]
    fn desktop_recovery_identity_uses_only_matching_turn_metadata() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let turn = "019c0000-0000-7000-8000-000000000002";
        let other_thread = "019c0000-0000-7000-8000-000000000003";
        let body = json!({"client_metadata": {
            "x-codex-turn-metadata": {"thread_id": thread, "turn_id": turn, "request_kind": "turn"}
        }});
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );

        headers.insert("session-id", HeaderValue::from_static(thread));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );
        headers.insert("session-id", HeaderValue::from_static(other_thread));
        assert!(
            super::desktop_recovery_identity(&headers, &body).is_none(),
            "conflicting session identity must not be treated as a thread-only fallback"
        );

        mark_external_openai_headers(&mut headers);
        assert!(super::desktop_recovery_identity(&headers, &body).is_none());
    }

    #[test]
    fn parsed_desktop_recovery_identity_rejects_duplicate_worker_markers() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let turn = "019c0000-0000-7000-8000-000000000002";
        let body = json!({"client_metadata": {
            "x-codex-turn-metadata": {"thread_id": thread, "turn_id": turn, "request_kind": "turn"}
        }});
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        headers.insert("thread-id", HeaderValue::from_static(thread));
        assert_eq!(
            super::desktop_recovery_identity(&headers, &body),
            Some((thread.to_owned(), Some(turn.to_owned())))
        );

        headers.append("x-openai-subagent", HeaderValue::from_static(""));
        headers.append(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        assert!(super::desktop_recovery_identity(&headers, &body).is_none());
    }

    #[test]
    fn desktop_recovery_legacy_thread_fallback_excludes_child_and_non_turn_requests() {
        let thread = "019c0000-0000-7000-8000-000000000001";
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
        headers.insert("thread-id", HeaderValue::from_static(thread));
        let legacy = json!({"input": "Continue this work"});
        assert_eq!(
            super::desktop_recovery_identity(&headers, &legacy),
            Some((thread.to_owned(), None))
        );

        headers.insert(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        assert!(super::desktop_recovery_identity(&headers, &legacy).is_none());
        headers.remove("x-openai-subagent");

        let child = json!({"client_metadata": {"x-openai-subagent": "collab_spawn"}});
        assert!(super::desktop_recovery_identity(&headers, &child).is_none());

        let background = json!({"client_metadata": {
            "x-codex-turn-metadata": {"request_kind": "background"}
        }});
        assert!(super::desktop_recovery_identity(&headers, &background).is_none());
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"request_kind":"compaction"}"#),
        );
        assert!(super::desktop_recovery_identity(&headers, &legacy).is_none());
    }

    #[test]
    fn forward_daily_limit_records_only_verified_exact_parent_turns() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };

        let raw = r#"error: code=403 reason="DAILY_LIMIT_EXCEEDED" message="daily usage limit exceeded" metadata=map[]"#;
        let normalized = r#"{"error":{"type":"usage_limit_reached","code":"usage_limit_reached","message":"Daily usage limit exceeded. The upstream provider's daily Codex allowance is exhausted.","param":null,"upstream_reason":"DAILY_LIMIT_EXCEEDED"}}"#;
        let typed = r#"{"error":{"code":"usage_limit_reached","message":"The upstream provider's usage limit has been reached."}}"#;
        let temporary = r#"{"error":{"type":"usage_limit_reached","message":"Usage limit reached. Try again later."}}"#;
        let forbidden = r#"{"error":{"type":"usage_limit_reached","message":"Permission denied. Usage limit reached. Try again later."}}"#;
        for (status, error_body, subagent, matching_thread, eligible) in [
            (403, raw, false, true, true),
            (429, normalized, false, true, true),
            (429, typed, false, true, true),
            (403, temporary, false, true, true),
            (403, forbidden, false, true, false),
            (403, raw, true, true, false),
            (429, normalized, false, false, false),
        ] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let session_header = if matching_thread {
                thread.clone()
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            let mut headers = HeaderMap::new();
            headers.insert("originator", HeaderValue::from_static("Codex Desktop"));
            headers.insert("session-id", session_header.parse().unwrap());
            let mut body = json!({"client_metadata": {
                "x-codex-turn-metadata": {
                    "thread_id": thread, "turn_id": turn, "request_kind": "turn"
                }
            }});
            if subagent {
                body["client_metadata"]["x-openai-subagent"] = json!("collab_spawn");
            }

            let context =
                super::desktop_recovery_identity(&headers, &body).map(|(thread_id, turn_id)| {
                    let mut context = final_recovery_context("forward-daily-limit");
                    context.desktop_thread_id = thread_id;
                    context.desktop_turn_id = turn_id;
                    context
                });
            let tracking = context.as_ref().map(track_turn);
            let response = super::finalize_aggressive_recovery(
                Err(ProxyError::UpstreamError {
                    status,
                    body: Some(error_body.into()),
                }),
                context,
                None,
            );
            assert!(
                matches!(response, Err(ProxyError::UpstreamError { status: actual, .. }) if actual == status)
            );
            drop(tracking);

            let candidate = proxy_usage_limit_turns().into_iter().find(|candidate| {
                candidate.thread_id == thread || candidate.thread_id == session_header
            });
            assert_eq!(
                candidate.map(|candidate| (candidate.thread_id, candidate.turn_id)),
                eligible.then(|| (thread.clone(), turn))
            );
            for thread_id in [&thread, &session_header] {
                assert!(!recovery_reserved_for_test(thread_id));
                mark_turn_completed(thread_id);
            }
        }
    }

    #[tokio::test]
    async fn local_congestion_has_actionable_redacted_error_and_paced_retry() {
        let error = crate::proxy::error::ProxyError::AdmissionQueueTimeout {
            provider_id: "internal-route-fixture".into(),
            max_in_flight: 2,
            waited_ms: 30_000,
        };
        let body = super::codex_proxy_error_json("Example", "model", "/responses", &error);
        assert_eq!(body["error"]["code"], "cc_switch_admission_queue_timeout");
        assert!(body["error"]["message"].as_str().unwrap().contains("local queue"));
        assert!(!body.to_string().contains("internal-route-fixture"));
        assert!(error.retry_after_secs().unwrap() > 1);
    }

    #[tokio::test]
    async fn upstream_error_policy_survives_final_response_processing() {
        use crate::proxy::{
            codex_turn_recovery::{
                mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
                RecoveryDecision,
            },
            hyper_client::ProxyResponse,
        };
        use std::io::Write;

        let ctx = codex_error_test_context().await;
        for (status, raw, content_type, encoding, expected, automatic) in [
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit exceeded."}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                "Weekly usage limit reached.",
                "text/plain",
                None,
                true,
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Monthly usage limit reached.","retryable":false}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"permission_denied"}}"#,
                "application/json",
                None,
                true,
                false,
            ),
            (
                StatusCode::FORBIDDEN,
                r#"{"error":{"code":"permission_denied","message":"Usage limit reached."}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error":{"code":"overloaded_error","message":"Service temporarily unavailable"}}"#,
                "application/json",
                Some("gzip"),
                true,
                true,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"overloaded_error","message":"Request failed","retryable":true},"retryable":false}"#,
                "application/json",
                Some("gzip"),
                true,
                false,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"code":"usage_limit_reached","message":"Daily usage limit exceeded; the turn was stopped by the user.","retryable":false}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"},"status":"cancelled"}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"code":"response.pending","error":{"code":"usage_limit_reached","retryable":false}}"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"code":"usage_limit_reached"#,
                "application/json",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"}}"#,
                "application/json",
                Some("unsupported-coding"),
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                r#"{"error":{"message":"Request failed"}}"#,
                "Text/Event-Stream; charset=utf-8",
                None,
                false,
                false,
            ),
            (
                StatusCode::BAD_GATEWAY,
                "event: error\ndata: {\"code\":\"response.pending\"}\n\n",
                "text/plain",
                None,
                false,
                false,
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", content_type.parse().unwrap());
            headers.insert("retry-after", "120".parse().unwrap());
            let body = if encoding == Some("gzip") {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(raw.as_bytes()).unwrap();
                Bytes::from(encoder.finish().unwrap())
            } else {
                Bytes::from_static(raw.as_bytes())
            };
            if let Some(encoding) = encoding {
                headers.insert("content-encoding", encoding.parse().unwrap());
            }
            headers.insert("content-length", body.len().to_string().parse().unwrap());
            let upstream = || ProxyResponse::buffered(status, headers.clone(), body.clone());
            let baseline = super::handle_codex_chat_error_response(upstream(), &ctx, status, None)
                .await
                .unwrap();
            let mut context = final_recovery_context("upstream-before-adapter");
            if automatic {
                // Prove replay eligibility without dispatching an actual replay.
                context.max_recoveries = 0;
            }
            let turn = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(turn.clone());
            let tracking = track_turn(&context);
            let mut decision = None;
            let adapted = super::handle_codex_chat_error_response(
                upstream(),
                &ctx,
                status,
                Some(&mut decision),
            )
            .await;
            assert!(decision.is_some(), "{status} {content_type}: {raw}");
            assert_eq!(
                matches!(decision, Some(RecoveryDecision::Recover(_))),
                automatic,
                "{status} {content_type}: {raw} ({decision:?})",
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));

            let response =
                super::finalize_aggressive_recovery(adapted, Some(context.clone()), decision)
                    .unwrap();
            tracking.hand_off_to_stream();
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()["content-type"], "application/json");
            assert_eq!(response.headers()["retry-after"], "120");
            assert_eq!(response.headers(), baseline.headers());
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                baseline.into_body().collect().await.unwrap().to_bytes()
            );

            let candidate = proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == context.desktop_thread_id);
            assert_eq!(
                candidate.map(|candidate| candidate.turn_id),
                expected.then_some(turn),
                "{status} {content_type}: {raw} ({decision:?})",
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn adapted_http_error_reuses_one_json_parse_across_encodings_and_sizes() {
        use crate::proxy::{
            codex_turn_recovery::{take_final_http_json_parse_work_for_test, RecoveryDecision},
            hyper_client::ProxyResponse,
        };
        use std::io::Write;

        let ctx = codex_error_test_context().await;
        let status = StatusCode::SERVICE_UNAVAILABLE;
        for padding in [0, super::MAX_RECOVERY_BODY_BYTES / 2] {
            for compressed in [false, true] {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/json".parse().unwrap());
                let mut body = vec![b' '; padding];
                body.extend_from_slice(
                    br#"{"error":{"message":"Request failed","retryable":false}}"#,
                );
                let decoded_len = body.len();
                if compressed {
                    let mut encoder =
                        flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                    encoder.write_all(&body).unwrap();
                    body = encoder.finish().unwrap();
                    headers.insert("content-encoding", "gzip".parse().unwrap());
                }
                headers.insert("content-length", body.len().to_string().parse().unwrap());

                let body = Bytes::from(body);
                for _ in 0..3 {
                    take_final_http_json_parse_work_for_test();
                    let upstream = ProxyResponse::buffered(status, headers.clone(), body.clone());
                    let mut decision = None;
                    let response = super::handle_codex_chat_error_response(
                        upstream,
                        &ctx,
                        status,
                        Some(&mut decision),
                    )
                    .await
                    .unwrap();
                    assert_eq!(response.status(), status);
                    assert_eq!(decision, Some(RecoveryDecision::Manual));
                    assert_eq!(
                        take_final_http_json_parse_work_for_test(),
                        (1, decoded_len),
                        "compressed={compressed}, padding={padding}",
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn adapted_http_error_needs_complete_bounded_evidence() {
        use crate::proxy::{
            codex_turn_recovery::{
                proxy_usage_limit_turns, recovery_reserved_for_test, RecoveryDecision,
            },
            hyper_client::ProxyResponse,
            response_grace::RESPONSE_PENDING_GRACE,
        };

        let mut ctx = codex_error_test_context().await;
        ctx.app_config.auto_failover_enabled = true;
        ctx.app_config.non_streaming_timeout = 1;
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let complete_json = Bytes::from_static(br#"{"error":{"message":"Request failed"}}"#);
        for kind in ["over limit", "incomplete", "body read error", "timeout"] {
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "application/json".parse().unwrap());
            let response = match kind {
                "over limit" => {
                    let mut large = vec![b' '; super::MAX_RECOVERY_BODY_BYTES];
                    large.extend_from_slice(&complete_json);
                    ProxyResponse::buffered(status, headers, Bytes::from(large))
                }
                "incomplete" => {
                    headers.insert(
                        "content-length",
                        (complete_json.len() + 1).to_string().parse().unwrap(),
                    );
                    ProxyResponse::streamed(
                        status,
                        headers,
                        futures::stream::iter([Ok(complete_json.clone())]),
                    )
                }
                "body read error" => ProxyResponse::streamed(
                    status,
                    headers,
                    futures::stream::iter([
                        Ok(complete_json.clone()),
                        Err(std::io::Error::other("fixture response body read failed")),
                    ]),
                ),
                "timeout" => ProxyResponse::streamed(
                    status,
                    headers,
                    futures::stream::iter([Ok(complete_json.clone())])
                        .chain(futures::stream::pending()),
                ),
                _ => unreachable!(),
            };
            let mut context = final_recovery_context("unreadable-adapted-http-error");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let tracking = track_turn(&context);
            let mut decision = None;
            let result = tokio::time::timeout(
                RESPONSE_PENDING_GRACE + std::time::Duration::from_secs(2),
                super::handle_codex_chat_error_response(
                    response,
                    &ctx,
                    status,
                    Some(&mut decision),
                ),
            )
            .await
            .expect("adapter must enforce the normal response-body deadline");
            assert_eq!(decision, Some(RecoveryDecision::Ignore), "{kind}");
            let result =
                super::finalize_aggressive_recovery(result, Some(context.clone()), decision);
            tracking.hand_off_to_stream();
            if matches!(kind, "body read error" | "timeout") {
                assert!(
                    matches!(result, Err(ProxyError::ResponsePending(_))),
                    "{kind}"
                );
            } else {
                assert_eq!(result.unwrap().status(), status, "{kind}");
            }
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        }
    }

    #[test]
    fn only_winning_messages_provider_reads_original_responses_history_input() {
        let provider = |format: &str| {
            Provider::with_id(
                format.to_string(),
                format.to_string(),
                json!({ "apiFormat": format }),
                None,
            )
        };
        let native = provider("openai_responses");
        let messages = provider("openai_messages");
        for (endpoint, size) in [("/v1/responses", 1), ("/responses/compact", 8192)] {
            let original = || {
                json!({
                    "model": "role-selected-by-client",
                    "input": vec![json!({"role": "user", "content": "original input"}); size],
                    "tools": [{"type": "web_search"}]
                })
            };
            for _ in 0..3 {
                assert!(
                    super::codex_messages_history_request(&native, endpoint, original()).is_none()
                );
            }
            let original = original();
            let original_input = original["input"].as_array().unwrap().as_ptr();
            let captured =
                super::codex_messages_history_request(&messages, endpoint, original).unwrap();
            let captured_input = captured["input"].as_array().unwrap();
            assert_eq!(captured_input.as_ptr(), original_input);
            assert_eq!(captured_input.len(), size);
            assert_eq!(captured_input[0]["content"], "original input");
            assert_eq!(captured.as_object().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn messages_response_stream_shares_payload_with_usage_and_history() {
        let request = json!({"input":[{"type":"message","role":"user",
            "content":[{"type":"input_text","text":"Check status"}]}]});
        let completed = json!({
            "type":"response.completed",
            "response":{
                "id":"resp_messages",
                "status":"completed",
                "usage":{"input_tokens":21,"output_tokens":5},
                "output":[{"type":"function_call","call_id":"call_status",
                    "name":"get_status","arguments":"{}"}]
            }
        });
        let wire = format!("event: response.completed\r\ndata: {completed}\r\n\r\n");
        for logging in [false, true] {
            let history = std::sync::Arc::new(
                super::super::providers::codex_chat_history::CodexChatHistoryStore::default(),
            );
            let captured = std::sync::Arc::new(std::sync::Mutex::new(None));
            let collector = logging.then(|| {
                let captured = captured.clone();
                super::SseUsageCollector::new(std::time::Instant::now(), None, move |events, _| {
                    *captured.lock().unwrap() = Some(events);
                })
            });
            let chunks = wire
                .as_bytes()
                .chunks(1)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();
            let frames = super::create_resilient_responses_sse_frames(
                Box::pin(futures::stream::iter(chunks)),
                Some(200),
                None,
                None,
                true,
                logging,
            );
            let observed = super::observe_codex_messages_responses(
                frames,
                history.clone(),
                request.clone(),
                Some("legacy".to_string()),
                collector.clone(),
            )
            .collect::<Vec<_>>()
            .await;
            assert_eq!(observed.len(), 1);
            assert_eq!(observed[0].as_ref().unwrap().as_ref(), wire.as_bytes());

            let mut follow_up = json!({"previous_response_id":"resp_messages","input":[
                {"type":"function_call_output","call_id":"call_status","output":"ok"}]});
            assert_eq!(history.enrich_request(&mut follow_up).await, 2);
            assert_eq!(follow_up["input"][0], request["input"][0]);
            assert_eq!(follow_up["input"][1]["call_id"], "call_status");
            if let Some(collector) = collector {
                collector.finish().await;
                assert_eq!(
                    captured.lock().unwrap().as_deref(),
                    Some(std::slice::from_ref(&completed))
                );
            } else {
                assert!(captured.lock().unwrap().is_none());
            }
        }
    }

    fn parse_responses_sse_events(text: &str) -> Vec<(String, Value)> {
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .filter_map(|block| {
                let mut event = None;
                let mut data = None;
                for line in block.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        event = Some(value.to_string());
                    }
                    if let Some(value) = line.strip_prefix("data: ") {
                        data = Some(value.to_string());
                    }
                }
                let event = event?;
                let payload: Value = serde_json::from_str(&data?).ok()?;
                Some((event, payload))
            })
            .collect()
    }

    fn verified_qwen_chat_profile(db: &Database) -> Provider {
        let provider = Provider {
            id: "qwen-provider".to_string(),
            name: "Qwen Chat".to_string(),
            settings_config: json!({
                "auth": {"OPENAI_API_KEY": "probe-secret"},
                "config": "model = \"qwen-mapped\"\nbase_url = \"https://qwen.example/v1\"\nwire_api = \"chat\"\n",
                "base_url": "https://qwen.example/v1"
            }),
            website_url: None,
            category: Some("codex".to_string()),
            created_at: None,
            sort_index: None,
            notes: None,
            meta: None,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };
        let target = qwen_chat_profile_target(&provider);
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

    fn qwen_chat_profile_target(provider: &Provider) -> ProbeTargetKey {
        compile_provider_probe_candidate_for_model(
            provider,
            "qwen-public".to_string(),
            "qwen-mapped".to_string(),
        )
        .expect("compile profile Provider policy")
        .target_key(TransportKind::OpenAiChat)
        .expect("profile target")
    }

    #[tokio::test]
    async fn ordinary_streaming_wiring_uses_verified_raw_reasoning_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Inspect route.\"}}]}\n\ndata: {\"id\":\"chatcmpl_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let bytes = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            std::sync::Arc::new(db),
            200,
        )
        .map(|item| item.expect("converted SSE"))
        .collect::<Vec<_>>()
        .await;
        let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

        assert!(response.contains("event: response.reasoning_text.delta"));
        assert!(!response.contains("event: response.reasoning_summary_text.delta"));
        assert!(response.contains("Visible answer."));
    }

    #[tokio::test]
    async fn streaming_wiring_never_manufactures_summary_from_verified_raw_reasoning() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_desktop_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Inspect route.\"}}]}\n\ndata: {\"id\":\"chatcmpl_desktop_projection\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let bytes = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            std::sync::Arc::new(db),
            200,
        )
        .map(|item| item.expect("converted SSE"))
        .collect::<Vec<_>>()
        .await;
        let response = String::from_utf8(bytes.concat()).expect("UTF-8 SSE");

        assert!(response.contains("event: response.reasoning_text.delta"));
        assert!(!response.contains("event: response.reasoning_summary_text.delta"));
        assert!(response.contains("Visible answer."));
    }

    #[test]
    fn ordinary_non_streaming_wiring_uses_verified_raw_reasoning_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_projection",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Inspect route.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            200,
        )
        .expect("converted response");

        assert_eq!(
            response["output"][0]["content"][0]["type"],
            "reasoning_text"
        );
        assert_eq!(response["output"][0]["summary"], json!([]));
        assert_eq!(
            response["output"][1]["content"][0]["text"],
            "Visible answer."
        );
    }

    #[test]
    fn non_streaming_wiring_never_manufactures_summary_from_verified_raw_reasoning() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_desktop_projection",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "Inspect route.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            200,
        )
        .expect("converted response");

        assert_eq!(response["output"][0]["summary"], json!([]));
        assert_eq!(
            response["output"][0]["content"][0]["type"],
            "reasoning_text"
        );
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "Inspect route."
        );
    }

    #[test]
    fn non_streaming_runtime_reasoning_source_drift_expires_profile_before_projection() {
        let db = Database::memory().expect("memory database");
        let provider = verified_qwen_chat_profile(&db);
        let response = chat_completion_to_response_from_verified_profile(
            json!({
                "id": "chatcmpl_projection_drift",
                "model": "qwen-mapped",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning": "Changed field.",
                        "content": "Visible answer."
                    },
                    "finish_reason": "stop"
                }]
            }),
            &super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            &db,
            150,
        )
        .expect("converted response");

        assert_eq!(response["output"].as_array().unwrap().len(), 1);
        assert_eq!(response["output"][0]["type"], "message");
        let target = qwen_chat_profile_target(&provider);
        assert_eq!(
            db.get_protocol_compatibility_result(&target)
                .unwrap()
                .unwrap()
                .expires_at,
            149
        );
    }

    #[tokio::test]
    async fn streaming_runtime_reasoning_source_drift_expires_profile_after_stream() {
        let db = std::sync::Arc::new(Database::memory().expect("memory database"));
        let provider = verified_qwen_chat_profile(db.as_ref());
        let upstream = futures::stream::iter(vec![Ok::<_, std::io::Error>(Bytes::from_static(
            b"data: {\"id\":\"chatcmpl_projection_drift\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"reasoning\":\"Changed field.\"}}]}\n\ndata: {\"id\":\"chatcmpl_projection_drift\",\"model\":\"qwen-mapped\",\"choices\":[{\"delta\":{\"content\":\"Visible answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))]);

        let _ = create_codex_chat_sse_stream_from_verified_profile(
            upstream,
            super::transform_codex_chat::CodexToolContext::default(),
            &provider,
            "qwen-public",
            "qwen-mapped",
            db.clone(),
            150,
        )
        .collect::<Vec<_>>()
        .await;

        let target = qwen_chat_profile_target(&provider);
        assert_eq!(
            db.get_protocol_compatibility_result(&target)
                .unwrap()
                .unwrap()
                .expires_at,
            149
        );
    }

    #[tokio::test]
    async fn native_responses_sniffing_preserves_json_and_non_success_bodies() {
        use std::time::Duration;
        let pending = br#"{"error":{"code":"response_pending"}}"#;
        let stream = b"event: response.created\ndata: {}\n\n";
        for (status, wants_stream, mime, wire, expected_mime) in [
            (
                StatusCode::OK,
                true,
                Some("Application/Problem+JSON; charset=utf-8"),
                pending.as_slice(),
                Some("Application/Problem+JSON; charset=utf-8"),
            ),
            (
                StatusCode::OK,
                true,
                None,
                pending.as_slice(),
                Some("application/json"),
            ),
            (StatusCode::OK, false, None, stream.as_slice(), None),
            (
                StatusCode::BAD_GATEWAY,
                true,
                Some("application/json"),
                stream.as_slice(),
                Some("application/json"),
            ),
            (
                StatusCode::BAD_GATEWAY,
                true,
                Some("text/event-stream"),
                stream.as_slice(),
                Some("text/event-stream"),
            ),
            (
                StatusCode::NO_CONTENT,
                true,
                Some("text/event-stream"),
                b"".as_slice(),
                Some("text/event-stream"),
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-request-id", HeaderValue::from_static("preserved"));
            headers.insert(
                "content-length",
                HeaderValue::from_str(&wire.len().to_string()).unwrap(),
            );
            if let Some(mime) = mime {
                headers.insert("content-type", HeaderValue::from_static(mime));
            }
            let response = super::ProxyResponse::streamed(
                status,
                headers,
                futures::stream::iter(fragmented_response_bytes(Bytes::from_static(wire))),
            );
            let (response, is_sse) = super::prepare_native_codex_responses_stream(
                response,
                wants_stream,
                super::StreamingTimeoutConfig {
                    first_byte_timeout: 10,
                    idle_timeout: 10,
                },
            )
            .await;
            assert!(!is_sse);
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok()),
                expected_mime
            );
            assert_eq!(response.headers()["x-request-id"], "preserved");
            assert_eq!(response.headers()["content-length"], wire.len().to_string());
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), response.bytes_with_limit(512))
                    .await
                    .unwrap()
                    .unwrap(),
                wire
            );
        }
    }

    fn fragmented_response_bytes(
        bytes: Bytes,
    ) -> impl Iterator<Item = Result<Bytes, std::io::Error>> + Send + 'static {
        (0..bytes.len()).map(move |index| Ok(bytes.slice(index..index + 1)))
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_sniffing_never_turns_stalled_or_ambiguous_prefix_into_sse() {
        use futures::StreamExt;
        use std::time::Duration;
        let timeouts = super::StreamingTimeoutConfig {
            first_byte_timeout: 7,
            idle_timeout: 3,
        };
        let start = tokio::time::Instant::now();
        let prefix = Bytes::from_static(b"ev");
        let stalled = super::ProxyResponse::streamed(
            StatusCode::OK,
            HeaderMap::new(),
            futures::stream::iter([Ok(prefix.clone())]).chain(futures::stream::pending()),
        );
        let (response, is_sse) =
            super::prepare_native_codex_responses_stream(stalled, true, timeouts).await;
        assert!(!is_sse);
        assert_eq!(start.elapsed(), Duration::from_secs(3));
        let mut body = Box::pin(response.bytes_stream());
        assert_eq!(body.next().await.unwrap().unwrap(), prefix);
        assert_eq!(
            body.next().await.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(body.next().await.is_none());

        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for input_size in [256, 256 * 1024] {
            let prefetched = Bytes::from(vec![b' '; input_size]);
            let polls = Arc::new(AtomicUsize::new(0));
            let stream_polls = polls.clone();
            let stream = futures::stream::iter([
                Ok(prefetched.clone()),
                Ok(Bytes::from_static(b"event: late\n\n")),
            ])
            .inspect(move |_| {
                stream_polls.fetch_add(1, Ordering::Relaxed);
            });
            let response = super::ProxyResponse::streamed(StatusCode::OK, HeaderMap::new(), stream);
            let (response, is_sse) =
                super::prepare_native_codex_responses_stream(response, true, timeouts).await;
            assert!(!is_sse);
            assert!(response.headers().get("content-type").is_none());
            assert_eq!(
                polls.load(Ordering::Relaxed),
                1,
                "do not read the tail to guess framing"
            );
            let mut body = Box::pin(response.bytes_stream());
            assert_eq!(body.next().await.unwrap().unwrap(), prefetched);
            assert_eq!(body.next().await.unwrap().unwrap(), &b"event: late\n\n"[..]);
            assert!(body.next().await.is_none());
            assert_eq!(
                polls.load(Ordering::Relaxed),
                2,
                "forward retained chunks only once"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rebuilt_native_responses_stream_drops_original_content_length_after_replay() {
        use crate::proxy::{
            hyper_client::ProxyResponse,
            providers::streaming_retry::{
                create_resilient_responses_sse_stream_with_context, StreamReconnector,
            },
        };
        let initial = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_initial\",\"status\":\"in_progress\"}}\n\n",
        );
        let replay = Bytes::from_static(concat!(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_replay\",\"status\":\"in_progress\"}}\n\n",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        ).as_bytes());
        let replay_for_connect = replay.clone();
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                let bytes = replay_for_connect.clone();
                Box::pin(async move {
                    Ok(ProxyResponse::buffered(
                        StatusCode::OK,
                        HeaderMap::new(),
                        bytes,
                    ))
                })
            }),
            std::time::Duration::from_secs(1),
        )
        .with_max_retries(1);
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert("content-length", initial.len().into());
        headers.insert("x-request-id", HeaderValue::from_static("preserved"));
        let initial_length = initial.len();
        let stream = create_resilient_responses_sse_stream_with_context(
            Box::pin(futures::stream::iter([Ok(initial)])),
            Some(reconnector),
            None,
            false,
        );
        let response = super::rebuilt_codex_responses_stream(StatusCode::OK, headers, stream);
        assert_eq!(response.status(), StatusCode::OK);
        let response_headers = response.headers().clone();
        let body = response.bytes_with_limit(4096).await.unwrap();
        assert!(body.len() > initial_length);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("recovered"), "{text}");
        assert!(text.contains("event: response.completed"), "{text}");
        assert_eq!(response_headers["content-type"], "text/event-stream");
        assert_eq!(response_headers["x-request-id"], "preserved");
        assert!(!response_headers.contains_key("content-length"));
    }

    #[tokio::test(start_paused = true)]
    async fn native_responses_ribbon_waits_for_stream_replay_and_main_chat_confirmation() {
        use crate::{
            codex_desktop::NativeUsageLimitSnapshot,
            proxy::{
                codex_turn_recovery::{
                    mark_turn_completed, proxy_usage_limit_turns,
                    replace_native_usage_limit_candidates, ribbon_candidate_for_test,
                },
                hyper_client::ProxyResponse,
                providers::streaming_retry::StreamReconnector,
            },
        };
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };
        use tokio::sync::Notify;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = RequestContext::new_with_provider(
            &state,
            &json!({"model": "native-model", "stream": true}),
            &HeaderMap::new(),
            AppType::Codex,
            "Codex",
            "codex",
            Provider::with_id(
                "native-replay".into(),
                "Test Provider".into(),
                json!({}),
                None,
            ),
        )
        .await
        .expect("Codex request context");
        #[derive(Clone, Copy, Debug)]
        enum Handler {
            Native,
            Messages,
            Xai,
        }
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        enum Replay {
            Completed,
            Failed,
            Pending,
        }
        let mut canonical_wire_bytes = HashMap::new();
        for (content_type, replay, handler) in [
            Some("text/event-stream"),
            None,
            Some("application/octet-stream"),
            Some("application/json"),
        ]
        .into_iter()
        .flat_map(|content_type| {
            [Replay::Completed, Replay::Failed, Replay::Pending]
                .map(|replay| (content_type, replay))
        })
        .flat_map(|(content_type, replay)| {
            [Handler::Native, Handler::Messages, Handler::Xai]
                .map(|handler| (content_type, replay, handler))
        }) {
            let mut context = final_recovery_context("native-replay-fence");
            let exact_turn = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(exact_turn.clone());
            // Safe still retries the request, but never starts another turn
            // automatically. A proven stop is actionable through the ribbon.
            context.max_recoveries = 0;
            let thread_id = &context.desktop_thread_id;
            let exact_native_turn: crate::proxy::codex_turn_recovery::ObservedUsageLimitTurn =
                serde_json::from_value(json!({
                    "threadId": thread_id,
                    "turnId": exact_turn,
                    "model": context.desktop_model,
                    "observedAtMs": context.observed_at_ms,
                }))
                .unwrap();
            let proxy_candidates = || {
                proxy_usage_limit_turns()
                    .into_iter()
                    .filter(|candidate| &candidate.thread_id == thread_id)
                    .collect::<Vec<_>>()
            };

            let reconnect_started = Arc::new(Notify::new());
            let release_reconnect = Arc::new(Notify::new());
            let reconnect_calls = Arc::new(AtomicUsize::new(0));
            let reconnector = StreamReconnector::new(
                Box::new({
                    let reconnect_started = reconnect_started.clone();
                    let release_reconnect = release_reconnect.clone();
                    let reconnect_calls = reconnect_calls.clone();
                    move || {
                        let reconnect_started = reconnect_started.clone();
                        let release_reconnect = release_reconnect.clone();
                        let reconnect_calls = reconnect_calls.clone();
                        Box::pin(async move {
                            reconnect_calls.fetch_add(1, Ordering::Relaxed);
                            reconnect_started.notify_one();
                            release_reconnect.notified().await;
                            let bytes = Bytes::from_static(match replay {
                                Replay::Completed => concat!(
                                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"replayed\"}\n\n",
                                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                                ).as_bytes(),
                                Replay::Failed => b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"stream_error\",\"message\":\"fixture transport failure\"}}}\n\n",
                                Replay::Pending => br#"{"error":{"code":"response_pending"}}"#,
                            });
                            let mut replay_headers = HeaderMap::new();
                            // A genuinely streaming replay can be mislabeled too.
                            replay_headers.insert("content-type", HeaderValue::from_static("application/json"));
                            Ok(ProxyResponse::streamed(StatusCode::OK, replay_headers, futures::stream::iter(fragmented_response_bytes(bytes))))
                        })
                    }
                }),
                Duration::ZERO,
            )
            .with_max_retries(1);
            let initial = Bytes::from_static(b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_initial\",\"status\":\"in_progress\"}}\n\n");
            let mut headers = HeaderMap::new();
            if let Some(content_type) = content_type {
                headers.insert("content-type", HeaderValue::from_static(content_type));
            }
            headers.insert("x-request-id", HeaderValue::from_static("unmodified"));
            headers.insert(
                "content-length",
                HeaderValue::from_str(&initial.len().to_string()).unwrap(),
            );
            let mut expected_headers = headers.clone();
            expected_headers.insert(
                "content-type",
                HeaderValue::from_static("text/event-stream"),
            );
            expected_headers.remove("content-length");
            let upstream = super::CodexTransformUpstream {
                response: ProxyResponse::streamed(
                    StatusCode::OK,
                    headers,
                    futures::stream::iter(fragmented_response_bytes(initial)),
                ),
                stream_reconnect: Some(reconnector),
            };
            let response = tokio::time::timeout(Duration::from_secs(60), async {
                match handler {
                    Handler::Native => {
                        super::handle_native_codex_responses(
                            upstream, &ctx, &state, true, None, false,
                        )
                        .await
                    }
                    Handler::Messages => {
                        super::handle_codex_messages_responses(
                            upstream,
                            &ctx,
                            &state,
                            true,
                            None,
                            json!({"input": "fixture"}),
                        )
                        .await
                    }
                    Handler::Xai => {
                        super::handle_codex_xai_native_responses_rewrite(
                            upstream,
                            &ctx,
                            &state,
                            true,
                            None,
                            super::NativeResponsesTools {
                                tool_context: Default::default(),
                                namespace_map: HashMap::new(),
                            },
                        )
                        .await
                    }
                }
            })
            .await
            .expect("a streaming handler must return before retry settles")
            .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(response.headers(), &expected_headers);
            let body =
                tokio::spawn(
                    async move { response.into_body().collect().await.unwrap().to_bytes() },
                );
            tokio::time::timeout(Duration::from_secs(60), reconnect_started.notified())
                .await
                .expect("stream retry should start before any failure can be published");
            assert!(proxy_candidates().is_empty());
            // An early/stale local failure from the same session must not
            // clear the live retry fence or show up as a native-only action.
            replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                candidates: vec![exact_native_turn.clone()],
                ..Default::default()
            }));
            assert!(proxy_candidates().is_empty());
            assert!(ribbon_candidate_for_test(thread_id).is_none());

            release_reconnect.notify_one();
            let bytes = body.await.unwrap();
            if content_type == Some("text/event-stream") && matches!(handler, Handler::Native) {
                canonical_wire_bytes.insert(replay, bytes.clone());
            } else {
                assert_eq!(
                    &bytes, &canonical_wire_bytes[&replay],
                    "{handler:?} {content_type:?} {replay:?}"
                );
            }
            let text = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(reconnect_calls.load(Ordering::Relaxed), 1);
            let observations = proxy_candidates();
            if replay == Replay::Completed {
                assert!(text.contains("replayed"), "{text}");
                assert!(text.contains("event: response.completed"), "{text}");
                assert!(observations.is_empty());
                assert!(ribbon_candidate_for_test(thread_id).is_none());
            } else if replay == Replay::Pending {
                assert!(text.contains("response_pending"), "{text}");
                assert!(observations.is_empty());
                replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                    main_chat_proxy_turns: vec![exact_native_turn.clone()],
                    ..Default::default()
                }));
                assert!(ribbon_candidate_for_test(thread_id).is_none());
            } else {
                assert!(text.contains("event: response.failed"), "{text}");
                assert!(text.contains("stream_error"), "{text}");
                assert!(ribbon_candidate_for_test(thread_id).is_none());
                let [observation] = &observations[..] else {
                    panic!("exactly one exhausted request should need local confirmation: {observations:?}");
                };
                assert_eq!(observation.turn_id, exact_turn);
                for _ in 0..2 {
                    replace_native_usage_limit_candidates(Some(NativeUsageLimitSnapshot {
                        main_chat_proxy_turns: vec![exact_native_turn.clone()],
                        ..Default::default()
                    }));
                    assert_eq!(
                        ribbon_candidate_for_test(thread_id).as_ref(),
                        Some(observation)
                    );
                    assert_eq!(proxy_candidates(), observations);
                }
            }
            mark_turn_completed(thread_id);
        }
    }

    #[test]
    fn codex_catalog_models_response_keeps_catalog_and_openai_data() {
        let response = codex_catalog_models_response(json!({
            "models": [
                { "slug": "qwen3.6", "display_name": "Qwen 3.6", "context_window": 262144, "upstreamModel": "qwen3.6-upstream" },
                { "model": "deepseek-v4-flash", "display_name": "DeepSeek V4 Flash", "contextWindow": 1000000 },
                { "model": "disabled-model", "enabled": false },
                { "slug": "qwen3.6", "display_name": "duplicate" }
            ]
        }));

        assert_eq!(response["object"], "list");
        assert!(
            response["models"].as_array().is_some(),
            "raw Codex CLI catalog shape must remain present"
        );
        let raw_ids: Vec<_> = response["models"]
            .as_array()
            .expect("raw catalog models array")
            .iter()
            .filter_map(|model| {
                model
                    .get("model")
                    .or_else(|| model.get("slug"))
                    .and_then(|id| id.as_str())
            })
            .collect();
        assert_eq!(raw_ids, vec!["qwen3.6", "deepseek-v4-flash", "qwen3.6"]);
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("OpenAI data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();
        assert_eq!(ids, vec!["deepseek-v4-flash", "qwen3.6"]);
        let qwen = response["data"]
            .as_array()
            .expect("OpenAI data array")
            .iter()
            .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("qwen3.6"))
            .expect("qwen model entry");
        assert_eq!(
            qwen.get("context_window").and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("max_context_window")
                .and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("contextWindow").and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("maxContextWindow")
                .and_then(|value| value.as_u64()),
            Some(262_144)
        );
        assert_eq!(
            qwen.get("display_name").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert_eq!(
            qwen.get("displayName").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert_eq!(
            qwen.get("name").and_then(|value| value.as_str()),
            Some("Qwen 3.6")
        );
        assert!(
            qwen.get("upstreamModel").is_none(),
            "OpenAI-compatible data[] entries must not expose private upstream model aliases"
        );
        assert!(
            qwen.get("upstream_model").is_none(),
            "OpenAI-compatible data[] entries must not expose private upstream model aliases"
        );
    }

    #[test]
    fn unknown_model_error_attribution_uses_official_raw_route_not_default_route() {
        let provider = Provider::with_id(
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
                            "match": { "models": ["gpt-5.6-sol"] },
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
            }),
            None,
        );

        let official = resolve_forward_error_route_provider(&provider, "unknown")
            .expect("unknown GPT-Live endpoint should attribute to official");
        assert_eq!(official.settings_config["codexResolvedRouteId"], "official");

        let deepseek = resolve_forward_error_route_provider(&provider, "deepseek-v4-flash")
            .expect("explicit third-party model should keep model attribution");
        assert_eq!(deepseek.settings_config["codexResolvedRouteId"], "deepseek");
    }

    #[test]
    fn body_looks_like_sse_detects_unlabeled_sse_prefixes() {
        assert!(body_looks_like_sse("data: {\"id\":\"1\"}\n\n"));
        assert!(body_looks_like_sse("event: message\ndata: {}\n\n"));
        // SSE 规范的另两种字段行也可能打头
        assert!(body_looks_like_sse("id: 1\ndata: {}\n\n"));
        assert!(body_looks_like_sse("retry: 3000\ndata: {}\n\n"));
        // OpenRouter 会在流前发注释行
        assert!(body_looks_like_sse(
            ": OPENROUTER PROCESSING\n\ndata: {}\n\n"
        ));
        // BOM + 前导空白
        assert!(body_looks_like_sse("\u{feff}\n  data: {}\n\n"));
        // HTML 拦截页与普通文本不应误判为 SSE
        assert!(!body_looks_like_sse("<html><body>blocked</body></html>"));
        assert!(!body_looks_like_sse("Bad Gateway"));
        assert!(!body_looks_like_sse(""));
    }

    #[test]
    fn upstream_body_parse_error_carries_field_diagnostics() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("content-type", "text/html".parse().unwrap());
        headers.insert("content-encoding", "gzip".parse().unwrap());
        let parse_err = serde_json::from_str::<serde_json::Value>("<html>").unwrap_err();

        let err = upstream_body_parse_error(
            "Failed to parse upstream response",
            &parse_err,
            &headers,
            "<html>\nblocked</html>",
        );

        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("content-type: text/html"), "{msg}");
                assert!(msg.contains("content-encoding: gzip"), "{msg}");
                assert!(msg.contains("body-bytes: 21"), "{msg}");
                assert!(msg.contains("body-kind: html"), "{msg}");
                assert!(!msg.contains("blocked"), "{msg}");
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn upstream_body_parse_error_marks_missing_headers() {
        let headers = axum::http::HeaderMap::new();
        let parse_err = serde_json::from_str::<serde_json::Value>("data:").unwrap_err();

        let err = upstream_body_parse_error("x", &parse_err, &headers, "data: oops");

        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("content-type: <none>"), "{msg}");
                assert!(msg.contains("content-encoding: <none>"), "{msg}");
                assert!(msg.contains("body-kind: sse"), "{msg}");
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn body_diagnostics_classifies_without_exposing_content() {
        assert_eq!(classify_body_for_diagnostics(""), "empty");
        assert_eq!(classify_body_for_diagnostics("  <HTML>blocked"), "html");
        assert_eq!(classify_body_for_diagnostics("data: {}\n\n"), "sse");
        assert_eq!(classify_body_for_diagnostics("{\"ok\":true}"), "json-like");
        assert_eq!(
            classify_body_for_diagnostics("decoded\u{fffd}payload"),
            "binary-or-encoded"
        );
        assert_eq!(classify_body_for_diagnostics("Bad Gateway"), "text");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_alias() {
        // OpenRouter/Kimi 用 reasoning（字符串），部分网关用对象形态
        let sse = "data: {\"id\":\"c1\",\"model\":\"kimi-k2.6\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"think\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":{\"content\":\"ing\"},\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_details() {
        // MiMo/OpenRouter 等只发 reasoning_details（数组形态）的 provider，
        // 经公共提取器兜底，不能丢思考内容
        let sse = "data: {\"id\":\"c1\",\"model\":\"mimo\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think\"}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"ing\"}],\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn responses_sse_to_response_value_handles_missing_trailing_blank_line() {
        // 错标 SSE 兜底/非规范上游：最后的 response.completed 后没有空行分隔
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_tail\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_tail");
    }

    #[test]
    fn responses_sse_to_response_value_ignores_truncated_trailing_block() {
        // 截断的残余尾块不能破坏已聚合好的完整响应（codex_oauth 路径复用本函数）
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\
\n\
event: response.extra\n\
data: {\"type\":\"resp";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_ok");
    }

    #[test]
    fn chat_sse_to_response_value_skips_azure_placeholder_envelope() {
        // Azure content-filter 前置块带 ""/0 占位，不能冻结 envelope 字段
        let sse = "data: {\"id\":\"\",\"model\":\"\",\"created\":0,\"object\":\"\",\"choices\":[],\"prompt_filter_results\":[]}\n\n\
data: {\"id\":\"chatcmpl-real\",\"model\":\"gpt-5.4\",\"created\":42,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "chatcmpl-real");
        assert_eq!(response["model"], "gpt-5.4");
        assert_eq!(response["created"], 42);
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_null_error_field() {
        // one-api 系网关每个 chunk 都带 "error": null，不能误判为上游错误
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_first_finish_reason_wins() {
        // kimi-k2.6 等会在 tool_use 后再发带 finish_reason 的尾块，
        // 尾块 "stop" 不能覆盖先到的 "tool_calls"（对齐 streaming.rs first-wins）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn chat_sse_to_response_value_unwraps_message_shaped_fake_stream() {
        // 假流式中转把完整 chat.completion 包成单个 SSE 事件（message 而非 delta）
        let sse = "data: {\"id\":\"c1\",\"object\":\"chat.completion\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"full answer\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "full answer");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_message_snapshot_overrides_deltas() {
        // 混合形态：先发增量再发完整 message 快照时，快照覆盖增量（防双计）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"full\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "full");
    }

    #[test]
    fn chat_sse_to_response_value_backfills_sparse_tool_call_ids() {
        // index 空洞的空壳被丢弃；缺 id 的按原始 index 回填 tool_call_{idx}
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"name\":\"f2\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        let tool_calls = response["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(tool_calls.len(), 1, "index 0 的空壳应被丢弃");
        assert_eq!(tool_calls[0]["id"], "tool_call_1");
        assert_eq!(tool_calls[0]["function"]["name"], "f2");
    }

    #[test]
    fn chat_sse_to_response_value_strips_bom_before_parsing() {
        // 嗅探器接受 BOM，块解析也必须剥掉它，否则首个 data 行静默丢失
        let sse = "\u{feff}data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_aggregates_text_finish_reason_and_usage() {
        let sse = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":123,\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2,\"total_tokens\":12}}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "chatcmpl-1");
        assert_eq!(response["object"], "chat.completion");
        assert_eq!(response["model"], "gpt-5.4");
        assert_eq!(response["choices"][0]["message"]["role"], "assistant");
        assert_eq!(response["choices"][0]["message"]["content"], "Hello");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
        assert_eq!(response["usage"]["prompt_tokens"], 10);
    }

    #[test]
    fn chat_sse_to_response_value_merges_tool_call_argument_fragments() {
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"city\\\":\"}}]},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"SF\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        let tool_call = &response["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tool_call["id"], "call_1");
        assert_eq!(tool_call["function"]["name"], "get_weather");
        assert_eq!(tool_call["function"]["arguments"], "{\"city\":\"SF\"}");
        assert_eq!(response["choices"][0]["finish_reason"], "tool_calls");
    }

    #[test]
    fn chat_sse_to_response_value_collects_reasoning_content() {
        let sse = "data: {\"id\":\"c1\",\"model\":\"deepseek-r2\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"think\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(
            response["choices"][0]["message"]["reasoning_content"],
            "thinking"
        );
        assert_eq!(response["choices"][0]["message"]["content"], "ok");
    }

    #[test]
    fn chat_sse_to_response_value_handles_missing_trailing_blank_line() {
        // 非规范上游/半截流：最后一个事件后没有空行分隔
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_handles_crlf_delimiters() {
        // 真实 HTTP SSE 按规范使用 \r\n\r\n 分隔事件
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\r\n\
\r\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\r\n\
\r\n\
data: [DONE]\r\n\
\r\n";

        let response = chat_sse_to_response_value(sse).unwrap();

        assert_eq!(response["choices"][0]["message"]["content"], "hi");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_propagates_upstream_error_event() {
        let sse = "data: {\"error\":{\"message\":\"rate limited by gateway\",\"code\":429}}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("rate limited by gateway")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_rejects_truncated_stream() {
        // 只有内容增量、无 finish_reason 也无 [DONE]：close-delimited 截断不可
        // 在字节层检测，必须按截断报错而非静默返回半截内容
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"par\"},\"finish_reason\":null}]}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("truncated")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_terminal_semantics_rejects_done_without_finish_reason() {
        // [DONE] 只证明 SSE 传输关闭，不能替代模型的 finish_reason。
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n\
data: [DONE]\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();

        assert!(matches!(err, ProxyError::TransformError(_)));
        assert!(err.to_string().contains("finish_reason"));
    }

    #[test]
    fn chat_sse_to_response_value_rejects_stream_without_chunks() {
        let err = chat_sse_to_response_value(": keepalive\n\ndata: [DONE]\n\n").unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("No chat completion choices"))
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_rejects_choiceless_stream_despite_done() {
        // metadata/usage-only chunk + [DONE]、全程无 choice payload：
        // 不能凭 [DONE] 包装成空内容假成功（saw_choice 必须以 choice 为证据）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":0,\"total_tokens\":1}}\n\n\
data: [DONE]\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("No chat completion choices"), "{msg}")
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_huge_tool_call_index_does_not_oom() {
        // C1：上游可控的巨大 index 不得 densify 数组（旧实现会 OOM 整个进程）；
        // BTreeMap 只占一个槽，且原始 index 用于回填合成 id
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":4000000000,\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let tool_calls = response["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0]["id"], "tool_call_4000000000");
        assert_eq!(tool_calls[0]["function"]["name"], "f");
    }

    #[test]
    fn chat_sse_to_response_value_empty_delta_falls_back_to_message_snapshot() {
        // C3：同一 choice 同时带空 delta:{} 与完整 message 快照——不能因 delta 键
        // 存在就短路到空 delta、丢掉 message 内容（finish_reason 还会击穿守卫）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"message\":{\"role\":\"assistant\",\"content\":\"full answer\"},\"finish_reason\":\"stop\"}]}\n\n\
data: [DONE]\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "full answer");
        assert_eq!(response["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn chat_sse_to_response_value_empty_delta_scaffold_does_not_wipe_real_content() {
        // C3 反向陷阱：每个 chunk 都带真内容 delta + 空 message 壳时，不能让空
        // message 触发 clear 抹掉累计内容（delta 非空则优先 delta，不走快照覆盖）
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"message\":{},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"},\"message\":{},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi there");
    }

    #[test]
    fn chat_sse_to_response_value_object_form_tool_arguments_preserved() {
        // C16：message 快照里 arguments 作对象回传时序列化保留，不能丢成空输入
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":{\"city\":\"SF\"}}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let args = response["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(parsed["city"], "SF");
    }

    #[test]
    fn chat_sse_to_response_value_collects_refusal() {
        // C15：delta.refusal 字符串并入可见内容，避免拒绝响应变空消息假成功
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"I can't help with that.\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(
            response["choices"][0]["message"]["content"],
            "I can't help with that."
        );
    }

    #[test]
    fn chat_sse_to_response_value_maps_legacy_function_call() {
        // C17：legacy function_call → 单个 tool_call，避免 finish_reason
        // function_call 映射成 tool_use 却零工具块卡死 agent
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":null,\"function_call\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\\\"SF\\\"}\"}},\"finish_reason\":\"function_call\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        let tc = &response["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["function"]["name"], "get_weather");
        assert_eq!(tc["function"]["arguments"], "{\"city\":\"SF\"}");
    }

    #[test]
    fn chat_sse_to_response_value_event_error_fails_even_after_complete_choice() {
        // C18：event:error（data 无 error 键）即便跟在完整 choice 后也判失败，
        // 不能伪装成成功
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"stop\"}]}\n\n\
event: error\n\
data: {\"message\":\"insufficient_user_quota\",\"code\":429}\n\n";

        let err = chat_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => {
                assert!(msg.contains("insufficient_user_quota"), "{msg}")
            }
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_empty_error_placeholder() {
        // C12：error 为空对象 / 空消息等占位形状不得误杀成功流
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"error\":{},\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_tolerates_truncated_residual_after_complete() {
        // C2：完整 finish_reason 块后尾块被掐断（半截 JSON），不能误杀已完整的聚合
        let sse = "data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"usage\":{\"prompt_to";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn chat_sse_to_response_value_float_zero_does_not_freeze_envelope() {
        // C14：浮点 0.0 占位的 created 不得冻结 envelope，真值应能覆盖
        let sse = "data: {\"id\":\"\",\"model\":\"\",\"created\":0.0,\"choices\":[]}\n\n\
data: {\"id\":\"chatcmpl-real\",\"model\":\"m\",\"created\":42,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["created"], 42);
        assert_eq!(response["id"], "chatcmpl-real");
    }

    #[test]
    fn chat_sse_to_response_value_synthesizes_id_when_absent() {
        // C9：上游无 id 时合成非空唯一 id，避免下游 dedup 退化成常量碰撞覆盖
        let sse = "data: {\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let r1 = chat_sse_to_response_value(sse).unwrap();
        let r2 = chat_sse_to_response_value(sse).unwrap();
        let id1 = r1["id"].as_str().unwrap();
        let id2 = r2["id"].as_str().unwrap();
        assert!(!id1.is_empty());
        assert_ne!(id1, id2, "两次无 id 聚合应产出不同 id 以避免 dedup 碰撞");
    }

    #[test]
    fn chat_sse_to_response_value_accepts_indented_data_lines() {
        // C4：行首缩进的 data 行（嗅探器宽容接受）也应能被聚合，不静默丢失
        let sse = "  data: {\"id\":\"c1\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

        let response = chat_sse_to_response_value(sse).unwrap();
        assert_eq!(response["choices"][0]["message"]["content"], "hi");
    }

    #[test]
    fn responses_sse_completed_then_trailing_failed_keeps_success() {
        // C8：已拿到 response.completed 后，残余里的完整 response.failed 不得翻车
        // （codex_oauth 聚合路径复用本函数，此前该尾块被忽略=成功）
        let sse = "event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_ok\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[]}}\n\n\
event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"boom\"}}}\n";

        let response = responses_sse_to_response_value(sse).unwrap();
        assert_eq!(response["id"], "resp_ok");
    }

    #[test]
    fn aggregated_chat_sse_round_trips_through_openai_to_anthropic() {
        // 全链路：错标 Content-Type 的 SSE 体 → 聚合 → 既有非流转换器 → Anthropic JSON
        let sse = "data: {\"id\":\"chatcmpl-9\",\"created\":1,\"model\":\"gpt-5.4\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n\
data: {\"id\":\"chatcmpl-9\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\n\
data: [DONE]\n\n";

        let aggregated = chat_sse_to_response_value(sse).unwrap();
        let anthropic = transform::openai_to_anthropic(aggregated).unwrap();

        assert_eq!(anthropic["model"], "gpt-5.4");
        assert_eq!(anthropic["content"][0]["type"], "text");
        assert_eq!(anthropic["content"][0]["text"], "Hi");
        assert_eq!(anthropic["stop_reason"], "end_turn");
    }

    #[test]
    fn codex_oauth_responses_force_streaming_even_if_client_sent_false() {
        assert!(should_use_claude_transform_streaming(
            false,
            false,
            "openai_responses",
            true,
        ));
    }

    #[test]
    fn upstream_sse_response_always_uses_streaming_path() {
        assert!(should_use_claude_transform_streaming(
            false,
            true,
            "openai_chat",
            false,
        ));
    }

    #[test]
    fn non_streaming_response_stays_non_streaming_for_regular_openai_responses() {
        assert!(!should_use_claude_transform_streaming(
            false,
            false,
            "openai_responses",
            false,
        ));
    }

    #[test]
    fn external_api_key_takes_precedence_over_codex_user_agent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex-compatible-agent"),
        );
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );

        assert!(!should_handle_as_codex_client(&headers));
    }

    #[test]
    /// External API 专用入口的内部标记必须压过伪装成 Codex 的 User-Agent。
    fn external_api_marker_takes_precedence_over_codex_user_agent() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_cli_rs/0.144.2"),
        );
        mark_external_openai_headers(&mut headers);

        assert!(!should_handle_as_codex_client(&headers));
    }

    #[test]
    /// 没有 External API 标记或 key 的官方 Codex User-Agent 应继续走本地应用入口。
    fn official_codex_user_agent_uses_local_client_context() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_vscode/0.144.2"),
        );

        assert!(should_handle_as_codex_client(&headers));
    }

    #[test]
    /// Codex Desktop 某些 Responses 请求不带 User-Agent，但会带官方指纹头。
    fn missing_user_agent_uses_local_client_context() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-codex-turn-metadata",
            HeaderValue::from_static(r#"{"request_kind":"turn"}"#),
        );

        assert!(should_handle_as_codex_client(&headers));
    }

    #[test]
    fn native_responses_encoding_preference_is_recorded_only_after_successful_decode() {
        use super::CodexInboundEncoding;
        use axum::http::{header, Extensions};

        let body = br#"{"model":"gpt-test","input":[]}"#;
        let native_headers = || {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::USER_AGENT,
                HeaderValue::from_static("codex_cli_rs/0.144.2"),
            );
            headers
        };

        for encoding in [None, Some("identity")] {
            let mut headers = native_headers();
            if let Some(encoding) = encoding {
                headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            }
            let mut extensions = Extensions::new();
            assert_eq!(
                decode_and_record_codex_inbound_encoding(
                    &AppType::Codex,
                    &mut headers,
                    Bytes::from_static(body),
                    &mut extensions,
                )
                .expect("decode plain or identity request"),
                Bytes::from_static(body)
            );
            assert_eq!(
                extensions.get::<CodexInboundEncoding>(),
                Some(&CodexInboundEncoding::Plain)
            );
        }

        let compressed = zstd::stream::encode_all(std::io::Cursor::new(body), 0)
            .expect("compress native request");
        let mut compressed_headers = native_headers();
        compressed_headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        compressed_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
        let mut compressed_extensions = Extensions::new();
        assert_eq!(
            decode_and_record_codex_inbound_encoding(
                &AppType::Codex,
                &mut compressed_headers,
                Bytes::from(compressed),
                &mut compressed_extensions,
            )
            .expect("decode native request"),
            Bytes::from_static(body)
        );
        assert!(!compressed_headers.contains_key(header::CONTENT_ENCODING));
        assert!(!compressed_headers.contains_key(header::CONTENT_LENGTH));
        assert_eq!(
            compressed_extensions.get::<CodexInboundEncoding>(),
            Some(&CodexInboundEncoding::Compressed)
        );
        assert_eq!(
            compressed_extensions.clone().get::<CodexInboundEncoding>(),
            Some(&CodexInboundEncoding::Compressed)
        );

        for encoding in ["zstd", "unsupported"] {
            let mut headers = native_headers();
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            let mut extensions = Extensions::new();
            assert!(matches!(
                decode_and_record_codex_inbound_encoding(
                    &AppType::Codex,
                    &mut headers,
                    Bytes::from_static(b"malformed"),
                    &mut extensions,
                ),
                Err(ProxyError::InvalidRequest(_))
            ));
            assert!(extensions.get::<CodexInboundEncoding>().is_none());
        }

        let mut external_headers = native_headers();
        mark_external_openai_headers(&mut external_headers);
        let mut external_key_headers = native_headers();
        external_key_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );
        for (app_type, mut headers) in [
            (AppType::Codex, external_headers),
            (AppType::Codex, external_key_headers),
            (AppType::GrokBuild, native_headers()),
            (AppType::Codex, HeaderMap::new()),
        ] {
            let mut extensions = Extensions::new();
            decode_and_record_codex_inbound_encoding(
                &app_type,
                &mut headers,
                Bytes::from_static(body),
                &mut extensions,
            )
            .expect("decode non-native request");
            assert!(extensions.get::<CodexInboundEncoding>().is_none());
        }
    }

    #[test]
    fn missing_identity_headers_still_require_external_api_auth() {
        assert!(!should_handle_as_codex_client(&HeaderMap::new()));
    }

    #[test]
    fn aggressive_recovery_accepts_only_explicit_desktop_identities() {
        for (header, identity) in [
            ("originator", "Codex Desktop"),
            ("originator", "codex_chatgpt_desktop"),
            ("user-agent", "Codex Desktop/0.144.2"),
            ("user-agent", "codex_chatgpt_desktop/0.144.2"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header, HeaderValue::from_str(identity).unwrap());
            assert!(
                is_codex_desktop_request(&headers),
                "expected Desktop identity {identity} to be eligible"
            );
        }

        for identity in [
            "codex_vscode/0.144.2",
            "codex_cli_rs/0.144.2",
            "codex/0.144.2",
            "my-codex-desktop-wrapper/1.0",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::USER_AGENT,
                HeaderValue::from_str(identity).unwrap(),
            );
            assert!(
                !is_codex_desktop_request(&headers),
                "expected non-Desktop identity {identity} to be ineligible"
            );
        }
    }

    #[test]
    fn aggressive_recovery_rejects_external_api_requests_with_spoofed_desktop_identity() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "originator",
            HeaderValue::from_static("codex_chatgpt_desktop"),
        );
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer ccsw_test"),
        );

        assert!(is_codex_desktop_request(&headers));
        assert!(!is_verified_codex_desktop_request(&headers));

        headers.remove(axum::http::header::AUTHORIZATION);
        mark_external_openai_headers(&mut headers);
        assert!(!is_verified_codex_desktop_request(&headers));
    }

    #[tokio::test]
    async fn exact_desktop_responses_admission_rejections_record_only_passive_tickets() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        use axum::body::Body;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        // Exercise the real size-limit failure without allocating or combining
        // 200 MiB: each frame references the same immutable bytes.
        let frame = Bytes::from_static(&[0; 64 * 1024]);
        let frame_count = super::MAX_REQUEST_BODY_BYTES / frame.len() + 1;
        let too_large = Body::from_stream(futures::stream::iter(
            (0..frame_count).map(move |_| Ok::<_, std::convert::Infallible>(frame.clone())),
        ));
        let read_error = Body::from_stream(futures::stream::once(async {
            Err::<Bytes, _>(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "test client disconnected",
            ))
        }));
        for (path, encoding, body, error_prefix, expected_ticket) in [
            (
                "/responses",
                None,
                Body::from("{"),
                "Failed to parse request body",
                true,
            ),
            (
                "/v1/responses",
                Some("zstd"),
                Body::from("not a zstd frame"),
                "Failed to decompress request body",
                true,
            ),
            (
                "/v1/v1/responses",
                Some("unknown-encoding"),
                Body::from("{}"),
                "Unsupported request content-encoding",
                true,
            ),
            (
                "/codex/v1/responses",
                None,
                too_large,
                "Request body exceeds size limit",
                true,
            ),
            (
                "/v1/responses",
                None,
                read_error,
                "Failed to read request body",
                false,
            ),
        ] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let metadata = json!({"thread_id": thread, "turn_id": turn, "request_kind": "turn"});
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread)
                .header("x-codex-turn-metadata", metadata.to_string());
            if let Some(encoding) = encoding {
                request = request.header("content-encoding", encoding);
            }
            let error = super::handle_responses(
                axum::extract::State(state.clone()),
                request.body(body).unwrap(),
            )
            .await
            .expect_err("admission should still return the original error");
            assert!(matches!(
                error,
                ProxyError::InvalidRequest(message) | ProxyError::Internal(message)
                    if message.starts_with(error_prefix)
            ));
            let tickets: Vec<_> = proxy_usage_limit_turns()
                .into_iter()
                .filter(|ticket| ticket.thread_id == thread)
                .map(|ticket| ticket.turn_id)
                .collect();
            assert_eq!(
                tickets,
                expected_ticket
                    .then_some(turn)
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{path}: {error_prefix}"
            );
            assert!(!recovery_reserved_for_test(&thread));
            if expected_ticket {
                mark_turn_completed(&thread);
            }
        }
    }

    #[test]
    fn admission_tickets_require_unambiguous_exact_main_desktop_post_identity() {
        use crate::proxy::codex_turn_recovery::proxy_usage_limit_turns;
        use axum::http::{Method, Uri};

        let thread = uuid::Uuid::new_v4().to_string();
        let turn = uuid::Uuid::new_v4().to_string();
        let metadata = |request_kind| {
            json!({"thread_id": thread, "turn_id": turn, "request_kind": request_kind})
                .to_string()
                .parse::<HeaderValue>()
                .unwrap()
        };
        let mut exact = HeaderMap::new();
        exact.insert(
            "originator",
            HeaderValue::from_static("codex_chatgpt_desktop"),
        );
        exact.insert("thread-id", thread.parse().unwrap());
        exact.insert("x-codex-turn-metadata", metadata("turn"));
        let responses = Uri::from_static("/v1/responses");
        let observed_at_ms = chrono::Utc::now().timestamp_millis();
        let observe = |app, method, path, headers| {
            super::observe_desktop_admission_failure(app, method, path, headers, observed_at_ms);
        };
        observe(&AppType::GrokBuild, &Method::POST, &responses, &exact);
        observe(&AppType::Codex, &Method::GET, &responses, &exact);
        for path in ["/v1/responses/compact", "/v1/chat/completions"] {
            let path = Uri::from_static(path);
            super::observe_desktop_admission_failure(
                &AppType::Codex,
                &Method::POST,
                &path,
                &exact,
                observed_at_ms,
            );
        }
        let observe_responses = |headers: &HeaderMap| {
            super::observe_desktop_admission_failure(
                &AppType::Codex,
                &Method::POST,
                &responses,
                headers,
                observed_at_ms,
            );
        };
        let mut headers = exact.clone();
        headers.remove("originator");
        observe_responses(&headers);
        let mut headers = exact.clone();
        headers.remove("x-codex-turn-metadata");
        // A thread header alone (including a turn described only by the
        // unreadable body) is not exact evidence.
        observe_responses(&headers);
        for request_kind in ["compaction", "background", "unknown"] {
            let mut headers = exact.clone();
            headers.insert("x-codex-turn-metadata", metadata(request_kind));
            observe_responses(&headers);
        }
        let mut headers = exact.clone();
        headers.append("x-openai-subagent", HeaderValue::from_static(""));
        observe_responses(&headers);
        headers.append(
            "x-openai-subagent",
            HeaderValue::from_static("collab_spawn"),
        );
        observe_responses(&headers);
        assert!(proxy_usage_limit_turns()
            .into_iter()
            .all(|ticket| ticket.thread_id != thread));
    }

    #[tokio::test]
    async fn exact_main_turn_orchestration_configuration_failure_remains_recoverable() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        // No usable provider is configured. Routing rejects this profile
        // before forming a RequestContext, but Desktop still sees a stop.
        for stream in [true, false] {
            let thread = uuid::Uuid::new_v4().to_string();
            let turn = uuid::Uuid::new_v4().to_string();
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread)
                .body(axum::body::Body::from(
                    json!({
                        "model": "ccsm-orch/missing-profile",
                        "stream": stream,
                        "input": [{"role":"user","content":"test task"}],
                        "client_metadata": {"x-codex-turn-metadata": {
                            "thread_id": thread, "turn_id": turn, "request_kind": "turn"
                        }}
                    })
                    .to_string(),
                ))
                .unwrap();
            let result =
                super::handle_responses(axum::extract::State(state.clone()), request).await;
            assert!(matches!(result, Err(ProxyError::ConfigError(_))));
            assert_eq!(
                proxy_usage_limit_turns()
                    .into_iter()
                    .filter(|candidate| candidate.thread_id == thread)
                    .map(|candidate| candidate.turn_id)
                    .collect::<Vec<_>>(),
                [turn],
            );
            assert!(!recovery_reserved_for_test(&thread));
            mark_turn_completed(&thread);
        }
    }

    #[tokio::test]
    async fn external_orchestration_aliases_require_auth_before_execution_or_recovery() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let mut orchestration = crate::orchestration::fixture();
        orchestration
            .default_mode_by_app
            .insert("codex".to_string(), "orchestrated".to_string());
        db.save_orchestration_settings(&orchestration)
            .expect("save orchestration settings");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("same".to_string()),
                route_id: None,
                default_model: Some("worker".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable external API");
        let state = build_state(db.clone());

        for model in ["ccsm-orch/test", "ccsm-role/test/worker"] {
            let thread_id = format!("external-orchestration-{}", uuid::Uuid::new_v4());
            let mut request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("originator", "codex_chatgpt_desktop")
                .header("thread-id", &thread_id)
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({
                        "model": model,
                        "stream": true,
                        "input": [{"role": "user", "content": "test task"}]
                    }))
                    .unwrap(),
                ))
                .unwrap();
            mark_external_openai_headers(request.headers_mut());

            let response = super::handle_responses(axum::extract::State(state.clone()), request)
                .await
                .expect("authentication response");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            let payload: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(payload["error"]["code"], "external_openai_api_key_missing");
            assert!(!crate::proxy::codex_turn_recovery::recovery_reserved_for_test(&thread_id));
        }

        assert!(db.list_orchestration_runs().unwrap().is_empty());

        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        for (uri, body, handler) in [
            (
                "/v1/responses",
                json!({
                    "model": "ccsm-role/test/worker",
                    "stream": true,
                    "input": [{"role": "user", "content": "test task"}]
                }),
                "responses",
            ),
            (
                "/v1/chat/completions",
                json!({
                    "model": "ccsm-orch/test",
                    "stream": true,
                    "messages": [{"role": "user", "content": "test task"}]
                }),
                "chat",
            ),
            (
                "/v1/responses",
                json!({
                    "model": "worker",
                    "stream": true,
                    "input": [{"role": "user", "content": "ordinary request"}]
                }),
                "responses",
            ),
        ] {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {}", generated.api_key),
                )
                .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            let response = if handler == "chat" {
                super::handle_chat_completions(axum::extract::State(state.clone()), request)
                    .await
                    .expect("chat route response")
            } else {
                super::handle_responses(axum::extract::State(state.clone()), request)
                    .await
                    .expect("responses route response")
            };
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let payload: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(
                payload["error"]["code"],
                "external_openai_api_route_not_found"
            );
        }
        assert!(db.list_orchestration_runs().unwrap().is_empty());
    }

    #[test]
    fn recovery_continuation_match_is_exact_and_latest_user_only() {
        assert!(request_is_literal_continue(&json!({
            "input": [{"role": "user", "content": "continue"}]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [{"role": "user", "content": [{"type": "input_text", "text": "continue"}]}]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [
                {"role": "user", "content": "old prompt"},
                {"role": "assistant", "content": "partial answer"},
                {"role": "user", "content": "continue"}
            ]
        })));
        assert!(request_is_literal_continue(&json!({
            "input": [
                {"role": "user", "content": "continue"},
                {"role": "assistant", "content": "working"},
                {"type": "function_call", "call_id": "call_1", "name": "exec_command", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "done"}
            ]
        })));

        for body in [
            json!({"input": [{"role": "user", "content": "please continue"}]}),
            json!({"input": [{"role": "user", "content": " continue "}]}),
            json!({"input": [{"role": "user", "content": "Continue"}]}),
            json!({"input": [{"role": "assistant", "content": "continue"}]}),
            json!({"input": [{"role": "user", "content": [{"type": "text", "text": "continue"}]}]}),
            json!({"input": [{"role": "user", "content": [
                {"type": "input_text", "text": "continue"},
                {"type": "input_image", "image_url": "data:image/png;base64,AA=="}
            ]}]}),
            json!({"input": [{"type": "function_call_output", "call_id": "call_1", "output": "continue"}]}),
            json!({"input": [
                {"role": "user", "content": "continue"},
                {"role": "user", "content": "new request"},
                {"type": "function_call_output", "call_id": "call_1", "output": "done"}
            ]}),
        ] {
            assert!(
                !request_is_literal_continue(&body),
                "unexpected match: {body}"
            );
        }
    }

    #[test]
    fn unregistered_manual_continue_invalidates_owner_view_without_claiming_owner_submission() {
        use crate::proxy::codex_turn_recovery::{
            capture_owner_continuation_epoch, finish_owner_continuation,
            owner_continuation_epoch_is_current, owner_continuation_is_reserved,
            reserve_owner_continuation, OwnerContinuationOutcome, OwnerContinuationReservation,
            OwnerContinuationStatus,
        };
        let thread_id = format!("manual-continue-epoch-{}", uuid::Uuid::new_v4());
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        let OwnerContinuationReservation::Reserved(operation) =
            reserve_owner_continuation(&epoch, "viewed-base", "owner-operation").unwrap()
        else {
            panic!("first exact owner view must reserve");
        };
        super::begin_recovery_request(
            &thread_id,
            &json!({"input": [{"role": "user", "content": "continue"}]}),
        );
        assert!(!owner_continuation_epoch_is_current(&epoch));
        assert!(!owner_continuation_is_reserved(&operation));
        let receipt = finish_owner_continuation(&operation, OwnerContinuationOutcome::Uncertain);
        assert_eq!(receipt.status, OwnerContinuationStatus::Refused);
        assert!(!receipt.submitted);
        assert!(
            !receipt.mutation_attempted,
            "literal text cannot manufacture an owner commit"
        );
    }

    #[test]
    fn tool_only_bookkeeping_does_not_manufacture_a_new_user_action_epoch() {
        use crate::proxy::codex_turn_recovery::{
            capture_owner_continuation_epoch, owner_continuation_epoch_is_current,
        };
        let thread_id = format!("tool-only-epoch-{}", uuid::Uuid::new_v4());
        let epoch = capture_owner_continuation_epoch(&thread_id).unwrap();
        super::begin_recovery_request(
            &thread_id,
            &json!({"previous_response_id": "response-id", "input": [{"type": "function_call_output", "call_id": "call-id", "output": "done"}]}),
        );
        assert!(owner_continuation_epoch_is_current(&epoch));
        // A subsequent track_turn marks the new transport request active; this
        // boundary alone must not reset logical recovery as if it were a user.
    }

    fn final_recovery_context(label: &str) -> super::TurnRecoveryContext {
        let thread_id = format!("{label}-{}", uuid::Uuid::new_v4());
        super::TurnRecoveryContext {
            session_id: thread_id.clone(),
            desktop_thread_id: thread_id,
            desktop_turn_id: None,
            recovery_id: uuid::Uuid::new_v4().to_string(),
            observed_at_ms: chrono::Utc::now().timestamp_millis(),
            model: "test-model".to_string(),
            desktop_model: "test-model".to_string(),
            provider_id: "test-provider".to_string(),
            durable_provider_id: "test-provider".to_string(),
            provider_fingerprint: "test-fingerprint".to_string(),
            desktop_eligible: true,
            max_recoveries: 2,
        }
    }

    fn observed_recovery_tool_step(label: &str, budget: u32) -> super::TurnRecoveryContext {
        use crate::proxy::codex_turn_recovery::{
            authorize_recovery_commit_for_test, observe_responses_turn_json, track_turn,
        };

        let mut context = final_recovery_context(label);
        context.max_recoveries = budget;
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(authorize_recovery_commit_for_test(&context));
        super::begin_recovery_request(
            &context.desktop_thread_id,
            &json!({"input": [{"role": "user", "content": "continue"}]}),
        );
        context.recovery_id.push_str("-tool-step");
        context.observed_at_ms += 1;
        let tracked = track_turn(&context);
        observe_responses_turn_json(
            &json!({
                "status": "completed",
                "output": [{"type": "function_call", "id": "item-1", "call_id": "call-1", "name": "shell", "arguments": "{}"}]
            }),
            &context,
        );
        drop(tracked);
        context
    }

    #[test]
    fn incremental_recovery_followups_preserve_the_spent_attempt_budget() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, recovery_reserved_for_test,
            track_turn,
        };

        for (label, body) in [
            (
                "cursor-tool-output",
                json!({"previous_response_id": "resp-1", "input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
            ),
            (
                "tool-output",
                json!({"input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
            ),
            (
                "assistant-only",
                json!({"input": [{"role": "assistant", "content": "working"}]}),
            ),
            ("empty-array", json!({"input": []})),
            ("empty-string", json!({"input": ""})),
            (
                "empty-user-message",
                json!({"input": [{"role": "user", "content": ""}]}),
            ),
            (
                "empty-user-parts",
                json!({"input": [{"role": "user", "content": []}]}),
            ),
            ("unknown", json!({})),
        ] {
            let mut context = observed_recovery_tool_step(label, 1);
            super::begin_recovery_request(&context.desktop_thread_id, &body);
            context.recovery_id.push_str("-followup");
            context.observed_at_ms += 1;
            let tracked = track_turn(&context);
            observe_responses_turn_json(
                &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
                &context,
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}: tool bookkeeping or unknown input must not grant another automatic continuation after the attempt budget was spent"
            );
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn incremental_recovery_followup_uses_the_second_attempt_backoff() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, track_turn,
        };

        crate::usage_events::take_test_stream_activities();
        let mut context = observed_recovery_tool_step("second-incremental-backoff", 3);
        crate::usage_events::take_test_stream_activities();
        super::begin_recovery_request(
            &context.desktop_thread_id,
            &json!({"previous_response_id": "resp-1", "input": [{"type": "function_call_output", "call_id": "call-1", "output": "done"}]}),
        );
        context.recovery_id.push_str("-followup");
        context.observed_at_ms += 1;
        let tracked = track_turn(&context);
        observe_responses_turn_json(
            &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
            &context,
        );
        let events = crate::usage_events::take_test_stream_activities();
        let scheduled = events
            .iter()
            .find(|event| event.event == "continuation_scheduled")
            .expect("the remaining automatic attempt must be scheduled");
        assert_eq!(scheduled.attempt, 2);
        assert_eq!(scheduled.retry_after_seconds, Some(600));
        drop(tracked);
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn actual_new_user_requests_reset_the_spent_recovery_budget() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, observe_responses_turn_json, recovery_reserved_for_test,
            track_turn,
        };

        for (label, body) in [
            (
                "new-user-message",
                json!({"input": [{"role": "user", "content": "new request"}]}),
            ),
            ("new-user-string", json!({"input": "new request"})),
        ] {
            let mut context = observed_recovery_tool_step(label, 1);
            super::begin_recovery_request(&context.desktop_thread_id, &body);
            context.recovery_id.push_str("-new-user");
            context.observed_at_ms += 1;
            let tracked = track_turn(&context);
            observe_responses_turn_json(
                &json!({"status": "failed", "error": {"code": "server_error", "message": "Temporarily overloaded"}}),
                &context,
            );
            assert!(
                recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}: a genuinely new user request must have a fresh attempt budget"
            );
            drop(tracked);
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn safe_policy_observes_failure_without_reserving_or_altering_the_stream() {
        crate::usage_events::take_test_stream_activities();
        let mut context = final_recovery_context("safe-failure-diagnostic");
        context.max_recoveries = 0;
        let body = Bytes::from_static(b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"message\":\"Our servers are currently overloaded. Please try again later.\"}}}\n\n");
        let response = axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(
            !crate::proxy::codex_turn_recovery::recovery_reserved_for_test(
                &context.desktop_thread_id
            )
        );
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_disabled");
    }

    #[tokio::test]
    async fn safe_policy_observes_json_failure_without_reserving_or_altering_the_stream() {
        crate::usage_events::take_test_stream_activities();
        let mut context = final_recovery_context("safe-json-failure-diagnostic");
        context.max_recoveries = 0;
        let body = Bytes::from_static(
            br#"{"object":"response","status":"failed","error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(
            !crate::proxy::codex_turn_recovery::recovery_reserved_for_test(
                &context.desktop_thread_id
            )
        );
        let events = crate::usage_events::take_test_stream_activities();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "continuation_disabled");
        assert_eq!(
            events[0].reason_class.as_deref(),
            Some("continuation_policy_disabled")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn final_response_observer_recovers_logged_idle_timeout_without_keepalive_flood() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-idle-timeout");
        let created = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        );
        let first_chunk = created.clone();
        let upstream = async_stream::stream! {
            yield Ok(first_chunk);
            futures::future::pending::<()>().await;
        };
        let logged_stream = super::create_logged_passthrough_stream(
            upstream,
            "test-final-boundary",
            None,
            crate::proxy::handler_context::StreamingTimeoutConfig {
                first_byte_timeout: 1,
                idle_timeout: 3,
            },
            None,
        );
        let mut response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream; charset=utf-8")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from_stream(logged_stream))
            .unwrap();
        response.extensions_mut().insert(41_u32);
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(response.extensions().get::<u32>(), Some(&41));

        let started = tokio::time::Instant::now();
        let mut stream = Box::pin(response.into_body().into_data_stream());
        assert_eq!(stream.next().await.unwrap().unwrap(), created);
        let mut keepalives = 0;
        let mut timed_out = false;
        // A bounded poll count also catches an expired keepalive deadline that
        // repeatedly yields pings without ever advancing the idle deadline.
        for _ in 0..8 {
            match stream.next().await {
                Some(Ok(bytes)) => {
                    assert_eq!(bytes, Bytes::from_static(b": keep-alive\n\n"));
                    keepalives += 1;
                }
                Some(Err(error)) => {
                    assert!(error.to_string().contains("静默期超时"));
                    timed_out = true;
                    break;
                }
                None => break,
            }
        }
        assert!(timed_out, "keepalives must not suppress the idle timeout");
        assert!((2..=3).contains(&keepalives));
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(3));
        assert!(stream.next().await.is_none());
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        drop(stream);
        // The reservation must survive the stream's normal cleanup.
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_completed_json_preserves_response_and_clears_pending_recovery() {
        use crate::proxy::codex_turn_recovery::recovery_reserved_for_test;
        let context = final_recovery_context("final-json-completed");
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        let body = Bytes::from_static(
            br#"{"object":"response","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}]}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
    }

    #[tokio::test]
    async fn final_failed_json_preserves_response_and_schedules_recovery() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-overloaded");
        let body = Bytes::from_static(
            br#"{"object":"response","status":"failed","error":{"code":"server_error","message":"Our servers are currently overloaded. Please try again later."}}"#,
        );
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json; charset=utf-8")
            .header("x-upstream-request-id", "unchanged")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-upstream-request-id"], "unchanged");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_framed_json_classifies_before_the_last_data_frame_is_dropped() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let bytes = Bytes::from_static(
            br#"{"status":"failed","error":{"code":"server_error","message":"overloaded"}}"#,
        );
        for exact_body_size in [true, false] {
            let context = final_recovery_context(&format!("final-framed-json-{exact_body_size}"));
            let body = if exact_body_size {
                axum::body::Body::from(bytes.clone())
            } else {
                axum::body::Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
                    bytes.clone(),
                )]))
            };
            let mut builder = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json");
            if !exact_body_size {
                builder = builder.header("content-length", bytes.len().to_string());
            }
            let response = super::finalize_aggressive_recovery(
                Ok(builder.body(body).unwrap()),
                Some(context.clone()),
                None,
            )
            .unwrap();
            let mut stream = Box::pin(response.into_body().into_data_stream());
            assert_eq!(stream.next().await.unwrap().unwrap(), bytes);
            // Hyper need not poll None once the HTTP framing length is reached.
            drop(stream);
            assert!(recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[test]
    fn adapted_terminal_json_cannot_become_a_ribbon_candidate() {
        use crate::proxy::codex_turn_recovery::{proxy_usage_limit_turns, track_turn};
        for outcome in ["cancelled", "ccswitch_response_result_unknown"] {
            let mut context = final_recovery_context("adapted-terminal-json");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let _tracking = track_turn(&context);
            let error = super::adapted_terminal_json_forward_error(&json!({
                "error": {"type": "authentication_error", "code": outcome, "message": "generic failure"}
            }))
            .expect("the adapter must not flatten a recognized stop");
            assert!(
                super::finalize_aggressive_recovery(Err(error), Some(context.clone()), None)
                    .is_err()
            );
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
        }
        assert!(super::adapted_terminal_json_forward_error(&json!({
            "choices": [{"message": {"content": "cancelled"}}]
        }))
        .is_none());
    }

    #[test]
    fn adapted_retry_denial_preserves_manual_only_error_without_provider_details() {
        const SENTINEL: &str = "[redacted-upstream-fixture]";
        let value = json!({
            "error": {
                "type": "server_error",
                "code": "overloaded_error",
                "message": SENTINEL,
                "retryable": false,
                "debug": {"sample": SENTINEL}
            },
            "request_debug": SENTINEL
        });
        let error = super::adapted_terminal_json_forward_error(&value)
            .expect("explicit retry denial must stay typed before adapter conversion");
        match error {
            ProxyError::UpstreamError { status, body } => {
                assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
                let body = body.expect("structured denial body");
                assert!(!body.contains(SENTINEL));
                let body: Value = serde_json::from_str(&body).expect("valid denial JSON");
                assert_eq!(body["error"]["retryable"], false);
                assert_eq!(body["error"]["code"], "ccswitch_upstream_retry_denied");
                assert!(body.pointer("/error/debug").is_none());
                assert!(body.get("request_debug").is_none());
            }
            other => panic!("expected typed non-retryable upstream error, got {other:?}"),
        }
        let cancelled = json!({
            "type": "response.cancelled",
            "error": {"code": "user_cancelled", "retryable": false}
        });
        assert!(matches!(
            super::adapted_terminal_json_forward_error(&cancelled),
            Some(ProxyError::UpstreamError { body: Some(body), .. }) if body.contains("cancelled")
        ));
        let pending = json!({
            "type": "response.cancelled",
            "error": {"code": "ccswitch_response_result_unknown", "retryable": false}
        });
        assert!(matches!(
            super::adapted_terminal_json_forward_error(&pending),
            Some(ProxyError::ResponsePending(_))
        ));
    }

    #[tokio::test]
    async fn short_clean_eof_cannot_promote_partial_json_to_recovery() {
        use crate::proxy::codex_turn_recovery::{
            proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        for status in [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE] {
            let mut context = final_recovery_context("final-short-json");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let bytes =
                Bytes::from_static(br#"{"status":"failed","error":{"code":"server_error"}}"#);
            let stream = super::observe_final_recovery_body(
                futures::stream::iter([Ok(bytes.clone())]),
                context.clone(),
                Some(bytes.len() as u64 + 1),
                status,
                true,
            );
            let frames = stream.collect::<Vec<_>>().await;
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].as_ref().unwrap(), &bytes);
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            assert!(!proxy_usage_limit_turns()
                .iter()
                .any(|turn| turn.thread_id == context.desktop_thread_id));
        }
    }

    #[tokio::test]
    async fn final_empty_framed_json_is_observed_without_body_polling() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, recovery_reserved_for_test, track_turn,
        };
        for (status, should_recover) in [
            (StatusCode::OK, true),
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::NO_CONTENT, false),
            (StatusCode::RESET_CONTENT, false),
            (StatusCode::UNAUTHORIZED, false),
        ] {
            for exact_body_size in [true, false] {
                let context = final_recovery_context(&format!(
                    "final-empty-json-{}-{exact_body_size}",
                    status.as_u16()
                ));
                let _tracking = track_turn(&context);
                let body = if exact_body_size {
                    axum::body::Body::empty()
                } else {
                    axum::body::Body::from_stream(futures::stream::empty::<
                        Result<Bytes, std::io::Error>,
                    >())
                };
                let response = axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/json")
                    .header("content-length", "0")
                    .body(body)
                    .unwrap();
                let response =
                    super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                        .unwrap();
                // Hyper skips polling a body framed as empty, so classification
                // must already have happened at the response boundary.
                assert_eq!(
                    recovery_reserved_for_test(&context.desktop_thread_id),
                    should_recover,
                    "status={status}, exact_body_size={exact_body_size}"
                );
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["content-length"], "0");
                assert!(response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty());
                assert_eq!(
                    recovery_reserved_for_test(&context.desktop_thread_id),
                    should_recover
                );
                mark_turn_completed(&context.desktop_thread_id);
            }
        }
    }

    #[tokio::test]
    async fn final_json_auth_status_records_stops_but_not_cancellations_or_hidden_evidence() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        let daily = r#"{"error":{"code":"daily_usage_limit_exceeded","message":"Daily usage limit exceeded."}}"#;
        let oversized = format!("{}{}", " ".repeat(super::MAX_RECOVERY_BODY_BYTES), daily);
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            for (body_text, expected) in [
                (daily, true),
                (
                    r#"{"error":{"code":"authentication_error","message":"Authentication failed."}}"#,
                    true,
                ),
                (
                    r#"{"error":{"code":"permission_denied","message":"Permission denied."}}"#,
                    true,
                ),
                (r#"{"error":{"code":"response_pending"}}"#, false),
                (
                    r#"{"status":"cancelled","error":{"code":"user_cancelled"}}"#,
                    false,
                ),
                (r#"{"error":{"code":"daily_usage_limit_exceeded""#, false),
                ("", true),
                (oversized.as_str(), false),
            ] {
                let mut context = final_recovery_context("final-period-json");
                let turn = uuid::Uuid::new_v4().to_string();
                context.desktop_turn_id = Some(turn.clone());
                let _tracking = track_turn(&context);
                let bytes = Bytes::copy_from_slice(body_text.as_bytes());
                let middle = bytes.len() / 2;
                let chunks =
                    [bytes.slice(..middle), bytes.slice(middle..)].map(Ok::<_, std::io::Error>);
                let response = axum::response::Response::builder()
                    .status(status)
                    .header("content-type", "application/problem+json")
                    .header("content-length", bytes.len().to_string())
                    .body(axum::body::Body::from_stream(futures::stream::iter(chunks)))
                    .unwrap();
                let response =
                    super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                        .unwrap();
                assert_eq!(response.status(), status);
                assert_eq!(
                    response.headers()["content-type"],
                    "application/problem+json"
                );
                assert_eq!(
                    response.into_body().collect().await.unwrap().to_bytes(),
                    bytes
                );
                let candidate = proxy_usage_limit_turns()
                    .into_iter()
                    .find(|candidate| candidate.thread_id == context.desktop_thread_id);
                assert_eq!(
                    candidate.map(|candidate| candidate.turn_id),
                    expected.then_some(turn)
                );
                assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
                mark_turn_completed(&context.desktop_thread_id);
            }
        }
    }

    #[tokio::test]
    async fn final_http_error_requires_complete_evidence_even_when_the_status_is_known() {
        use crate::proxy::codex_turn_recovery::{
            mark_turn_completed, proxy_usage_limit_turns, recovery_reserved_for_test,
        };
        for (content_type, bytes, truncated, eligible) in [
            (
                "application/json",
                br#"{"error":{"code":"server_error""#.as_slice(),
                false,
                false,
            ),
            ("application/json", b"".as_slice(), true, false),
            (
                "text/plain",
                b"The turn was stopped by the user.".as_slice(),
                false,
                false,
            ),
            ("text/plain", b"Gateway unavailable".as_slice(), true, false),
            ("text/plain", b"Gateway unavailable".as_slice(), false, true),
        ] {
            let mut context = final_recovery_context("incomplete-http-error");
            let turn_id = uuid::Uuid::new_v4().to_string();
            context.desktop_turn_id = Some(turn_id.clone());
            let tracking = track_turn(&context);
            let bytes = Bytes::from_static(bytes);
            let status = StatusCode::SERVICE_UNAVAILABLE;
            let frame_error = std::io::Error::other("fixture read interrupted");
            let body = if truncated {
                axum::body::Body::from_stream(futures::stream::iter([
                    Ok(bytes.clone()),
                    Err(frame_error),
                ]))
            } else {
                axum::body::Body::from(bytes.clone())
            };
            let response = axum::response::Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(body)
                .unwrap();
            let result =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            tracking.hand_off_to_stream();
            let collected = result.into_body().collect().await;
            if truncated {
                assert!(collected.is_err());
            } else {
                assert_eq!(collected.unwrap().to_bytes(), bytes);
            }
            assert_eq!(
                proxy_usage_limit_turns()
                    .into_iter()
                    .find(|candidate| candidate.thread_id == context.desktop_thread_id)
                    .map(|candidate| candidate.turn_id),
                eligible.then_some(turn_id),
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
            mark_turn_completed(&context.desktop_thread_id);
        }
    }

    #[tokio::test]
    async fn native_http_recovery_leaves_opaque_or_inconsistent_bodies_untouched() {
        use crate::proxy::codex_turn_recovery::{
            proxy_usage_limit_turns, recovery_reserved_for_test,
        };

        let body = Bytes::from_static(br#"{"error":{"code":"overloaded_error"}}"#);
        for (name, value) in [
            ("content-encoding", "identity, unsupported-coding"),
            ("content-type", "Text/Event-Stream; charset=utf-8"),
            ("content-length", "0"),
            ("content-length", "invalid"),
        ] {
            let mut context = final_recovery_context("opaque-native-http-error");
            context.desktop_turn_id = Some(uuid::Uuid::new_v4().to_string());
            let tracking = track_turn(&context);
            let response = axum::response::Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(name, value)
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            tracking.hand_off_to_stream();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()[name], value);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !proxy_usage_limit_turns()
                    .iter()
                    .any(|turn| turn.thread_id == context.desktop_thread_id),
                "{name}: {value}"
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{name}: {value}"
            );
        }
    }

    #[tokio::test]
    async fn messages_bridge_preserves_final_http_error_on_stream_request() {
        use crate::proxy::{
            codex_turn_recovery::{mark_turn_completed, proxy_usage_limit_turns},
            hyper_client::ProxyResponse,
        };

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = codex_error_test_context().await;
        let body = Bytes::from_static(br#"{"error":{"code":"overloaded_error"}}"#);
        let status = StatusCode::SERVICE_UNAVAILABLE;
        let mut headers = HeaderMap::new();
        headers.insert("content-type", "application/json".parse().unwrap());
        let mut context = final_recovery_context("messages-native-http-error");
        context.max_recoveries = 0;
        let turn_id = uuid::Uuid::new_v4().to_string();
        context.desktop_turn_id = Some(turn_id.clone());
        let tracking = track_turn(&context);
        let result = super::handle_codex_messages_responses(
            super::CodexTransformUpstream {
                response: ProxyResponse::buffered(status, headers, body.clone()),
                stream_reconnect: None,
            },
            &ctx,
            &state,
            true,
            None,
            json!({"stream": true}),
        )
        .await;
        let response =
            super::finalize_aggressive_recovery(result, Some(context.clone()), None).unwrap();
        tracking.hand_off_to_stream();
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
        assert_eq!(
            proxy_usage_limit_turns()
                .into_iter()
                .find(|candidate| candidate.thread_id == context.desktop_thread_id)
                .map(|candidate| candidate.turn_id),
            Some(turn_id),
        );
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test(start_paused = true)]
    async fn messages_bridge_preserves_explicit_json_on_stream_request() {
        use crate::proxy::{
            hyper_client::ProxyResponse, providers::streaming_retry::StreamReconnector,
        };

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let ctx = codex_error_test_context().await;
        let body = Bytes::from_static(br#"{"id":"resp_json","status":"completed","output":[]}"#);
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let reconnector = StreamReconnector::new(
            Box::new(|| panic!("an explicitly JSON response must not trigger stream retry")),
            std::time::Duration::ZERO,
        );
        let response = super::handle_codex_messages_responses(
            super::CodexTransformUpstream {
                response: ProxyResponse::buffered(StatusCode::OK, headers, body.clone()),
                stream_reconnect: Some(reconnector),
            },
            &ctx,
            &state,
            true,
            None,
            json!({"input": "fixture"}),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()["content-type"], "application/json");
        assert!(response
            .extensions()
            .get::<super::FramedCodexResponsesSse>()
            .is_none());
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            body
        );
    }

    #[tokio::test]
    async fn final_json_permanent_http_status_does_not_continue_transient_looking_body() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        let bytes = Bytes::from_static(
            br#"{"error":{"code":"gateway_error","message":"temporarily unavailable"}}"#,
        );
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
        ] {
            let mut context =
                final_recovery_context(&format!("final-json-http-{}", status.as_u16()));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let response = axum::response::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(bytes.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                bytes
            );
            assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        }
    }

    #[tokio::test]
    async fn final_json_permanent_failures_and_cancellation_do_not_continue() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        for (label, value) in [
            (
                "authentication",
                serde_json::json!({"status":"failed","error":{"code":"invalid_api_key"}}),
            ),
            (
                "quota",
                serde_json::json!({"status":"failed","error":{"code":"insufficient_quota"}}),
            ),
            ("cancelled", serde_json::json!({"status":"cancelled"})),
            (
                "content-filter",
                serde_json::json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"}}),
            ),
        ] {
            let mut context = final_recovery_context(&format!("final-json-{label}"));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let body = Bytes::from(serde_json::to_vec(&value).unwrap());
            let response = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.clone()))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn final_unknown_or_oversized_json_is_preserved_without_continuation() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, recovery_reserved_for_test, track_turn,
        };
        let oversized = Bytes::from(
            serde_json::to_vec(&serde_json::json!({
                "status":"failed",
                "error":{"code":"server_error","message":"overloaded"},
                "padding":"x".repeat(super::MAX_RECOVERY_BODY_BYTES),
            }))
            .unwrap(),
        );
        for (label, body) in [
            (
                "unknown",
                Bytes::from_static(br#"{"message":"ordinary JSON"}"#),
            ),
            ("invalid", Bytes::from_static(b"not valid JSON")),
            ("oversized", oversized),
        ] {
            let mut context = final_recovery_context(&format!("final-json-{label}"));
            super::schedule_turn_recovery(context.clone(), "test_interruption");
            begin_turn(&context.desktop_thread_id, true);
            context.recovery_id.push_str("-next-request");
            context.observed_at_ms += 1;
            let _tracking = track_turn(&context);
            let chunks = body
                .chunks(1024)
                .map(|chunk| Ok::<_, std::io::Error>(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();
            let response = axum::response::Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/json")
                .body(axum::body::Body::from_stream(futures::stream::iter(chunks)))
                .unwrap();
            let response =
                super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None)
                    .unwrap();
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                body
            );
            assert!(
                !recovery_reserved_for_test(&context.desktop_thread_id),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn final_json_transport_error_is_preserved_and_schedules_recovery() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-transport-error");
        let upstream = futures::stream::iter([
            Ok(Bytes::from_static(b"{\"status\":")),
            Err(std::io::Error::other("connection interrupted")),
        ]);
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(upstream))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        let mut stream = Box::pin(response.into_body().into_data_stream());
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Bytes::from_static(b"{\"status\":")
        );
        assert!(stream
            .next()
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("connection interrupted"));
        assert!(stream.next().await.is_none());
        drop(stream);
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_json_overflow_then_error_preserves_the_spent_recovery_budget() {
        use crate::proxy::codex_turn_recovery::{
            authorize_recovery_commit_for_test, begin_turn, mark_turn_completed,
            recovery_reserved_for_test,
        };
        let mut context = final_recovery_context("final-json-overflow-error");
        context.max_recoveries = 1;
        super::schedule_turn_recovery(context.clone(), "test_interruption");
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        assert!(authorize_recovery_commit_for_test(&context));
        begin_turn(&context.desktop_thread_id, true);
        context.recovery_id.push_str("-next-request");
        context.observed_at_ms += 1;
        let upstream = futures::stream::iter([
            Ok(Bytes::from(vec![b' '; super::MAX_RECOVERY_BODY_BYTES + 1])),
            Err(std::io::Error::other("connection interrupted")),
        ]);
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from_stream(upstream))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert!(response.into_body().collect().await.is_err());
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[tokio::test]
    async fn final_truncated_json_schedules_recovery_without_changing_bytes() {
        use crate::proxy::codex_turn_recovery::{mark_turn_completed, recovery_reserved_for_test};
        let context = final_recovery_context("final-json-truncated");
        let bytes = Bytes::from_static(b"{\"status\":\"failed\",\"error\":");
        let response = axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(bytes.clone()))
            .unwrap();
        let response =
            super::finalize_aggressive_recovery(Ok(response), Some(context.clone()), None).unwrap();
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            bytes
        );
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn final_response_processing_errors_recover_transient_failures_only() {
        use crate::proxy::codex_turn_recovery::{
            begin_turn, mark_turn_completed, recovery_reserved_for_test, track_turn,
        };
        let mut context = final_recovery_context("final-processing-error");
        let _tracking = track_turn(&context);
        let result = super::finalize_aggressive_recovery(
            Err(ProxyError::Timeout("upstream read".to_string())),
            Some(context.clone()),
            None,
        );
        assert!(matches!(result, Err(ProxyError::Timeout(_))));
        assert!(recovery_reserved_for_test(&context.desktop_thread_id));
        drop(_tracking);
        begin_turn(&context.desktop_thread_id, true);
        context.recovery_id.push_str("-next-request");
        context.observed_at_ms += 1;
        let _tracking = track_turn(&context);

        let result = super::finalize_aggressive_recovery(
            Err(ProxyError::AuthError("expired".to_string())),
            Some(context.clone()),
            None,
        );
        assert!(matches!(result, Err(ProxyError::AuthError(_))));
        assert!(!recovery_reserved_for_test(&context.desktop_thread_id));
        mark_turn_completed(&context.desktop_thread_id);
    }

    #[test]
    fn classification_diagnostics_are_boolean_and_secret_free() {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::USER_AGENT,
            HeaderValue::from_static("codex_cli/0.148.0"),
        );

        let fields = codex_request_classification_fields(&headers);
        assert!(fields.contains(&("has_user_agent", "true".to_string())));
        assert!(fields.contains(&("user_agent_contains_codex", "true".to_string())));
        assert!(fields.contains(&("has_external_api_key", "false".to_string())));
        assert!(fields.contains(&("force_external_marker", "false".to_string())));
        assert!(fields.contains(&("selected_path", "codex".to_string())));
    }

    #[test]
    fn external_codex_unicode_stats_detects_chinese_without_prompt_leak() {
        let body = json!({
            "instructions": "你是一个中文教学助手。",
            "input": [{
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "当前页是教材与参考资料页，请用两句话说明应该学什么。Bondy-Murty、West"
                }]
            }]
        });

        let stats = super::collect_external_codex_unicode_stats(&body);

        assert_eq!(stats.text_parts, 2);
        assert!(stats.non_ascii_count > 0);
        assert_eq!(stats.question_mark_count, 0);
        assert_eq!(stats.replacement_char_count, 0);
        assert_ne!(stats.text_hash, "empty");
    }

    #[test]
    fn responses_sse_to_response_value_collects_output_items() {
        let sse = r#"event: response.output_item.done
data: {"type":"response.output_item.done","item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","model":"gpt-5.4","output":[],"usage":{"input_tokens":10,"output_tokens":2}}}

"#;

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_1");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "hello");
    }

    #[test]
    fn responses_sse_to_response_value_handles_crlf_delimiters() {
        // 真实 HTTP SSE 可能使用 \r\n\r\n 分隔事件，解析器必须同时处理两种分隔符，
        // 否则此路径在任何标准上游（含 Codex OAuth HTTPS 后端）下都会 TransformError。
        let sse = "event: response.output_item.done\r\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi\"}]}}\r\n\
\r\n\
event: response.completed\r\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_crlf\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"output\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\r\n\
\r\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_crlf");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "hi");
    }

    #[test]
    fn responses_sse_to_response_value_collects_output_text_deltas() {
        // Codex OAuth 真实文本响应会以 response.output_text.delta 增量下发；
        // 非流式 OpenAI Chat 兼容层必须能把这些 delta 聚合成完整 assistant message。
        let sse = "event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"po\"}\n\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"ng\"}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_delta\",\"status\":\"completed\",\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_delta");
        assert_eq!(response["output"][0]["type"], "message");
        assert_eq!(response["output"][0]["content"][0]["text"], "pong");
    }

    #[test]
    fn responses_sse_to_response_value_keeps_text_deltas_beside_reasoning_item() {
        let sse = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[]}}\n\n\
event: response.output_text.delta\n\
data: {\"type\":\"response.output_text.delta\",\"delta\":\"bounded summary\"}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_reasoning_delta\",\"status\":\"completed\",\"model\":\"deepseek-v4-flash\"}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["type"], "message");
        assert_eq!(
            response["output"][1]["content"][0]["text"],
            "bounded summary"
        );
    }

    #[test]
    fn responses_sse_to_response_value_uses_json_type_for_data_only_events() {
        let sse = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"data-only summary\"}\n\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_data_only\",\"status\":\"completed\",\"model\":\"deepseek-v4-flash\"}}\n\n";

        let response = responses_sse_to_response_value(sse).unwrap();

        assert_eq!(response["id"], "resp_data_only");
        assert_eq!(
            response["output"][0]["content"][0]["text"],
            "data-only summary"
        );
    }

    #[test]
    fn responses_sse_to_response_value_returns_err_on_response_failed() {
        let sse = "event: response.failed\n\
data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"upstream blew up\"}}}\n\n";

        let err = responses_sse_to_response_value(sse).unwrap_err();
        match err {
            ProxyError::TransformError(msg) => assert!(msg.contains("upstream blew up")),
            other => panic!("expected TransformError, got {other:?}"),
        }
    }

    #[test]
    fn responses_sse_to_response_value_errors_when_no_completed_event() {
        let sse = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}\n\n";

        assert!(responses_sse_to_response_value(sse).is_err());
    }

    #[test]
    fn completed_sse_wrapper_contains_final_responses_payload() {
        let response = json!({
            "id": "resp_hosted_tool",
            "status": "completed",
            "model": "deepseek-v4-flash",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "done" }]
            }]
        });

        let body = responses_response_to_completed_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.starts_with("event: response.completed\n"));
        let data_line = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("data line");
        let payload: Value = serde_json::from_str(data_line).expect("sse payload json");
        assert_eq!(payload["type"], "response.completed");
        assert_eq!(payload["response"]["id"], "resp_hosted_tool");
        assert_eq!(
            payload["response"]["output"][0]["content"][0]["text"],
            "done"
        );
    }

    #[test]
    fn full_sse_wrapper_emits_complete_responses_lifecycle() {
        let response = json!({
            "id": "resp_hosted_tool",
            "object": "response",
            "created_at": 1234,
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "rs_resp_hosted_tool",
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "thinking" }]
                },
                {
                    "id": "resp_hosted_tool_msg",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done", "annotations": [] }]
                },
                {
                    "id": "fc_call_0",
                    "type": "function_call",
                    "status": "completed",
                    "call_id": "call_0",
                    "name": "web_search",
                    "arguments": r#"{"query":"test"}"#
                }
            ],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "output_tokens_details": { "reasoning_tokens": 3 }
            }
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        // 生命周期顺序：created → in_progress → items → completed
        assert!(text.starts_with("event: response.created\n"));
        let created_idx = text.find("response.created").expect("created event");
        let in_progress_idx = text
            .find("response.in_progress")
            .expect("in_progress event");
        let reasoning_added_idx = text
            .find("response.output_item.added")
            .expect("reasoning added");
        let message_added_idx = text
            .find("\"id\":\"resp_hosted_tool_msg\"")
            .expect("message item");
        let function_done_idx = text
            .find("response.function_call_arguments.done")
            .expect("function args done");
        let completed_idx = text.find("response.completed").expect("completed event");
        assert!(created_idx < in_progress_idx);
        assert!(in_progress_idx < reasoning_added_idx);
        assert!(reasoning_added_idx < message_added_idx);
        assert!(message_added_idx < function_done_idx);
        assert!(function_done_idx < completed_idx);

        // 每个 item 都有 added 与 done 对（只统计 event: 行，data 里的 type 字段不计）
        assert_eq!(
            text.matches("event: response.output_item.added\n").count(),
            3,
            "one added per output item"
        );
        assert_eq!(
            text.matches("event: response.output_item.done\n").count(),
            3,
            "one done per output item"
        );
        assert_eq!(
            text.matches("event: response.reasoning_summary_text.done\n")
                .count(),
            1
        );
        assert_eq!(
            text.matches("event: response.output_text.done\n").count(),
            1
        );
        // 文本以一次性 delta 重放（与真实流式增量路径一致）
        assert_eq!(
            text.matches("event: response.output_text.delta\n").count(),
            1
        );
        assert_eq!(
            text.matches("event: response.reasoning_summary_text.delta\n")
                .count(),
            1
        );

        // completed 事件携带完整最终 response
        let data_line = text
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("completed data line");
        let payload: Value = serde_json::from_str(data_line).expect("sse payload json");
        assert_eq!(payload["type"], "response.completed");
        assert_eq!(payload["response"]["status"], "completed");
        assert_eq!(payload["response"]["usage"]["output_tokens"], 5);

        // added 使用 in_progress 形态，done 使用最终 completed 形态。
        let events = parse_responses_sse_events(&text);
        let function_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("fc_call_0")
            })
            .expect("function added event");
        let function_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("fc_call_0")
            })
            .expect("function done event");
        assert!(function_added < function_done);
        assert_eq!(events[function_added].1["item"]["status"], "in_progress");
        assert_eq!(events[function_added].1["item"]["arguments"], "");
        assert_eq!(events[function_done].1["item"]["status"], "completed");
        assert_eq!(
            events[function_done].1["item"]["arguments"],
            r#"{"query":"test"}"#
        );
    }

    #[test]
    fn full_sse_wrapper_replays_custom_and_tool_search_input_lifecycle() {
        let response = json!({
            "id": "resp_tools",
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "ctc_custom_0",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_custom",
                    "name": "codex_app__automation_update",
                    "input": r#"{"id":"1"}"#
                },
                {
                    "id": "tsc_0",
                    "type": "tool_search_call",
                    "status": "completed",
                    "call_id": "call_search",
                    "execution": "client",
                    "arguments": { "query": "find tools", "limit": 5 }
                }
            ]
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");
        let events = parse_responses_sse_events(&text);

        let custom_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("ctc_custom_0")
            })
            .expect("custom added event");
        let custom_input_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.custom_tool_call_input.done"
                    && payload["item_id"] == "ctc_custom_0"
            })
            .expect("custom input done event");
        let custom_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("ctc_custom_0")
            })
            .expect("custom done event");
        assert!(custom_added < custom_input_done);
        assert!(custom_input_done < custom_done);
        assert_eq!(events[custom_added].1["item"]["status"], "in_progress");
        assert_eq!(events[custom_added].1["item"]["input"], "");
        assert_eq!(events[custom_input_done].1["input"], r#"{"id":"1"}"#);
        assert_eq!(events[custom_done].1["item"]["status"], "completed");
        assert_eq!(events[custom_done].1["item"]["input"], r#"{"id":"1"}"#);

        let search_added = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.added"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("tsc_0")
            })
            .expect("tool_search added event");
        let search_args_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.function_call_arguments.done" && payload["item_id"] == "tsc_0"
            })
            .expect("tool_search arguments done event");
        let search_done = events
            .iter()
            .position(|(event, payload)| {
                event == "response.output_item.done"
                    && payload.pointer("/item/id").and_then(Value::as_str) == Some("tsc_0")
            })
            .expect("tool_search done event");
        assert!(search_added < search_args_done);
        assert!(search_args_done < search_done);
        assert_eq!(events[search_added].1["item"]["status"], "in_progress");
        assert_eq!(events[search_added].1["item"]["arguments"], json!({}));
        let search_arguments: Value = serde_json::from_str(
            events[search_args_done].1["arguments"]
                .as_str()
                .expect("arguments string"),
        )
        .expect("arguments json");
        assert_eq!(search_arguments, json!({"limit": 5, "query": "find tools"}));
        assert_eq!(events[search_done].1["item"]["status"], "completed");
        assert_eq!(
            events[search_done].1["item"]["arguments"]["query"],
            "find tools"
        );
    }

    #[test]
    fn full_sse_wrapper_handles_empty_output_and_fallback_ids() {
        let response = json!({
            "id": "resp_empty",
            "status": "completed",
            "model": "kimi-k3"
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("event: response.created\n"));
        assert!(text.contains("event: response.in_progress\n"));
        // 无 output：只有 created/in_progress/completed 三个事件
        assert_eq!(text.matches("event: response.").count(), 3);
        // completed 事件是最后一块（事件块以空行结尾）
        let completed_block = text.trim_end().rsplit("\n\n").next().unwrap_or("");
        assert!(completed_block.starts_with("event: response.completed\n"));
    }

    #[test]
    fn full_sse_wrapper_round_trips_through_responses_aggregator() {
        let response = json!({
            "id": "resp_round_trip",
            "status": "completed",
            "model": "kimi-k3",
            "output": [
                {
                    "id": "rs_resp_round_trip",
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "thinking" }]
                },
                {
                    "id": "resp_round_trip_msg",
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done", "annotations": [] }]
                }
            ],
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "output_tokens_details": { "reasoning_tokens": 3 }
            }
        });

        let body = responses_response_to_full_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");
        let parsed = responses_sse_to_response_value(text).expect("round-trip parse");

        assert_eq!(parsed["id"], "resp_round_trip");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["usage"]["output_tokens"], 5);
        assert_eq!(parsed["output"][0]["type"], "reasoning");
        assert_eq!(parsed["output"][1]["type"], "message");
        assert_eq!(parsed["output"][1]["content"][0]["text"], "done");
    }

    #[test]
    fn compaction_sse_wrapper_emits_exactly_one_compaction_item_then_completed() {
        let response = json!({
            "id": "resp_compaction",
            "status": "completed",
            "model": "deepseek-v4-flash",
            "output": [{
                "type": "compaction",
                "encrypted_content": "ocx1:YWJj"
            }]
        });

        let body = responses_response_to_compaction_sse(&response).unwrap();
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("event: response.output_item.done\n"));
        assert!(text.contains("event: response.completed\n"));
        let done_line = text
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("done data line");
        let done: Value = serde_json::from_str(done_line).expect("done payload json");
        assert_eq!(done["type"], "response.output_item.done");
        assert_eq!(done["item"]["type"], "compaction");
        assert!(text.contains("resp_compaction"));
    }

    #[test]
    fn native_responses_sse_is_adapted_to_compaction_sse_without_switching_wire() {
        let upstream = "event: response.output_item.done\n\
data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"deepseek summary\"}]}}\n\n\
event: response.completed\n\
data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_deepseek\",\"model\":\"deepseek-v4-flash\"}}\n\n";
        let responses = responses_sse_to_response_value(upstream).expect("responses value");
        let compaction =
            crate::proxy::providers::transform_codex_chat::responses_to_compaction_response(
                responses,
            )
            .expect("compaction response");
        let body = responses_response_to_compaction_sse(&compaction).expect("compaction sse");
        let text = std::str::from_utf8(&body).expect("valid sse utf8");

        assert!(text.contains("\"type\":\"compaction\""));
        assert!(text.contains("event: response.completed\n"));
        assert!(text.contains("resp_deepseek"));
    }

    #[test]
    fn codex_proxy_forward_error_points_to_upstream_connection() {
        let error = ProxyError::ForwardFailed("连接失败: dns lookup failed".to_string());
        let body = codex_proxy_error_json("OpenAI Official", "gpt-5.6-sol", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(!message.contains("CC Switch local proxy failed"));
        assert!(message.contains("OpenAI Codex upstream connection failed"));
        assert!(message.contains("OpenAI Official"));
        assert!(message.contains("gpt-5.6-sol"));
        assert!(message.contains("/responses"));
        assert!(message.contains("dns lookup failed"));
        assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
        assert_eq!(body["error"]["source"], "ccsm");
        assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
        assert_eq!(body["error"]["provider"], "OpenAI Official");
        assert_eq!(body["error"]["model"], "gpt-5.6-sol");
    }

    #[test]
    fn codex_responses_account_capability_error_names_the_upstream() {
        let error = ProxyError::UpstreamError {
            status: 400,
            body: Some(
                json!({"error": {
                    "type": "invalid_request_error",
                    "message": "gpt-6.2-sol requires Responses for tool calls; this account only supports Chat Completions"
                }})
                .to_string(),
            ),
        };
        let body = codex_proxy_error_json("Sublyx", "gpt-6.2-sol", "/responses", &error);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("account capability mismatch"));
        assert!(!message.contains("CC Switch local proxy failed"));
        assert!(message.contains("Provider: Sublyx"));
        assert!(message.contains("endpoint: /responses"));
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(codex_proxy_error_status("/responses", &error), StatusCode::BAD_REQUEST);
        assert_eq!(error.retry_after_secs(), None);
    }

    async fn codex_error_test_context() -> RequestContext {
        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        RequestContext::new_with_provider(
            &state,
            &json!({"model": "gpt-image-2"}),
            &HeaderMap::new(),
            AppType::Codex,
            "Codex",
            "codex",
            Provider::with_id(
                "codex-test".to_string(),
                "OpenAI Official".to_string(),
                json!({}),
                None,
            ),
        )
        .await
        .expect("Codex request context")
    }

    #[tokio::test]
    async fn codex_local_transport_502_is_marked_for_text_and_image_responses() {
        for endpoint in ["/responses", "/v1/images/generations", "/v1/images/edits"] {
            let ctx = codex_error_test_context().await;
            let response = build_codex_proxy_error_response(
                &ctx,
                endpoint,
                &ProxyError::ForwardFailed("TLS handshake failed".to_string()),
            )
            .expect("Codex error response");
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
            assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
            assert_eq!(body["error"]["source"], "ccsm");
            assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
            assert_eq!(body["error"]["provider"], "OpenAI Official");
            assert_eq!(body["error"]["model"], "gpt-image-2");
            assert_eq!(body["error"]["endpoint"], endpoint);
            assert!(body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("TLS handshake failed"));
            assert!(body["error"]["param"].is_null());
        }
    }

    #[tokio::test]
    async fn codex_chat_local_transport_502_has_canonical_source_metadata() {
        let ctx = codex_error_test_context().await;
        let response = build_chat_proxy_error_response(
            &ctx,
            "/v1/chat/completions",
            &ProxyError::ForwardFailed("connection refused".to_string()),
        )
        .expect("Chat error response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
        assert_eq!(body["error"]["source"], "ccsm");
        assert_eq!(body["error"].get("upstream_status"), Some(&Value::Null));
        assert_eq!(body["error"]["param"], Value::Null);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("connection refused"));
    }

    #[tokio::test]
    async fn codex_converted_html_error_keeps_status_and_retry_after_without_markup() {
        for status_code in [502, 520, 524] {
            for to_responses in [false, true] {
                let ctx = codex_error_test_context().await;
                let status = StatusCode::from_u16(status_code).unwrap();
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "text/html; charset=UTF-8".parse().unwrap());
                headers.insert("retry-after", "120".parse().unwrap());
                headers.insert("cf-ray", "redacted-ray-KUL".parse().unwrap());
                let html = Bytes::from_static(
                    b"<!DOCTYPE html><html><body>redacted diagnostic marker</body></html>",
                );
                headers.insert("content-length", html.len().to_string().parse().unwrap());
                let upstream =
                    crate::proxy::hyper_client::ProxyResponse::buffered(status, headers, html);
                let response = if to_responses {
                    super::handle_codex_chat_error_response(upstream, &ctx, status, None).await
                } else {
                    super::handle_codex_responses_error_response(upstream, &ctx, status).await
                }
                .expect("converted error response");
                assert_eq!(response.status(), status);
                assert_eq!(response.headers()["content-type"], "application/json");
                assert_eq!(response.headers()["retry-after"], "120");
                assert_eq!(response.headers()["cf-ray"], "redacted-ray-KUL");
                assert!(!response.headers().contains_key("content-length"));
                let bytes = response.into_body().collect().await.unwrap().to_bytes();
                let body: Value = serde_json::from_slice(&bytes).expect("JSON error");
                let message = body["error"]["message"].as_str().unwrap();
                assert!(message.contains("HTML error page"), "{message}");
                assert!(
                    message.contains(&format!("HTTP {status_code}")),
                    "{message}"
                );
                assert!(!message.contains("<!DOCTYPE"), "{message}");
                assert!(!message.contains("redacted diagnostic marker"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn codex_upstream_http_502_keeps_upstream_identity() {
        let ctx = codex_error_test_context().await;
        let response = build_codex_proxy_error_response(
            &ctx,
            "/responses",
            &ProxyError::UpstreamError {
                status: 502,
                body: Some(
                    json!({"error":{"message":"gateway unavailable","code":"upstream_failure"}})
                        .to_string(),
                ),
            },
        )
        .expect("Codex error response");
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["upstream_status"], 502);
        assert!(!body["error"].as_object().unwrap().contains_key("source"));
        assert_eq!(body["error"]["code"], "upstream_failure");
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gateway unavailable"));
    }

    #[tokio::test]
    async fn codex_response_pending_keeps_424_nonretryable_without_retry_after() {
        let ctx = codex_error_test_context().await;
        let response = build_codex_proxy_error_response(
            &ctx,
            "/responses",
            &ProxyError::ResponsePending("upstream response not received".to_string()),
        )
        .expect("Codex error response");
        assert_eq!(response.status(), StatusCode::FAILED_DEPENDENCY);
        assert!(!response
            .headers()
            .contains_key(axum::http::header::RETRY_AFTER));
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(body["error"]["code"], "cc_switch_response_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
        assert!(!body["error"].as_object().unwrap().contains_key("source"));
    }

    #[test]
    fn codex_proxy_internal_error_keeps_local_proxy_classification() {
        let error = ProxyError::Internal("failed to serialize local response".to_string());
        let body = codex_proxy_error_json("DeepSeek", "deepseek-chat", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("CC Switch local proxy failed"));
        assert!(message.contains("failed to serialize local response"));
    }

    #[test]
    fn codex_image_response_pending_is_result_unknown_and_not_retryable() {
        let error = ProxyError::ResponsePending(
            "connection_closed_before_message_completed after request upload".to_string(),
        );
        let endpoint = "/v1/images/edits";
        let body = codex_proxy_error_json("OpenAI Official", "gpt-image-2", endpoint, &error);

        assert_eq!(
            codex_proxy_error_status(endpoint, &error),
            StatusCode::FAILED_DEPENDENCY
        );
        assert_eq!(body["error"]["code"], "cc_switch_image_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
        assert!(body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("must not be replayed automatically"));
    }

    #[test]
    fn codex_responses_pending_is_result_unknown_not_fake_rate_limit() {
        let error = ProxyError::ResponsePending(
            "connection_closed_before_message_completed after request upload".to_string(),
        );
        let endpoint = "/responses";
        let body = codex_proxy_error_json("OpenAI Official", "gpt-5.6-sol", endpoint, &error);

        assert_eq!(
            codex_proxy_error_status(endpoint, &error),
            StatusCode::FAILED_DEPENDENCY
        );
        assert_eq!(body["error"]["code"], "cc_switch_response_result_unknown");
        assert_eq!(body["error"]["retryable"], false);
    }

    /// 验证 MultiRouter 请求失败时，usage/error 归因回到已命中的 route provider。
    #[test]
    fn codex_forward_error_logging_resolves_multirouter_route_provider() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "routes": [{
                        "id": "openai-official",
                        "label": "OpenAI Official",
                        "enabled": true,
                        "targetProviderId": "codex-official",
                        "match": { "models": ["gpt-5.5"], "prefixes": ["gpt-"] },
                        "upstream": {
                            "apiFormat": "openai_responses",
                            "auth": { "source": "provider_config" }
                        }
                    }]
                }
            }),
            None,
        );
        db.save_provider("codex", &router).expect("save router");

        let target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official Backup".to_string(),
            json!({
                "base_url": "https://chatgpt.com/backend-api/codex",
                "auth": { "source": "managed_codex_oauth" }
            }),
            None,
        );
        db.save_provider("codex", &target).expect("save target");

        let state = build_state(db);
        let resolved = resolve_forward_error_provider_for_logging(
            &state,
            &AppType::Codex,
            "codex",
            "gpt-5.5",
            &router,
        );

        assert_eq!(resolved.id, "codex-router::route::openai-official");
        assert_eq!(resolved.name, "OpenAI Official");
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://chatgpt.com/backend-api/codex"
        );
        assert_eq!(
            resolved.settings_config["codexResolvedRouteId"],
            "openai-official"
        );
    }

    #[test]
    fn codex_proxy_upstream_error_normalizes_nonstandard_body() {
        let error = ProxyError::UpstreamError {
            status: 502,
            body: Some(
                r#"{"base_resp":{"status_code":2013,"status_msg":"upstream gateway failed"}}"#
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("MiniMax", "abab6.5s", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("upstream_status: HTTP 502"));
        assert!(message.contains("upstream gateway failed"));
        assert_eq!(body["error"]["code"], 2013);
        assert_eq!(body["error"]["upstream_status"], 502);
    }

    #[test]
    fn codex_responses_http_error_types_plaintext_period_limit() {
        let error = ProxyError::UpstreamError {
            status: 403,
            body: Some("daily usage limit exceeded".to_owned()),
        };

        let body = codex_proxy_error_json("Test Provider", "test-model", "/responses", &error);
        let projected = &body["error"];
        assert_eq!(projected["type"], "usage_limit_reached");
        assert_eq!(projected["code"], "usage_limit_reached");
        assert_eq!(projected["upstream_status"], 403);
        assert_eq!(projected["provider"], "Test Provider");
        assert!(projected["message"]
            .as_str()
            .unwrap()
            .contains("daily usage limit exceeded"));
        assert_eq!(
            super::super::providers::codex_terminal::deferred_usage_limit_period("error", &body)
                .map(|period| period.as_str()),
            Some("Daily")
        );

        let image = codex_proxy_error_json(
            "Test Provider",
            "test-model",
            "/v1/images/generations",
            &error,
        );
        assert_eq!(image["error"]["code"], "cc_switch_upstream_error");
    }

    #[test]
    fn codex_responses_http_error_keeps_period_limit_rejections_ineligible() {
        use super::super::providers::codex_terminal::deferred_usage_limit_period;

        for extra in [
            json!({ "retryable": false }),
            json!({ "additionalDetails": "Access denied" }),
            json!({ "additionalDetails": "Billing failed" }),
        ] {
            let mut upstream_error = extra.as_object().unwrap().clone();
            upstream_error.insert("message".to_owned(), json!("Daily usage limit exceeded."));
            upstream_error.insert("type".to_owned(), json!("usage_limit_reached"));
            upstream_error.insert("code".to_owned(), json!("usage_limit_reached"));
            let payload = json!({ "error": upstream_error });
            assert_eq!(deferred_usage_limit_period("error", &payload), None);

            let body = codex_proxy_error_json(
                "Test Provider",
                "test-model",
                "/responses?stream=true",
                &ProxyError::UpstreamError {
                    status: 429,
                    body: Some(payload.to_string()),
                },
            );
            assert_eq!(body["error"]["code"], "usage_limit_reached");
            assert_eq!(body["error"]["retryable"], false);
            assert_eq!(deferred_usage_limit_period("error", &body), None);
        }
    }

    #[test]
    fn codex_proxy_html_error_is_upstream_guidance_not_a_local_proxy_failure() {
        for status in [502, 520, 524] {
            let body = codex_proxy_error_json(
                "Gateway Provider",
                "test-model",
                "/responses",
                &ProxyError::UpstreamError {
                    status,
                    body: Some(
                        "<!DOCTYPE html><html><body>redacted diagnostic marker</body></html>"
                            .to_string(),
                    ),
                },
            );
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("HTML error page"), "{message}");
            assert!(message.contains(&format!("HTTP {status}")), "{message}");
            assert!(
                !message.contains("CC Switch local proxy failed"),
                "{message}"
            );
            assert!(!message.contains("<!DOCTYPE"), "{message}");
            assert!(!message.contains("redacted diagnostic marker"), "{message}");
            assert_eq!(body["error"]["upstream_status"], status);
            assert_eq!(body["error"]["provider"], "Gateway Provider");
            assert_eq!(body["error"]["model"], "test-model");
            assert_eq!(body["error"]["endpoint"], "/responses");
        }
    }

    #[test]
    fn codex_proxy_413_points_to_upstream_not_local_proxy() {
        // 模拟上游渠道商 nginx 因 client_max_body_size 返回的 413 HTML 页面
        // （见 issue #666：长上下文 / 大图 / 大日志撞上游体积上限）
        let error = ProxyError::UpstreamError {
            status: 413,
            body: Some(
                "<html>\r\n<head><title>413 Request Entity Too Large</title></head>\r\n\
                 <body>\r\n<center><h1>413 Request Entity Too Large</h1></center>\r\n\
                 <hr><center>nginx/1.29.6</center>\r\n</body>\r\n</html>"
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("HCAI", "gpt-5.5", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        // 不再误导成「本地代理失败」
        assert!(!message.contains("CC Switch local proxy failed"));
        // 明确指向上游 + 体积超限 + 可操作指引
        assert!(message.contains("413"));
        assert!(message.to_lowercase().contains("upstream"));
        assert!(message.contains("/compact"));
        // 关键：不把整段 nginx HTML 回显给用户
        assert!(!message.contains("<html>"));
        assert!(!message.contains("nginx/1.29.6"));
        // 结构化字段仍然保留，便于程序化消费 / UI 呈现
        assert_eq!(body["error"]["upstream_status"], 413);
        assert_eq!(body["error"]["provider"], "HCAI");
        assert_eq!(body["error"]["model"], "gpt-5.5");
        assert_eq!(body["error"]["endpoint"], "/responses");
    }

    #[test]
    fn codex_proxy_explains_opencode_zen_free_tier_rejection() {
        let error = ProxyError::UpstreamError {
            status: 403,
            body: Some(
                r#"{"type":"FreeTierError","message":"OpenCode's free tier can only be used from within OpenCode"}"#
                    .to_string(),
            ),
        };
        let body = codex_proxy_error_json("OpenCode Zen", "space-bunny-free", "/responses", &error);

        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("official OpenCode client"));
        assert!(message.contains("User-Agent or session headers cannot grant access"));
        assert!(message.contains("https://opencode.ai/zen/v1"));
        assert!(message.contains("Provider: OpenCode Zen"));
        assert!(!message.contains("CC Switch local proxy failed"));
        assert_eq!(body["error"]["upstream_status"], 403);
    }

    #[test]
    fn external_models_response_only_exposes_profile_backend_models() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": "https://selected.example/v1",
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save selected provider");
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "other".to_string(),
                "Other".to_string(),
                json!({
                    "base_url": "https://other.example/v1",
                    "api_key": "sk-other",
                    "models": ["hidden-model"]
                }),
                None,
            ),
        )
        .expect("save other provider");
        external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("default-visible".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"visible-model"));
        assert!(ids.contains(&"default-visible"));
        assert!(!ids.contains(&"hidden-model"));
    }

    #[test]
    fn external_models_response_treats_canonical_catalog_as_complete_inventory() {
        for (models, expected) in [
            (json!([]), Vec::<&str>::new()),
            (
                json!([
                    { "model": "included", "contextWindow": 262144 },
                    { "model": "excluded", "enabled": false }
                ]),
                vec!["included"],
            ),
        ] {
            let db = Arc::new(Database::memory().expect("memory db"));
            db.save_provider(
                "codex",
                &Provider::with_id(
                    "catalog-provider".to_string(),
                    "Catalog Provider".to_string(),
                    json!({
                        "model": "stale-model",
                        "defaultModel": "stale-default",
                        "models": ["stale-list-model", "excluded"],
                        "modelList": [{ "id": "stale-object-model" }],
                        "modelCatalog": { "models": models },
                        "model_catalog": { "models": [{ "model": "stale-legacy-catalog" }] }
                    }),
                    None,
                ),
            )
            .expect("save provider");
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type: ExternalOpenAiApiBackendType::Provider,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("catalog-provider".to_string()),
                    route_id: None,
                    default_model: Some("excluded".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db);

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let ids = response["data"]
                .as_array()
                .expect("data array")
                .iter()
                .filter_map(|model| model.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>();

            assert_eq!(ids, expected);
        }
    }

    #[test]
    fn external_models_response_recovers_absent_or_malformed_catalog_inventory() {
        for catalog in [None, Some(json!({ "models": "malformed" }))] {
            let db = Arc::new(Database::memory().expect("memory db"));
            let mut settings = json!({
                "models": ["legacy-model"],
                "modelList": [{ "id": "legacy-object-model" }],
                "defaultModel": "provider-default"
            });
            if let Some(catalog) = catalog {
                settings["modelCatalog"] = catalog;
            }
            db.save_provider(
                "codex",
                &Provider::with_id(
                    "legacy-provider".to_string(),
                    "Legacy Provider".to_string(),
                    settings,
                    None,
                ),
            )
            .expect("save provider");
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type: ExternalOpenAiApiBackendType::Provider,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("legacy-provider".to_string()),
                    route_id: None,
                    default_model: Some("profile-default".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db);

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let ids = response["data"]
                .as_array()
                .expect("data array")
                .iter()
                .filter_map(|model| model.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>();

            assert_eq!(
                ids,
                vec![
                    "legacy-model",
                    "legacy-object-model",
                    "profile-default",
                    "provider-default"
                ]
            );
        }
    }

    fn external_models_reasoning_fixture() -> Value {
        json!({
            "schemaVersion": 2,
            "supportStatus": "confirmed_supported",
            "controlKind": "graded",
            "supportedEfforts": ["low", "high", "max"],
            "defaultEffort": "max",
            "disableAllowed": false,
            "upstream": {
                "format": "reasoning_object",
                "parameter": "reasoning.effort",
                "effortMap": {}
            },
            "source": "detection"
        })
    }

    #[test]
    fn external_models_response_omits_ambiguous_catalog_inventory() {
        let provider = Provider::with_id(
            "ambiguous-catalog".to_string(),
            "Ambiguous Catalog".to_string(),
            json!({"modelCatalog": {"models": [
                {"model": "duplicate", "displayName": "First"},
                {"model": "duplicate", "displayName": "Second"},
                {"model": "excluded", "enabled": false},
                {"model": "included"}
            ]}}),
            None,
        );
        let entries = super::external_provider_model_entries(
            &provider,
            &external_provider_backend_profile(&provider.id),
        );
        let ids = entries
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["included"]);
    }

    #[test]
    fn external_provider_model_listing_indexes_the_canonical_catalog_once() {
        use crate::codex_multirouter::catalog::take_catalog_row_visits;

        for size in [8, 512] {
            let models = (0..size)
                .map(|index| {
                    json!({
                        "model": format!("fixture-{index}"),
                        "displayName": "Fixture",
                        "enabled": index % 2 == 0
                    })
                })
                .collect::<Vec<_>>();
            let provider = Provider::with_id(
                "catalog-fixture".to_string(),
                "Catalog Fixture".to_string(),
                json!({"modelCatalog": {"models": models}}),
                None,
            );
            take_catalog_row_visits();
            let entries = super::external_provider_model_entries(
                &provider,
                &external_provider_backend_profile(&provider.id),
            );
            assert_eq!(take_catalog_row_visits(), size);
            assert_eq!(entries.len(), size / 2);
            assert_eq!(entries[0]["id"], "fixture-0");
            assert_eq!(entries[0]["displayName"], "Fixture");
        }
    }

    #[test]
    fn external_codex_router_model_listing_keeps_prefix_only_routes_after_model_routes() {
        let provider = Provider::with_id(
            "legacy-router".to_string(),
            "Legacy Router".to_string(),
            json!({
                "codexRouting": {
                    "routes": [
                        {
                            "id": "model-route",
                            "match": { "models": ["model-route"] }
                        },
                        {
                            "id": "prefix-route",
                            "match": { "prefixes": ["prefix-route-"] }
                        }
                    ]
                }
            }),
            None,
        );
        let mut profile = external_provider_backend_profile(&provider.id);
        profile.default_model = None;

        let state = build_state(Arc::new(Database::memory().expect("memory db")));
        let entries = super::external_codex_router_model_entries(&state, &provider, &profile)
            .expect("router model entries");
        let ids = entries
            .iter()
            .filter_map(|entry| entry.get("id").and_then(Value::as_str))
            .collect::<Vec<_>>();

        assert!(ids.contains(&"model-route"));
        assert!(ids.contains(&"prefix-route-"));
    }

    #[test]
    fn external_models_response_requires_current_reasoning_evidence() {
        for base_url in [
            "https://openrouter.ai/api/v1",
            "https://api.sublyx.org/v1",
            "https://vllm.local/v1",
            "https://api.deepseek.com/v1",
            "https://api.z.ai/api/paas/v4",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
        ] {
            let mut reasoning = external_models_reasoning_fixture();
            reasoning["evidenceScope"] = serde_json::to_value(
                crate::reasoning_capabilities::reasoning_evidence_scope(base_url, "wire-model")
                    .expect("current scope"),
            )
            .expect("serialize scope");
            let mut provider = Provider::with_id(
                "external-evidence".to_string(),
                "External Evidence".to_string(),
                json!({
                    "base_url": base_url,
                    "modelCatalog": {"models": [{
                        "model": "public-model",
                        "upstreamModel": "wire-model",
                        "reasoning": reasoning
                    }]}
                }),
                None,
            );
            let profile = external_provider_backend_profile(&provider.id);
            let current = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(
                current[0]["reasoning"]["defaultEffort"], "max",
                "{base_url}"
            );
            assert!(current[0]["reasoning"].get("evidenceScope").is_none());

            provider.settings_config["base_url"] = json!("https://different.example/v1");
            let moved = super::external_provider_model_entries(&provider, &profile);
            assert!(
                moved[0].get("reasoning").is_none(),
                "stale endpoint: {base_url}"
            );

            provider.settings_config["base_url"] = json!(base_url);
            provider.settings_config["modelCatalog"]["models"][0]["upstreamModel"] =
                json!("different-wire-model");
            let rebound = super::external_provider_model_entries(&provider, &profile);
            assert!(
                rebound[0].get("reasoning").is_none(),
                "stale wire: {base_url}"
            );

            provider.settings_config["modelCatalog"]["models"][0]["reasoning"]["source"] =
                json!("user");
            let explicit = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(explicit[0]["reasoning"]["defaultEffort"], "max");
        }
    }

    #[test]
    fn external_models_response_legacy_lists_keep_explicit_but_not_stale_reasoning() {
        for list_key in ["models", "modelList"] {
            let mut reasoning = external_models_reasoning_fixture();
            reasoning
                .as_object_mut()
                .expect("reasoning object")
                .remove("source");
            let mut provider = Provider::with_id(
                "legacy-list".to_string(),
                "Legacy List".to_string(),
                json!({"base_url": "https://openrouter.ai/api/v1"}),
                None,
            );
            provider.settings_config[list_key] = json!([{
                "id": "legacy-public-model", "upstreamModel": "wire-model", "reasoning": reasoning,
            }]);
            let mut profile = external_provider_backend_profile(&provider.id);
            profile.default_model = None;
            let explicit = super::external_provider_model_entries(&provider, &profile);
            assert_eq!(
                explicit[0]["reasoning"]["defaultEffort"], "max",
                "{list_key}"
            );
            provider.settings_config[list_key][0]["reasoning"]["source"] = json!("detection");
            let automatic = super::external_provider_model_entries(&provider, &profile);
            assert!(automatic[0].get("reasoning").is_none(), "{list_key}");
            provider.settings_config["modelCatalog"] = json!({"models": []});
            let empty = super::external_provider_model_entries(&provider, &profile);
            assert!(empty.is_empty(), "{list_key}");
        }
    }

    #[test]
    fn external_models_response_uses_current_wire_provider_reasoning() {
        let mut reasoning = external_models_reasoning_fixture();
        reasoning["source"] = json!("user");
        let mut provider = Provider::with_id(
            "wire-provider".to_string(),
            "Wire Provider".to_string(),
            json!({
                "base_url": "https://api.sublyx.org/v1",
                "modelCatalog": {"models": [{
                    "id": "incorrect-secondary-id",
                    "model": "friendly-alias",
                    "upstreamModel": "gpt-5.4",
                    "reasoning": reasoning
                }]}
            }),
            None,
        );
        let profile = external_provider_backend_profile(&provider.id);
        let sublyx = super::external_provider_model_entries(&provider, &profile);
        assert_eq!(sublyx[0]["id"], "friendly-alias");
        assert_eq!(
            sublyx[0]["reasoning"]["supportedEfforts"],
            json!(["low", "high", "max"])
        );
        assert_eq!(sublyx[0]["reasoning"]["defaultEffort"], "max");
        assert_eq!(
            sublyx[0]["reasoning"]["upstream"]["effortMap"]["max"],
            "max"
        );
        provider.settings_config["base_url"] = json!("https://openrouter.ai/api/v1");
        let openrouter = super::external_provider_model_entries(&provider, &profile);
        assert_eq!(
            openrouter[0]["reasoning"]["supportedEfforts"],
            json!(["low", "high", "max"])
        );
        assert_eq!(openrouter[0]["reasoning"]["defaultEffort"], "max");
    }

    #[test]
    fn external_models_response_legacy_router_rejects_stale_and_excluded_catalog_evidence() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let mut provider = Provider::with_id(
            "legacy-router".to_string(),
            "Legacy Router".to_string(),
            json!({
                "base_url": "https://openrouter.ai/api/v1",
                "modelCatalog": {"models": [{
                    "model": "public-model", "reasoning": external_models_reasoning_fixture()
                }]},
                "codexRouting": {"enabled": true, "routes": [{
                    "id": "legacy", "match": {"models": ["public-model"]}
                }]}
            }),
            None,
        );
        db.save_provider("codex", &provider)
            .expect("save legacy router");
        let state = build_state(db.clone());
        let mut profile = external_provider_backend_profile(&provider.id);
        profile.backend_type = ExternalOpenAiApiBackendType::CodexRouterRoute;
        profile.default_model = None;
        let stale = external_openai_api_models_response(&state, &profile).expect("legacy models");
        assert!(stale["data"][0].get("reasoning").is_none());

        provider.settings_config["modelCatalog"]["models"][0]["enabled"] = json!(false);
        db.save_provider("codex", &provider)
            .expect("save excluded row");
        let excluded =
            external_openai_api_models_response(&state, &profile).expect("excluded models");
        assert_eq!(excluded["data"], json!([]));

        provider.settings_config["model_catalog"] =
            provider.settings_config["modelCatalog"].clone();
        provider.settings_config["modelCatalog"] = json!({"models": []});
        db.save_provider("codex", &provider)
            .expect("save empty canonical catalog");
        let empty = external_openai_api_models_response(&state, &profile).expect("empty models");
        assert_eq!(empty["data"], json!([]));
    }

    #[test]
    fn external_models_response_reads_provider_model_catalog_object() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-openai-backup".to_string(),
                "OpenAI Official Backup".to_string(),
                json!({
                    "base_url": "https://chatgpt.com/backend-api/codex",
                    "defaultModel": "gpt-5.4-mini",
                    "modelCatalog": {
                        "models": [
                            {
                                "model": "gpt-5.5",
                                "contextWindow": 272000,
                                "inputModalities": ["text", "image"],
                                "supportsParallelToolCalls": false,
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["low", "high", "xhigh", "max"],
                                    "defaultEffort": "max",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "string",
                                        "parameter": "reasoning_effort",
                                        "effortMap": {}
                                    },
                                    "codexUltraOrchestration": { "enabled": true },
                                    "source": "user",
                                    "providerKey": "REDACTED_PROVIDER",
                                    "outputFormat": "REDACTED_OUTPUT_FORMAT",
                                    "evidence": [{ "detail": "REDACTED_EVIDENCE" }]
                                },
                                "apiKey": "REDACTED_KEY",
                                "baseUrl": "https://redacted.example/v1"
                            },
                            { "model": "gpt-5.4" },
                            { "model": "gpt-5.4-mini" },
                            { "model": "gpt-5.3-codex-spark" },
                            {
                                "model": "malformed-capabilities",
                                "inputModalities": { "secret": "REDACTED_MODALITIES" },
                                "supportsParallelToolCalls": "REDACTED_PARALLEL",
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["ultra"],
                                    "defaultEffort": "ultra",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "string",
                                        "parameter": "reasoning_effort",
                                        "effortMap": { "ultra": "ultra" }
                                    }
                                }
                            },
                            {
                                "model": "text-only-explicit",
                                "supportsImage": false
                            }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("codex-openai-backup".to_string()),
                route_id: None,
                default_model: Some("gpt-5.4-mini".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"gpt-5.5"));
        assert!(ids.contains(&"gpt-5.4"));
        assert!(ids.contains(&"gpt-5.4-mini"));
        assert!(ids.contains(&"gpt-5.3-codex-spark"));

        let gpt55 = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("gpt-5.5"))
            .expect("gpt-5.5 model entry");
        assert_eq!(
            gpt55.get("context_window").and_then(|value| value.as_u64()),
            Some(272_000)
        );
        assert_eq!(
            gpt55
                .get("max_context_window")
                .and_then(|value| value.as_u64()),
            Some(272_000)
        );
        assert_eq!(gpt55["input_modalities"], json!(["text", "image"]));
        assert_eq!(gpt55["supports_parallel_tool_calls"], json!(false));
        assert_eq!(
            gpt55["reasoning"]["supportedEfforts"],
            json!(["low", "high", "xhigh", "max"])
        );
        assert_eq!(gpt55["reasoning"]["defaultEffort"], json!("max"));
        assert_eq!(
            gpt55["reasoning"]["codexUltraOrchestration"],
            json!({ "enabled": true })
        );
        assert_eq!(
            gpt55["reasoning"]["upstream"]["effortMap"]["max"],
            json!("max")
        );
        let malformed = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model["id"] == "malformed-capabilities")
            .expect("malformed-capability model remains in inventory");
        assert!(malformed.get("reasoning").is_none());
        assert!(malformed.get("input_modalities").is_none());
        assert!(malformed.get("supports_parallel_tool_calls").is_none());
        let text_only = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .find(|model| model["id"] == "text-only-explicit")
            .expect("text-only model entry");
        assert_eq!(text_only["supports_image"], json!(false));
        assert_eq!(text_only["supportsImage"], json!(false));
        assert!(!response.to_string().contains("REDACTED_"));
        assert!(!response.to_string().contains("https://redacted.example"));
    }

    #[test]
    fn external_models_response_reads_codex_router_model_catalog_context() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "deepseek-provider".to_string(),
                "DeepSeek".to_string(),
                json!({
                    "base_url": "https://api.deepseek.example/v1",
                    "auth": { "OPENAI_API_KEY": "secret" },
                    "modelCatalog": {
                        "models": [
                            {
                                "model": "deepseek-v4-flash",
                                "contextWindow": 1000000,
                                "inputModalities": ["text", "image"],
                                "supportsParallelToolCalls": false,
                                "reasoning": {
                                    "schemaVersion": 2,
                                    "supportStatus": "confirmed_supported",
                                    "controlKind": "graded",
                                    "supportedEfforts": ["low", "high", "max"],
                                    "defaultEffort": "max",
                                    "disableAllowed": false,
                                    "upstream": {
                                        "format": "reasoning_object",
                                        "parameter": "reasoning.effort",
                                        "effortMap": {}
                                    },
                                    "outputFormat": "reasoning_content"
                                }
                            },
                            { "model": "deepseek-v4-pro", "contextWindow": 262144 }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save target provider");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "modelCatalog": {
                        "models": [{ "model": "stale-router-model", "contextWindow": 8192 }]
                    },
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "targetProviderId": "deepseek-provider",
                            "modelSelection": { "mode": "all" }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        for backend_type in [
            ExternalOpenAiApiBackendType::Provider,
            ExternalOpenAiApiBackendType::CodexRouterRoute,
        ] {
            external_openai_api::update_profile(
                &db,
                ExternalOpenAiApiProfileUpdate {
                    enabled: true,
                    backend_type,
                    app_type: Some("codex".to_string()),
                    provider_id: Some("codex-router".to_string()),
                    route_id: None,
                    default_model: Some("deepseek-v4-flash".to_string()),
                    listen_address: None,
                    listen_port: None,
                },
            )
            .expect("save profile");
            let profile = external_openai_api::load_profile(&db).expect("load profile");
            let state = build_state(db.clone());

            let response = external_openai_api_models_response(&state, &profile).expect("models");
            let data = response["data"].as_array().expect("data array");
            let deepseek = data
                .iter()
                .find(|model| {
                    model.get("id").and_then(|id| id.as_str()) == Some("deepseek-v4-flash")
                })
                .expect("deepseek entry");
            let deepseek_pro = data
                .iter()
                .find(|model| model.get("id").and_then(|id| id.as_str()) == Some("deepseek-v4-pro"))
                .expect("deepseek pro entry");

            assert_eq!(
                deepseek
                    .get("context_window")
                    .and_then(|value| value.as_u64()),
                Some(1_000_000)
            );
            assert_eq!(
                deepseek_pro
                    .get("context_window")
                    .and_then(|value| value.as_u64()),
                Some(262_144)
            );
            assert_eq!(deepseek["input_modalities"], json!(["text", "image"]));
            assert_eq!(deepseek["supports_parallel_tool_calls"], json!(false));
            assert_eq!(
                deepseek["reasoning"]["supportedEfforts"],
                json!(["low", "high", "max"])
            );
            assert_eq!(
                deepseek["reasoning"]["upstream"]["parameter"],
                json!("reasoning.effort")
            );
            assert_eq!(
                deepseek["reasoning"]["outputFormat"],
                json!("reasoning_content")
            );
            assert!(data.iter().all(|model| {
                model.get("id").and_then(|id| id.as_str()) != Some("stale-router-model")
            }));
        }
    }

    #[test]
    fn external_models_response_uses_dynamic_managed_codex_oauth_catalog() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-official".to_string(),
                "OpenAI Official".to_string(),
                json!({
                    "defaultModel": "gpt-5.6-sol",
                    "modelCatalog": {
                        "models": [
                            { "model": "gpt-5.6-sol", "contextWindow": 372000 },
                            { "model": "gpt-5.6-terra", "contextWindow": 372000 }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("codex".to_string()),
                provider_id: Some("codex-official".to_string()),
                route_id: None,
                default_model: Some("gpt-5.6-sol".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("save profile");
        let profile = external_openai_api::load_profile(&db).expect("load profile");
        let state = build_state(db);

        let response = external_openai_api_models_response(&state, &profile).expect("models");
        let ids: Vec<_> = response["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"gpt-5.6-sol"));
        assert!(ids.contains(&"gpt-5.6-terra"));
        assert!(!ids.contains(&"gpt-5.5"));
        assert!(!ids.contains(&"gpt-5.3-codex-spark"));
    }

    #[test]
    /// External API 临时物化官方 OAuth provider 时必须保留动态目录，不能覆盖回旧模型名单。
    fn external_codex_official_oauth_provider_preserves_dynamic_catalog() {
        let provider = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({
                "defaultModel": "gpt-5.6-sol",
                "modelCatalog": {
                    "models": [{ "model": "gpt-5.6-sol", "contextWindow": 372000 }]
                }
            }),
            None,
        );
        let expected_settings = provider.settings_config.clone();

        let synthetic = build_external_codex_official_oauth_provider(provider);

        assert_eq!(synthetic.settings_config, expected_settings);
        assert_eq!(
            synthetic
                .meta
                .and_then(|meta| meta.provider_type)
                .as_deref(),
            Some("codex_oauth")
        );
    }

    #[test]
    /// 内置 Image Gen 的模型名是 `gpt-image-*`，旧 router 可能只把 official route
    /// 写成 `gpt-5.x` 文本匹配；图片请求仍应能找到 official OAuth route，且不能继承
    /// 文本 route 的 upstreamModel 覆盖。
    fn image_generation_resolves_managed_official_route_without_text_model_override() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "gpt-5.5" },
                        { "model": "deepseek-v4-flash" }
                    ]
                },
                "codexRouting": {
                    "enabled": true,
                    "routes": [
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example/v1",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" },
                                "upstreamModel": "deepseek-chat"
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["gpt-5.5"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "gpt-5.5"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider")
        .expect("managed official route");

        assert_eq!(
            resolved
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            crate::proxy::providers::codex_route_persistent_provider(&resolved),
            ("codex-router", "OpenAI Multi-Model Router")
        );
        assert!(
            resolved
                .settings_config
                .get("codexResolvedUpstreamModelOverride")
                .is_none(),
            "Images API must keep its gpt-image model instead of inheriting the text route model"
        );
    }

    #[test]
    /// 当图片模型没有命中任何显式 route 时，不能让 defaultRouteId 把图片请求发到
    /// DeepSeek/Qwen 这类文本 provider；应继续按 route 身份寻找 official OAuth 通道。
    fn image_generation_uses_official_identity_instead_of_nonofficial_default_route() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "modelCatalog": {
                    "models": [
                        { "model": "deepseek-v4-flash" },
                        { "model": "codex-auto-review" }
                    ]
                },
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "deepseek",
                    "routes": [
                        {
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example/v1",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" },
                                "upstreamModel": "deepseek-chat"
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["codex-auto-review"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "codex-auto-review"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider")
        .expect("official identity route");

        assert_eq!(
            resolved
                .meta
                .as_ref()
                .and_then(|meta| meta.provider_type.as_deref()),
            Some("codex_oauth")
        );
        assert_eq!(
            resolved
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(|value| value.as_str()),
            Some("official")
        );
        assert!(!resolved.settings_config["codexResolvedRouteMatched"]
            .as_bool()
            .unwrap_or(true));
    }

    #[test]
    /// 用户明确把某个图片模型路由到第三方 Images API 时，这属于显式配置，
    /// 图片兜底逻辑必须退出并让通用 forwarder 按该 route 正常转发。
    fn image_generation_preserves_explicit_nonofficial_image_route() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let router = Provider::with_id(
            "codex-router".to_string(),
            "OpenAI Multi-Model Router".to_string(),
            json!({
                "codexRouting": {
                    "enabled": true,
                    "defaultRouteId": "official",
                    "routes": [
                        {
                            "id": "image-api",
                            "label": "Image API",
                            "match": { "models": ["gpt-image-1"] },
                            "upstream": {
                                "baseUrl": "https://images.example/v1",
                                "apiFormat": "openai_responses",
                                "auth": { "source": "provider_config" }
                            }
                        },
                        {
                            "id": "official",
                            "label": "OpenAI Official",
                            "targetProviderId": "codex-official",
                            "match": { "models": ["gpt-5.5"] },
                            "upstream": {
                                "auth": { "source": "managed_codex_oauth" },
                                "upstreamModel": "gpt-5.5"
                            }
                        }
                    ]
                }
            }),
            None,
        );
        let mut official = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({}),
            None,
        );
        official.category = Some("official".to_string());
        db.save_provider("codex", &router).expect("save router");
        db.save_provider("codex", &official).expect("save official");
        let state = build_state(db);

        let resolved = resolve_codex_image_generation_provider(
            &state,
            &router,
            &json!({ "model": "gpt-image-1", "prompt": "draw a blue square" }),
        )
        .expect("resolve image provider");

        assert!(
            resolved.is_none(),
            "explicit non-official image routes must remain owned by the normal router"
        );
    }

    #[tokio::test]
    async fn unsupported_responses_backend_returns_openai_style_error() {
        let response = external_openai_api_unsupported_response(
            "/v1/responses is not available for this backend.",
            "backend",
        );

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        let value: Value = serde_json::from_slice(&body).expect("json body");

        assert_eq!(value["error"]["type"], "invalid_request_error");
        assert_eq!(
            value["error"]["code"],
            "external_openai_api_unsupported_backend"
        );
        assert_eq!(value["error"]["param"], "backend");
    }

    #[test]
    fn external_codex_router_route_id_matches_resolved_route_metadata() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "match": { "models": ["deepseek-v4-flash"] },
                            "upstream": {
                                "baseUrl": "https://api.deepseek.example",
                                "apiFormat": "openai_chat",
                                "auth": { "source": "provider_config" }
                            }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save provider");
        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("deepseek".to_string()),
            default_model: Some("deepseek-v4-flash".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_target(
            &state,
            &json!({ "model": "deepseek-v4-flash" }),
            &profile,
        )
        .expect("resolve")
        .expect("route provider");

        assert_eq!(
            resolved
                .settings_config
                .get("codexResolvedRouteId")
                .and_then(|value| value.as_str()),
            Some("deepseek")
        );
    }

    #[test]
    fn external_v2_raw_route_id_uses_compiler_and_latest_target_provider() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "defaultRouteId": "qwen",
                        "routes": [{
                            "id": "qwen",
                            "label": "Qwen",
                            "enabled": true,
                            "targetProviderId": "qwen-target",
                            "modelSelection": {"mode": "all"},
                            "authPolicy": {"source": "provider_config"}
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut target = Provider::with_id(
            "qwen-target".to_string(),
            "Qwen Target".to_string(),
            json!({
                "base_url": "https://qwen-latest.example/v1",
                "modelCatalog": {"models": [{"model": "qwen3.8"}]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_responses".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target).expect("save target");
        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::CodexRouterRoute,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("qwen".to_string()),
            default_model: Some("qwen3.8".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_raw_target(&state, &json!({}), &profile)
            .expect("resolve")
            .expect("compiled v2 route");

        assert_eq!(resolved.settings_config["codexResolvedRouteId"], "qwen");
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://qwen-latest.example/v1"
        );
        assert!(resolved
            .settings_config
            .get("codexRoutingDependencyFingerprint")
            .and_then(Value::as_str)
            .is_some());
        assert!(resolved
            .settings_config
            .get("codexResolvedUpstreamModelOverride")
            .is_none());
        assert!(!should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));
    }

    #[test]
    fn external_codex_router_target_provider_reuses_provider_config() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "routes": [{
                            "id": "deepseek",
                            "label": "DeepSeek",
                            "targetProviderId": "codex-deepseek",
                            "match": { "models": ["deepseek-v4-flash"] }
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut target = Provider::with_id(
            "codex-deepseek".to_string(),
            "DeepSeek".to_string(),
            json!({
                "base_url": "https://api.deepseek.com",
                "auth": { "OPENAI_API_KEY": "sk-target" },
                "model": "deepseek-chat"
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target).expect("save target");

        let state = build_state(db);
        let profile = ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some("codex-router".to_string()),
            route_id: Some("deepseek".to_string()),
            default_model: Some("deepseek-v4-flash".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        };

        let resolved = resolve_external_codex_router_target(
            &state,
            &json!({ "model": "deepseek-v4-flash" }),
            &profile,
        )
        .expect("resolve")
        .expect("route provider");

        assert_eq!(
            resolved.settings_config["base_url"],
            "https://api.deepseek.com"
        );
        assert_eq!(resolved.settings_config["model"], "deepseek-chat");
        assert!(should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));
    }

    fn external_provider_backend_profile(provider_id: &str) -> ExternalOpenAiApiProfile {
        ExternalOpenAiApiProfile {
            enabled: true,
            backend_type: ExternalOpenAiApiBackendType::Provider,
            app_type: Some("codex".to_string()),
            provider_id: Some(provider_id.to_string()),
            route_id: None,
            default_model: Some("gpt-test".to_string()),
            listen_address: None,
            listen_port: None,
            api_key_hash: None,
            api_key_prefix: None,
            api_keys: Vec::new(),
            updated_at: None,
        }
    }

    #[test]
    fn external_provider_backend_resolves_codex_router_before_protocol_selection() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "defaultRouteId": "official",
                        "routes": [
                            {
                                "id": "official",
                                "targetProviderId": "codex-official",
                                "match": { "prefixes": ["gpt-"] },
                                "upstream": {
                                    "apiFormat": "openai_responses",
                                    "auth": { "source": "managed_codex_oauth" }
                                }
                            },
                            {
                                "id": "local-chat",
                                "targetProviderId": "codex-local-chat",
                                "match": { "models": ["qwen-test"] },
                                "upstream": {
                                    "apiFormat": "openai_chat",
                                    "auth": { "source": "provider_config" }
                                }
                            }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save router");
        let mut official_target = Provider::with_id(
            "codex-official".to_string(),
            "OpenAI Official".to_string(),
            json!({ "auth": {} }),
            None,
        );
        official_target.category = Some("official".to_string());
        db.save_provider("codex", &official_target)
            .expect("save official target");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-local-chat".to_string(),
                "Local Chat".to_string(),
                json!({ "base_url": "https://chat.example.invalid/v1" }),
                None,
            ),
        )
        .expect("save chat target");
        let state = build_state(db);
        let profile = external_provider_backend_profile("codex-router");

        let official = super::resolve_external_openai_compatible_provider(
            &state,
            &json!({ "model": "gpt-test" }),
            &profile,
        )
        .expect("resolve official")
        .expect("official provider");
        assert!(official.is_codex_oauth());
        assert_eq!(official.settings_config["codexResolvedRouteId"], "official");

        let local_chat = super::resolve_external_openai_compatible_provider(
            &state,
            &json!({ "model": "qwen-test" }),
            &profile,
        )
        .expect("resolve local chat")
        .expect("local chat provider");
        assert!(!local_chat.is_codex_oauth());
        assert_eq!(
            local_chat.settings_config["codexResolvedRouteId"],
            "local-chat"
        );
        assert!(should_convert_codex_responses_to_chat(
            &local_chat,
            "/v1/responses"
        ));
    }

    #[test]
    fn external_provider_backend_v2_resolves_current_target_and_preserves_empty_catalog() {
        let db = Arc::new(Database::memory().expect("memory db"));
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "modelCatalog": {"models": [{"model": "stale-router-model"}]},
                    "codexRouting": {
                        "schemaVersion": 2,
                        "enabled": true,
                        "defaultRouteId": "target-route",
                        "routes": [{
                            "id": "target-route",
                            "enabled": true,
                            "targetProviderId": "target",
                            "modelSelection": {"mode": "all"},
                            "authPolicy": {"source": "provider_config"}
                        }]
                    }
                }),
                None,
            ),
        )
        .expect("save v2 router");
        let mut target = Provider::with_id(
            "target".to_string(),
            "Target".to_string(),
            json!({
                "base_url": "https://chat.example.invalid/v1",
                "modelCatalog": {"models": [{"model": "qwen-test"}]}
            }),
            None,
        );
        target.meta = Some(ProviderMeta {
            api_format: Some("openai_chat".to_string()),
            ..Default::default()
        });
        db.save_provider("codex", &target)
            .expect("save chat target");
        let state = build_state(db.clone());
        let profile = external_provider_backend_profile("codex-router");
        let body = json!({"model": "qwen-test"});
        let resolved = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("resolve v2 chat")
            .expect("compiled target");
        assert_eq!(
            resolved.settings_config["codexResolvedRouteId"],
            "target-route"
        );
        assert_eq!(
            resolved.settings_config["base_url"],
            "https://chat.example.invalid/v1"
        );
        assert!(should_convert_codex_responses_to_chat(
            &resolved,
            "/v1/responses"
        ));

        target.settings_config["base_url"] = json!("https://responses.example.invalid/v1");
        target.meta.as_mut().expect("target metadata").api_format =
            Some("openai_responses".to_string());
        db.save_provider("codex", &target).expect("update target");
        let refreshed = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("resolve updated v2 target")
            .expect("updated target");
        assert_eq!(
            refreshed.settings_config["base_url"],
            "https://responses.example.invalid/v1"
        );
        assert!(!should_convert_codex_responses_to_chat(
            &refreshed,
            "/v1/responses"
        ));

        target.settings_config["modelCatalog"] = json!({"models": []});
        target.settings_config["model_catalog"] = json!({"models": [{"model": "qwen-test"}]});
        db.save_provider("codex", &target)
            .expect("exclude all models");
        let empty = super::resolve_external_openai_compatible_provider(&state, &body, &profile)
            .expect("an authoritative empty target remains a valid empty catalog");
        assert!(
            empty.is_none(),
            "an authoritative empty target must not fall back to the router shell or legacy catalog"
        );
    }

    #[test]
    fn external_provider_backend_preserves_non_router_and_disabled_router() {
        let db = Arc::new(Database::memory().expect("memory db"));
        let state = build_state(db.clone());
        for routing in [json!(null), json!({"enabled": false, "routes": []})] {
            let provider = Provider::with_id(
                "plain-provider".to_string(),
                "Plain Provider".to_string(),
                json!({"base_url": "https://plain.example.invalid/v1", "codexRouting": routing}),
                None,
            );
            db.save_provider("codex", &provider).expect("save provider");
            let resolved = super::resolve_external_openai_compatible_provider(
                &state,
                &json!({"model": "model-test"}),
                &external_provider_backend_profile("plain-provider"),
            )
            .expect("resolve plain provider")
            .expect("plain provider");
            assert_eq!(resolved.id, provider.id);
            assert_eq!(resolved.settings_config, provider.settings_config);
        }
    }

    async fn transformed_stream_log_fixture() -> (Arc<Database>, ProxyState, RequestContext) {
        let db = Arc::new(Database::memory().unwrap());
        let provider = Provider::with_id(
            "transformed-stream-provider".to_string(),
            "Stream fixture".to_string(),
            json!({}),
            None,
        );
        db.save_provider("codex", &provider).unwrap();
        let state = build_state(db.clone());
        let mut context = RequestContext::new_with_provider(
            &state,
            &json!({"model": "stream-alias"}),
            &HeaderMap::new(),
            AppType::Codex,
            "transformed-stream-test",
            "codex",
            provider,
        )
        .await
        .unwrap();
        context.outbound_model = Some("stream-outbound".to_string());
        context.app_config.auto_failover_enabled = true;
        context.app_config.streaming_first_byte_timeout = 1;
        context.app_config.streaming_idle_timeout = 2;
        (db, state, context)
    }

    #[tokio::test(start_paused = true)]
    async fn transformed_codex_handlers_dispatch_capacity_retry_before_client_idle_timeout() {
        use crate::proxy::{
            hyper_client::ProxyResponse, providers::streaming_retry::StreamReconnector,
        };
        use std::{sync::Mutex, time::Duration};
        use tokio::time::{sleep, timeout, Instant};

        let failure = Bytes::from_static(
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"type\":\"server_is_overloaded\",\"message\":\"Servers are currently overloaded\"}}\n\n",
        );
        for (protocol, replay) in [
            (
                "chat",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"recovered-output\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            ),
            (
                "anthropic",
                concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"fixture-message\",\"model\":\"stream-outbound\"}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered-output\"}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                ),
            ),
        ] {
            let (_, state, mut ctx) = transformed_stream_log_fixture().await;
            ctx.app_config.capacity_retry_enabled = true;
            ctx.app_config.streaming_first_byte_timeout = 60;
            ctx.app_config.streaming_idle_timeout = 60;
            let started = Instant::now();
            let failed_at = Duration::from_secs(20);
            let deadline = Duration::from_secs(240);
            let mut headers = HeaderMap::new();
            headers.insert("content-type", HeaderValue::from_static("text/event-stream"));
            let initial = {
                let failure = failure.clone();
                futures::stream::once(async move {
                    sleep(failed_at).await;
                    Ok(failure)
                })
            };
            let dispatches = Arc::new(Mutex::new(Vec::new()));
            let record_dispatch = dispatches.clone();
            let replay_headers = headers.clone();
            let reconnector = StreamReconnector::new(
                Box::new(move || {
                    record_dispatch.lock().unwrap().push(started.elapsed());
                    let headers = replay_headers.clone();
                    Box::pin(async move {
                        Ok(ProxyResponse::buffered(StatusCode::OK, headers, Bytes::from_static(replay.as_bytes())))
                    })
                }),
                Duration::from_secs(10),
            )
            .with_capacity_retry(true);
            let upstream = super::CodexTransformUpstream {
                response: ProxyResponse::streamed(StatusCode::OK, headers, initial),
                stream_reconnect: Some(reconnector),
            };
            let response = if protocol == "chat" {
                super::handle_codex_chat_to_responses_transform(
                    upstream,
                    super::CodexChatToResponsesTransformContext {
                        ctx: &ctx,
                        state: &state,
                        history_request: json!({"input": []}),
                        is_stream: true,
                        is_compaction: false,
                        connection_guard: None,
                        tool_context: Default::default(),
                        http_recovery: None,
                    },
                )
                .await
            } else {
                super::handle_codex_anthropic_to_responses_transform(
                    upstream, &ctx, &state, true, None, Default::default(), None,
                )
                .await
            }
            .unwrap();

            let response = super::with_codex_responses_keepalives(response);
            // The proxy's internal retry deadline follows Responses events.
            // Client keepalives count as events only on the delivered body.
            let body = timeout(deadline, response.into_body().collect())
                .await
                .unwrap_or_else(|_| panic!("{protocol} retry missed the dispatch deadline"))
                .unwrap()
                .to_bytes();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(
                body.contains("event: ping\ndata: {\"type\":\"ping\"}\n\n"),
                "{protocol}"
            );
            assert!(body.contains("event: response.completed"), "{protocol}: {body}");
            assert!(body.contains("recovered-output"), "{protocol}: {body}");
            let dispatches = dispatches.lock().unwrap();
            assert_eq!(dispatches.len(), 1, "{protocol}: {dispatches:?}");
            assert!(
                dispatches[0] > failed_at && dispatches[0] < deadline,
                "{protocol}: {dispatches:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_codex_capacity_retry_survives_parsed_sse_idle_timeout() {
        use crate::proxy::{
            hyper_client::ProxyResponse,
            providers::streaming_retry::StreamReconnector,
            sse::{strip_sse_field, BoundedSseFrames, SseFrame},
        };
        use std::{sync::Mutex, time::Duration};
        use tokio::time::{sleep, timeout, Instant};

        let (_, state, mut ctx) = transformed_stream_log_fixture().await;
        ctx.app_config.capacity_retry_enabled = true;
        ctx.app_config.streaming_first_byte_timeout = 60;
        ctx.app_config.streaming_idle_timeout = 60;

        let created = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_fixture\",\"status\":\"in_progress\"}}\n\n",
        );
        let capacity = Bytes::from_static(
            b"event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"server_is_overloaded\",\"type\":\"server_is_overloaded\",\"message\":\"Servers are currently overloaded\"}}}\n\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        let started = Instant::now();
        let dispatches = Arc::new(Mutex::new(Vec::new()));
        let record_dispatch = dispatches.clone();
        let replay_headers = headers.clone();
        let replay_created = created.clone();
        let reconnector = StreamReconnector::new(
            Box::new(move || {
                record_dispatch.lock().unwrap().push(started.elapsed());
                let headers = replay_headers.clone();
                let created = replay_created.clone();
                Box::pin(async move {
                    let replay = async_stream::stream! {
                        yield Ok(created);
                        sleep(Duration::from_secs(100)).await;
                        yield Ok(Bytes::from_static(concat!(
                            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered-output\"}\n\n",
                            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fixture\",\"status\":\"completed\"}}\n\n",
                        ).as_bytes()));
                    };
                    Ok(ProxyResponse::streamed(StatusCode::OK, headers, replay))
                })
            }),
            Duration::from_secs(60),
        )
        .with_capacity_retry(true);
        let upstream = super::CodexTransformUpstream {
            response: ProxyResponse::streamed(
                StatusCode::OK,
                headers,
                futures::stream::iter([Ok(created), Ok(capacity)]),
            ),
            stream_reconnect: Some(reconnector),
        };
        let response =
            super::handle_native_codex_responses(upstream, &ctx, &state, true, None, false)
                .await
                .unwrap();
        let response = super::with_codex_responses_keepalives(response);

        // Model the Codex timeout around the next parsed event. Comment-only
        // frames never reach this consumer, even if they keep HTTP active.
        let mut body = response.into_body().into_data_stream();
        let events = async_stream::stream! {
            let mut frames = BoundedSseFrames::default();
            while let Some(chunk) = body.next().await {
                let chunk = chunk.expect("client body must stay open");
                let mut input = chunk.as_ref();
                while let Some(frame) = frames.read(&mut input) {
                    let SseFrame::Complete(frame) = frame else {
                        panic!("oversized fixture frame");
                    };
                    let text = std::str::from_utf8(&frame).unwrap();
                    if let Some(data) = text.lines().find_map(|line| strip_sse_field(line, "data")) {
                        let event = text.lines().find_map(|line| strip_sse_field(line, "event"));
                        let data = serde_json::from_str::<Value>(data).unwrap();
                        yield (event.unwrap_or("message").to_owned(), data);
                    }
                }
            }
        };
        futures::pin_mut!(events);
        let client_idle = Duration::from_secs(300);
        let mut parsed = Vec::new();
        while let Some(event) = timeout(client_idle, events.next())
            .await
            .expect("Codex waited 300 seconds for a parsed SSE event")
        {
            parsed.push(event);
        }

        let dispatches = dispatches.lock().unwrap();
        assert_eq!(dispatches.len(), 1, "{dispatches:?}");
        assert!(
            (Duration::from_secs(210)..Duration::from_secs(240)).contains(&dispatches[0]),
            "{dispatches:?}"
        );
        assert!(started.elapsed() > client_idle);
        assert_eq!(
            parsed
                .iter()
                .filter(|(event, _)| event == "response.created")
                .count(),
            1
        );
        assert!(parsed
            .iter()
            .any(|(event, data)| event == "ping" && data == &json!({"type": "ping"})));
        assert!(parsed.iter().any(|(event, data)| {
            event == "response.output_text.delta" && data["delta"] == "recovered-output"
        }));
        assert!(!parsed.iter().any(|(event, _)| event == "response.failed"));
        assert_eq!(parsed.last().unwrap().0, "response.completed");
    }

    #[tokio::test]
    async fn hosted_responses_keepalives_require_locally_framed_body() {
        let (_, state, ctx) = transformed_stream_log_fixture().await;
        let mut headers = HeaderMap::new();
        headers.insert(
            super::HOSTED_TOOL_STREAM_RESPONSE_HEADER,
            HeaderValue::from_static("true"),
        );
        let data = Bytes::from_static(b"data: {\"type\":\"fixture\"}\n");
        let comment = Bytes::from_static(b": ping\n\n");

        for framed_responses in [false, true] {
            let chunks = if framed_responses {
                vec![Ok(comment.clone())]
            } else {
                vec![Ok(data.clone()), Ok(comment.clone())]
            };
            let upstream = super::CodexTransformUpstream {
                response: super::ProxyResponse::Streamed {
                    status: StatusCode::OK,
                    headers: headers.clone(),
                    stream: Box::pin(futures::stream::iter(chunks)),
                    framed_responses,
                },
                stream_reconnect: None,
            };
            let response = super::handle_codex_chat_to_responses_transform(
                upstream,
                super::CodexChatToResponsesTransformContext {
                    ctx: &ctx,
                    state: &state,
                    history_request: json!({"input": []}),
                    is_stream: true,
                    is_compaction: false,
                    connection_guard: None,
                    tool_context: Default::default(),
                    http_recovery: None,
                },
            )
            .await
            .unwrap();
            let body = super::with_codex_responses_keepalives(response)
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            let expected = if framed_responses {
                b"event: ping\ndata: {\"type\":\"ping\"}\n\n".as_slice()
            } else {
                b"data: {\"type\":\"fixture\"}\n: ping\n\n".as_slice()
            };
            assert_eq!(body.as_ref(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn codex_keepalive_window_only_renews_after_sse_data() {
        use std::time::Duration;
        use tokio::time::sleep;

        let ping = Bytes::from_static(b": ping\n\n");
        let data = Bytes::from_static(b"data: {\"type\":\"response.in_progress\"}\n\n");
        let body = axum::body::Body::from_stream(async_stream::stream! {
            yield Ok::<_, std::io::Error>(ping.clone());
            sleep(Duration::from_secs(200)).await;
            yield Ok(Bytes::from_static(b": upstream is still connected\n\n"));
            sleep(Duration::from_secs(110)).await;
            yield Ok(ping.clone());
            yield Ok(data);
            yield Ok(ping);
        });
        let response = super::FramedCodexResponsesSse::mark(axum::response::Response::new(body));
        let body = super::with_codex_responses_keepalives(response)
            .into_body()
            .into_data_stream();
        let chunks: Vec<_> = futures::TryStreamExt::try_collect(body).await.unwrap();
        assert_eq!(
            chunks,
            [
                Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n"),
                Bytes::from_static(b": upstream is still connected\n\n"),
                Bytes::from_static(b": ping\n\n"),
                Bytes::from_static(b"data: {\"type\":\"response.in_progress\"}\n\n"),
                Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n"),
            ]
        );
    }

    #[tokio::test]
    async fn messages_responses_logs_named_cancellation_without_rewriting_sse() {
        use crate::proxy::hyper_client::ProxyResponse;

        let (db, state, ctx) = transformed_stream_log_fixture().await;
        let frame = Bytes::from_static(
            b"event: response.cancelled\ndata: {\"response\":{\"status\":\"cancelled\"}}\n\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("text/event-stream"),
        );
        let response = super::handle_codex_messages_responses(
            super::CodexTransformUpstream {
                response: ProxyResponse::buffered(StatusCode::OK, headers, frame.clone()),
                stream_reconnect: None,
            },
            &ctx,
            &state,
            true,
            None,
            json!({"input":"fixture"}),
        )
        .await
        .unwrap();

        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            frame
        );
        let (status, error, output_tokens, _) = transformed_stream_log(&db).await.unwrap();
        assert_eq!(status, 502);
        assert!(error.is_some_and(|error| error.contains("response.cancelled")));
        assert_eq!(output_tokens, 0);
    }

    fn transformed_usage_chunk() -> Bytes {
        Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"transformed-fixture\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n")
    }

    #[tokio::test]
    async fn native_responses_persists_typed_transport_failure_through_client_mapping() {
        for desktop_mapping in [false, true] {
            let (db, state, ctx) = transformed_stream_log_fixture().await;
            let mut headers = HeaderMap::new();
            headers.insert(
                "content-type",
                HeaderValue::from_static("text/event-stream"),
            );
            let chunks = futures::stream::iter([
                Ok(Bytes::from_static(
                    b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"fixture\"}\n\n",
                )),
                Err(std::io::Error::other("unexpected EOF during chunked encoding")),
            ]);
            let response = super::handle_native_codex_responses(
                super::CodexTransformUpstream {
                    response: super::ProxyResponse::streamed(StatusCode::OK, headers, chunks),
                    stream_reconnect: None,
                },
                &ctx,
                &state,
                true,
                None,
                desktop_mapping,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert!(String::from_utf8_lossy(&body).contains("\"code\":\"stream_error\""));
            assert_eq!(transformed_stream_log(&db).await.unwrap().0, 502);

            let conn = db.conn.lock().unwrap();
            let row: (String, String, u16, String) = conn
                .query_row(
                    "SELECT failure_source, failure_code, upstream_status, request_health_trace
                     FROM proxy_request_logs WHERE provider_id = 'transformed-stream-provider'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            assert_eq!(row.0, "transport");
            assert_eq!(row.1, "upstream_chunked_eof");
            assert_eq!(row.2, 200);
            assert_eq!(row.3, ctx.request_health_trace);
        }
    }

    async fn transformed_stream_log(db: &Database) -> Option<(u16, Option<String>, u32, String)> {
        for _ in 0..100 {
            let row = {
                let connection = db.conn.lock().unwrap();
                connection.query_row(
                    "SELECT status_code, error_message, output_tokens, model FROM proxy_request_logs WHERE provider_id='transformed-stream-provider'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                ).ok()
            };
            if row.is_some() {
                return row;
            }
            tokio::task::yield_now().await;
        }
        None
    }

    #[tokio::test(start_paused = true)]
    async fn transformed_stream_log_preserves_failures_with_and_without_usage() {
        for (with_usage, timeout, original_status, expected_status) in [
            (true, false, StatusCode::OK, 502),
            (false, false, StatusCode::OK, 502),
            (true, true, StatusCode::OK, 504),
            (false, true, StatusCode::OK, 504),
            (true, false, StatusCode::SERVICE_UNAVAILABLE, 503),
        ] {
            let (db, state, context) = transformed_stream_log_fixture().await;
            let head = futures::stream::iter(with_usage.then(|| Ok(transformed_usage_chunk())));
            let tail: futures::stream::BoxStream<'static, Result<Bytes, std::io::Error>> =
                if timeout {
                    futures::stream::pending().boxed()
                } else {
                    futures::stream::iter(vec![Err(std::io::Error::other(
                        "private-transport-detail",
                    ))])
                    .boxed()
                };
            // Exercise the production transformed Codex/Anthropic response builder,
            // not just the generic/native collector constructor.
            let response = super::build_codex_anthropic_sse_response(
                head.chain(tail),
                &context,
                &state,
                original_status,
                None,
            )
            .unwrap();
            assert!(response.into_body().collect().await.is_err());
            let (status, error, output_tokens, model) = transformed_stream_log(&db)
                .await
                .expect("failed transformed streams must log even without usage");
            assert_eq!(
                status, expected_status,
                "with_usage={with_usage}, timeout={timeout}"
            );
            let expected_error = if timeout {
                if with_usage {
                    "stream idle timeout"
                } else {
                    "stream first-byte timeout"
                }
            } else {
                "stream transport failure"
            };
            assert_eq!(error.as_deref(), Some(expected_error));
            assert_eq!(output_tokens, if with_usage { 5 } else { 0 });
            assert_eq!(model, "stream-outbound");
        }
    }

    #[tokio::test]
    async fn transformed_stream_log_preserves_success_and_skips_missing_usage() {
        for with_usage in [true, false] {
            let (db, state, context) = transformed_stream_log_fixture().await;
            let stream = futures::stream::iter(with_usage.then(|| Ok(transformed_usage_chunk())));
            let response = super::build_codex_anthropic_sse_response(
                stream,
                &context,
                &state,
                StatusCode::OK,
                None,
            )
            .unwrap();
            response.into_body().collect().await.unwrap();
            let row = transformed_stream_log(&db).await;
            if with_usage {
                assert_eq!(row, Some((200, None, 5, "stream-outbound".to_string())));
            } else {
                assert!(
                    row.is_none(),
                    "clean transformed streams without usage remain unlogged"
                );
            }
        }
    }

    fn build_state(db: Arc<Database>) -> ProxyState {
        ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db)),
        }
    }
