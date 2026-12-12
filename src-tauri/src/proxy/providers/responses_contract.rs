//! Conservative, offline final-wire checks. Never retain request values.
//! Unknown extensions are informational; this is not a model capability oracle.

use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Deserialize)]
struct Contract {
    version: u32,
    field_types: BTreeMap<String, Vec<String>>,
    input_types: Vec<String>,
    tool_types: Vec<String>,
    tool_choice_types: Vec<String>,
}

fn contract() -> &'static Contract {
    static CONTRACT: OnceLock<Contract> = OnceLock::new();
    CONTRACT.get_or_init(|| {
        serde_json::from_str(include_str!(
            "../../../../contracts/openai-responses.v1.json"
        ))
        .expect("reviewed Responses contract must be valid")
    })
}

pub(crate) struct ContractFinding {
    pub code: &'static str,
    pub severity: &'static str,
    pub count: usize,
    pub detail: String,
}

#[derive(Default)]
struct Checks {
    findings: BTreeMap<&'static str, ContractFinding>,
    type_paths: Vec<String>,
}

impl Checks {
    fn finding(&mut self, code: &'static str, severity: &'static str, detail: &str) {
        self.findings
            .entry(code)
            .or_insert_with(|| ContractFinding {
                code,
                severity,
                count: 0,
                detail: detail.to_string(),
            })
            .count += 1;
    }

    fn typed(&mut self, value: Option<&Value>, types: &[&str], required: bool, path: &str) {
        let valid = match value {
            None => !required,
            Some(value) => types.iter().any(|expected| type_matches(value, expected)),
        };
        if !valid {
            self.finding(
                "responses_field_type",
                "error",
                "Known Responses field types do not match the reviewed contract",
            );
            if self.type_paths.len() < 12 {
                self.type_paths.push(path.to_string());
            }
        }
    }

    fn unknown(&mut self) {
        self.finding(
            "responses_unverified_extension",
            "info",
            "Fields or item/tool kinds outside the reviewed Responses contract were passed through unchanged; provider acceptance is unverified",
        );
    }

    fn finish(mut self) -> Vec<ContractFinding> {
        if let Some(finding) = self.findings.get_mut("responses_field_type") {
            finding.detail = format!(
                "Contract v{}: wrong or missing field types at {}{}; values are redacted",
                contract().version,
                self.type_paths.join(", "),
                if finding.count > self.type_paths.len() {
                    " (additional paths omitted)"
                } else {
                    ""
                }
            );
        }
        self.findings.into_values().collect()
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(value: &Value, expected: &str) -> bool {
    let actual = json_type(value);
    actual == expected || (expected == "number" && actual == "integer")
}

pub(crate) fn is_known_input_type(kind: &str) -> bool {
    contract()
        .input_types
        .iter()
        .any(|candidate| candidate == kind)
}

pub(crate) fn uses_server_history(body: &Value) -> bool {
    body.get("previous_response_id")
        .and_then(Value::as_str)
        .is_some()
        || body.get("conversation").is_some_and(|value| match value {
            Value::String(_) => true,
            Value::Object(object) => object.get("id").and_then(Value::as_str).is_some(),
            _ => false,
        })
}

/// Caller selects the actual wire transport, not the incoming logical endpoint.
/// Hosted-search history is a backend-specific invariant, separately gated.
pub(crate) fn inspect(body: &Value, check_search_history: bool) -> Vec<ContractFinding> {
    let mut checks = Checks::default();
    let Some(object) = body.as_object() else {
        checks.typed(Some(body), &["object"], true, "$");
        return checks.finish();
    };
    for (key, value) in object {
        if let Some(types) = contract().field_types.get(key) {
            let integer_field = matches!(
                key.as_str(),
                "max_output_tokens" | "max_tool_calls" | "top_logprobs"
            );
            let types = if integer_field {
                vec!["integer", "null"]
            } else {
                types.iter().map(String::as_str).collect::<Vec<_>>()
            };
            checks.typed(Some(value), &types, false, key);
        } else {
            checks.unknown();
        }
    }
    if body.get("conversation").is_some_and(|v| !v.is_null())
        && body
            .get("previous_response_id")
            .is_some_and(|v| !v.is_null())
    {
        checks.finding(
            "conversation_previous_response_conflict",
            "error",
            "conversation and previous_response_id cannot both be supplied to Responses create",
        );
    }
    for (parent, key, types) in [
        ("reasoning", "effort", &["string", "null"][..]),
        ("reasoning", "summary", &["string", "null"][..]),
        ("stream_options", "include_obfuscation", &["boolean"][..]),
        ("text", "format", &["object"][..]),
    ] {
        if let Some(value) = body.get(parent).and_then(|v| v.get(key)) {
            checks.typed(Some(value), types, false, &format!("{parent}.{key}"));
        }
    }
    inspect_nested_top_level_fields(body, &mut checks);

    let mut tools = Vec::new();
    if let Some(declared) = body.get("tools").and_then(Value::as_array) {
        inspect_tools(declared, "tools", 0, &mut tools, &mut checks);
    }
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            let path = format!("input[{index}]");
            if !item.is_object() {
                checks.typed(Some(item), &["object"], true, &path);
                continue;
            }
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            let inferred_reference = matches!(item.get("type"), None | Some(Value::Null))
                && item.get("id").is_some()
                && item.as_object().is_some_and(|object| {
                    object
                        .keys()
                        .all(|key| matches!(key.as_str(), "id" | "type"))
                });
            if let Some(value) = item.get("type") {
                checks.typed(
                    Some(value),
                    if inferred_reference {
                        &["string", "null"]
                    } else {
                        &["string"]
                    },
                    true,
                    &format!("{path}.type"),
                );
            }
            if inferred_reference || kind == "item_reference" {
                checks.typed(item.get("id"), &["string"], true, &format!("{path}.id"));
            }
            if !kind.is_empty() && !is_known_input_type(kind) {
                checks.unknown();
            }
            if kind.is_empty()
                && item.get("type").is_none()
                && !inferred_reference
                && item.get("role").is_none()
            {
                checks.unknown();
            }
            inspect_documented_input_item(item, &path, kind, &mut checks);
            match kind {
                "compaction_trigger" if index + 1 != items.len() => checks.finding(
                    "compaction_trigger_not_last",
                    "error",
                    "A compaction_trigger must be the final input item",
                ),
                "additional_tools" => {
                    if item.get("role").and_then(Value::as_str) != Some("developer") {
                        checks.finding(
                            "additional_tools_role",
                            "error",
                            "additional_tools requires role developer",
                        );
                    }
                    checks.typed(
                        item.get("tools"),
                        &["array"],
                        true,
                        &format!("{path}.tools"),
                    );
                    if let Some(declared) = item.get("tools").and_then(Value::as_array) {
                        inspect_tools(
                            declared,
                            &format!("{path}.tools"),
                            0,
                            &mut tools,
                            &mut checks,
                        );
                    }
                }
                "function_call" | "custom_tool_call" => {
                    for field in ["call_id", "name"] {
                        checks.typed(
                            item.get(field),
                            &["string"],
                            true,
                            &format!("{path}.{field}"),
                        );
                    }
                    let field = if kind == "function_call" {
                        "arguments"
                    } else {
                        "input"
                    };
                    checks.typed(
                        item.get(field),
                        &["string"],
                        true,
                        &format!("{path}.{field}"),
                    );
                }
                "function_call_output" | "custom_tool_call_output" => {
                    checks.typed(
                        item.get("output"),
                        &["string", "array"],
                        true,
                        &format!("{path}.output"),
                    );
                    // Function output call_id is optional in the public reference.
                    checks.typed(
                        item.get("call_id"),
                        if kind == "function_call_output" {
                            &["string", "null"]
                        } else {
                            &["string"]
                        },
                        kind == "custom_tool_call_output",
                        &format!("{path}.call_id"),
                    );
                }
                "computer_call" => inspect_computer_call(item, &path, &mut checks),
                "message" | ""
                    if kind == "message" || (kind.is_empty() && item.get("role").is_some()) =>
                {
                    checks.typed(item.get("role"), &["string"], true, &format!("{path}.role"));
                    checks.typed(
                        item.get("content"),
                        &["string", "array"],
                        true,
                        &format!("{path}.content"),
                    );
                    inspect_message_content(item.get("content"), &path, &mut checks);
                }
                _ => {}
            }
        }
    }
    inspect_choice(body.get("tool_choice"), &tools, &mut checks, 0);
    if check_search_history {
        let count = super::codex_web_search_history::undeclared_web_search_history_count(body);
        for _ in 0..count {
            checks.finding(
                "undeclared_web_search_history",
                "error",
                "Hosted search history has no matching web_search declaration in the final request",
            );
        }
    }
    checks.finish()
}

fn inspect_message_content(value: Option<&Value>, path: &str, checks: &mut Checks) {
    let Some(parts) = value.and_then(Value::as_array) else {
        return;
    };
    for (index, part) in parts.iter().enumerate() {
        let part_path = format!("{path}.content[{index}]");
        checks.typed(Some(part), &["object"], true, &part_path);
        let Some(object) = part.as_object() else {
            continue;
        };
        checks.typed(
            object.get("type"),
            &["string"],
            true,
            &format!("{part_path}.type"),
        );
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "input_text" | "output_text" => check_object_fields(
                Some(part),
                &part_path,
                &[("text", &["string"][..], true)],
                checks,
            ),
            "refusal" => check_object_fields(
                Some(part),
                &part_path,
                &[("refusal", &["string"][..], true)],
                checks,
            ),
            "input_image" => check_object_fields(
                Some(part),
                &part_path,
                &[
                    ("detail", &["string", "null"][..], false),
                    ("file_id", &["string", "null"][..], false),
                    ("image_url", &["string", "null"][..], false),
                    ("prompt_cache_breakpoint", &["object", "null"][..], false),
                ],
                checks,
            ),
            "input_file" => check_object_fields(
                Some(part),
                &part_path,
                &[
                    ("detail", &["string"][..], false),
                    ("file_data", &["string", "null"][..], false),
                    ("file_id", &["string", "null"][..], false),
                    ("file_url", &["string"][..], false),
                    ("filename", &["string"][..], false),
                    ("prompt_cache_breakpoint", &["object", "null"][..], false),
                ],
                checks,
            ),
            "input_audio" => check_object_fields(
                Some(part),
                &part_path,
                &[
                    ("audio_url", &["string"][..], false),
                    ("file_id", &["string"][..], false),
                    ("format", &["object"][..], false),
                    ("prompt_cache_breakpoint", &["object", "null"][..], false),
                ],
                checks,
            ),
            "input_video_reference" => check_object_fields(
                Some(part),
                &part_path,
                &[
                    ("execution", &["string"][..], true),
                    ("file_id", &["string"][..], false),
                    ("video_id", &["string"][..], false),
                    ("prompt_cache_breakpoint", &["object", "null"][..], false),
                ],
                checks,
            ),
            _ => checks.unknown(),
        }
    }
}

fn inspect_documented_input_item(item: &Value, path: &str, kind: &str, checks: &mut Checks) {
    let fields: &[(&str, &[&str], bool)] = match kind {
        "compaction" => &[("encrypted_content", &["string"][..], true)],
        "reasoning_deadline" => &[
            ("id", &["string"][..], true),
            ("deadline", &["string"][..], true),
            ("reason", &["string"][..], true),
        ],
        "current_time_reminder" => &[
            ("id", &["string"][..], true),
            ("current_time", &["string"][..], true),
        ],
        "clock_call" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
        ],
        "clock_call_output" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
            ("output", &["string"][..], true),
        ],
        "program" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
            ("code", &["string"][..], true),
            ("fingerprint", &["string"][..], true),
        ],
        "program_output" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
            ("result", &["string"][..], true),
            ("status", &["string"][..], true),
        ],
        "mcp_call" => &[
            ("id", &["string"][..], true),
            ("arguments", &["string"][..], true),
            ("name", &["string"][..], true),
            ("server_label", &["string"][..], true),
        ],
        "video_metadata_call" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
            ("execution", &["string"][..], true),
        ],
        "video_read_call" => &[
            ("id", &["string"][..], true),
            ("call_id", &["string"][..], true),
            ("end_seconds", &["number"][..], true),
            ("execution", &["string"][..], true),
            ("modalities", &["array"][..], true),
            ("start_seconds", &["number"][..], true),
        ],
        _ => &[],
    };
    check_object_fields(Some(item), path, fields, checks);
    if kind == "shell_call" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("call_id", &["string"][..], true),
                ("action", &["object"][..], true),
            ],
            checks,
        );
        check_object_fields(
            item.get("action"),
            &format!("{path}.action"),
            &[
                ("commands", &["array"][..], true),
                ("max_output_length", &["integer", "null"][..], false),
                ("timeout_ms", &["integer", "null"][..], false),
            ],
            checks,
        );
    } else if kind == "shell_call_output" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("call_id", &["string"][..], true),
                ("output", &["array"][..], true),
                ("stderr", &["string"][..], true),
                ("stdout", &["string"][..], true),
            ],
            checks,
        );
    } else if kind == "apply_patch_call" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("call_id", &["string"][..], true),
                ("operation", &["object"][..], true),
                ("status", &["string"][..], true),
            ],
            checks,
        );
        check_object_fields(
            item.get("operation"),
            &format!("{path}.operation"),
            &[
                ("path", &["string"][..], true),
                ("type", &["string"][..], true),
            ],
            checks,
        );
        if matches!(
            item.pointer("/operation/type").and_then(Value::as_str),
            Some("create_file" | "update_file")
        ) {
            check_object_fields(
                item.get("operation"),
                &format!("{path}.operation"),
                &[("diff", &["string"][..], true)],
                checks,
            );
        }
    } else if kind == "apply_patch_call_output" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("call_id", &["string"][..], true),
                ("status", &["string"][..], true),
                ("output", &["string", "null"][..], false),
            ],
            checks,
        );
    } else if kind == "mcp_list_tools" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("id", &["string"][..], true),
                ("server_label", &["string"][..], true),
                ("tools", &["array"][..], true),
            ],
            checks,
        );
    } else if kind == "mcp_approval_request" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("id", &["string"][..], true),
                ("arguments", &["string"][..], true),
                ("name", &["string"][..], true),
                ("server_label", &["string"][..], true),
            ],
            checks,
        );
    } else if kind == "mcp_approval_response" {
        check_object_fields(
            Some(item),
            path,
            &[
                ("approval_request_id", &["string"][..], true),
                ("approve", &["boolean"][..], true),
            ],
            checks,
        );
    } else if matches!(
        kind,
        "video_metadata_call_output" | "video_read_call_output"
    ) {
        check_object_fields(
            Some(item),
            path,
            &[
                ("call_id", &["string"][..], true),
                ("output", &["string", "object"][..], true),
            ],
            checks,
        );
    }
}

fn inspect_nested_top_level_fields(body: &Value, checks: &mut Checks) {
    check_object_fields(
        body.get("access_programs"),
        "access_programs",
        &[("cyber", &["string"][..], false)],
        checks,
    );
    check_object_fields(
        body.get("background_options"),
        "background_options",
        &[
            ("completion_window", &["string"][..], false),
            ("continuation_id", &["string"][..], false),
        ],
        checks,
    );
    if let Some(items) = body.get("context_management").and_then(Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            let path = format!("context_management[{index}]");
            checks.typed(Some(item), &["object"], true, &path);
            check_object_fields(
                Some(item),
                &path,
                &[
                    ("type", &["string"][..], true),
                    ("compact_threshold", &["integer", "null"][..], false),
                ],
                checks,
            );
        }
    }
    check_object_fields(
        body.get("conversation"),
        "conversation",
        &[("id", &["string"][..], true)],
        checks,
    );
    check_object_fields(
        body.get("image"),
        "image",
        &[("context_compression", &["string"][..], false)],
        checks,
    );
    check_object_fields(
        body.get("moderation"),
        "moderation",
        &[
            ("model", &["string"][..], true),
            ("policy", &["object", "null"][..], false),
        ],
        checks,
    );
    if let Some(policy) = body.get("moderation").and_then(|value| value.get("policy")) {
        check_object_fields(
            Some(policy),
            "moderation.policy",
            &[
                ("input", &["object", "null"][..], false),
                ("output", &["object", "null"][..], false),
            ],
            checks,
        );
        for key in ["input", "output"] {
            check_object_fields(
                policy.get(key),
                &format!("moderation.policy.{key}"),
                &[("mode", &["string"][..], true)],
                checks,
            );
        }
    }
    check_object_fields(
        body.get("prompt"),
        "prompt",
        &[
            ("id", &["string"][..], true),
            ("variables", &["object", "null"][..], false),
            ("version", &["string", "null"][..], false),
        ],
        checks,
    );
    check_object_fields(
        body.get("prompt_cache_options"),
        "prompt_cache_options",
        &[
            ("comparison_response_id", &["string", "null"][..], false),
            ("mode", &["string"][..], false),
            ("prewarm", &["boolean"][..], false),
            ("ttl", &["string"][..], false),
        ],
        checks,
    );
    check_object_fields(
        body.get("storage_routing"),
        "storage_routing",
        &[("routing_key", &["string", "null"][..], false)],
        checks,
    );
}

fn check_object_fields(
    value: Option<&Value>,
    path: &str,
    fields: &[(&str, &[&str], bool)],
    checks: &mut Checks,
) {
    let Some(object) = value.and_then(Value::as_object) else {
        return;
    };
    for (key, types, required) in fields {
        checks.typed(object.get(*key), types, *required, &format!("{path}.{key}"));
    }
}

fn inspect_computer_call(item: &Value, path: &str, checks: &mut Checks) {
    let Some(action) = item.get("action") else {
        return;
    };
    checks.typed(
        Some(action),
        &["object", "null"],
        false,
        &format!("{path}.action"),
    );
    let Some(action_object) = action.as_object() else {
        return;
    };
    checks.typed(
        action_object.get("type"),
        &["string"],
        true,
        &format!("{path}.action.type"),
    );
    let action_type = action_object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    for key in ["x", "y", "scroll_x", "scroll_y"] {
        if action_object.contains_key(key) {
            checks.typed(
                action_object.get(key),
                &["integer"],
                true,
                &format!("{path}.action.{key}"),
            );
        }
    }
    if let Some(keys) = action_object.get("keys") {
        checks.typed(
            Some(keys),
            &["array", "null"],
            false,
            &format!("{path}.action.keys"),
        );
        if let Some(keys) = keys.as_array() {
            for (index, key) in keys.iter().enumerate() {
                checks.typed(
                    Some(key),
                    &["string"],
                    true,
                    &format!("{path}.action.keys[{index}]"),
                );
            }
        }
    }
    if action_type == "drag" {
        if let Some(points) = action_object.get("path") {
            checks.typed(
                Some(points),
                &["array"],
                true,
                &format!("{path}.action.path"),
            );
            if let Some(points) = points.as_array() {
                for (index, point) in points.iter().enumerate() {
                    let point_path = format!("{path}.action.path[{index}]");
                    checks.typed(Some(point), &["object"], true, &point_path);
                    check_object_fields(
                        Some(point),
                        &point_path,
                        &[("x", &["integer"][..], true), ("y", &["integer"][..], true)],
                        checks,
                    );
                }
            }
        }
    }
}

fn inspect_tools<'a>(
    declared: &'a [Value],
    path: &str,
    depth: usize,
    tools: &mut Vec<&'a Value>,
    checks: &mut Checks,
) {
    if depth >= 8 {
        checks.unknown();
        return;
    }
    for (index, tool) in declared.iter().enumerate() {
        let path = format!("{path}[{index}]");
        checks.typed(Some(tool), &["object"], true, &path);
        if !tool.is_object() {
            continue;
        }
        checks.typed(tool.get("type"), &["string"], true, &format!("{path}.type"));
        let kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
        if !kind.is_empty() && !contract().tool_types.iter().any(|t| t == kind) {
            checks.unknown();
        }
        if matches!(kind, "function" | "custom" | "namespace") {
            checks.typed(tool.get("name"), &["string"], true, &format!("{path}.name"));
        }
        if kind == "function" {
            checks.typed(
                tool.get("strict"),
                &["boolean", "null"],
                false,
                &format!("{path}.strict"),
            );
        }
        if kind == "namespace" {
            checks.typed(
                tool.get("tools"),
                &["array"],
                true,
                &format!("{path}.tools"),
            );
            if let Some(nested) = tool.get("tools").and_then(Value::as_array) {
                inspect_tools(nested, &format!("{path}.tools"), depth + 1, tools, checks);
            }
        }
        inspect_tool_fields(tool, &path, kind, checks);
        tools.push(tool);
    }
}

fn inspect_tool_fields(tool: &Value, path: &str, kind: &str, checks: &mut Checks) {
    if kind == "function" {
        check_present_type(tool, "parameters", &["object", "null"], path, checks);
    }
    if kind == "file_search" {
        check_present_type(tool, "vector_store_ids", &["array"], path, checks);
        check_present_type(tool, "filters", &["object", "null"], path, checks);
        check_present_type(tool, "max_num_results", &["integer"], path, checks);
        check_present_type(tool, "ranking_options", &["object"], path, checks);
    }
    if matches!(kind, "computer_use_preview" | "computer") {
        for field in ["display_height", "display_width"] {
            check_present_type(tool, field, &["integer"], path, checks);
        }
        check_present_type(tool, "environment", &["string"], path, checks);
    }
    if matches!(
        kind,
        "web_search"
            | "web_search_2025_08_26"
            | "web_search_preview"
            | "web_search_preview_2025_03_11"
    ) {
        check_present_type(tool, "search_content_types", &["array"], path, checks);
        check_present_type(tool, "user_location", &["object", "null"], path, checks);
        check_present_type(tool, "search_context_size", &["string"], path, checks);
    }
    if kind == "video_read" {
        checks.typed(
            tool.get("execution"),
            &["string"],
            true,
            &format!("{path}.execution"),
        );
    }
}

fn check_present_type(object: &Value, key: &str, types: &[&str], path: &str, checks: &mut Checks) {
    if let Some(value) = object.get(key) {
        checks.typed(Some(value), types, false, &format!("{path}.{key}"));
    }
}

fn inspect_choice(choice: Option<&Value>, tools: &[&Value], checks: &mut Checks, depth: usize) {
    if depth >= 8 {
        checks.unknown();
        return;
    }
    let Some(choice) = choice.filter(|v| !v.is_null()) else {
        return;
    };
    if let Some(mode) = choice.as_str() {
        if mode == "required" && tools.is_empty() {
            checks.finding(
                "tool_choice_without_tools",
                "error",
                "Required tool choice has no declared tools",
            );
        } else if !matches!(mode, "none" | "auto" | "required") {
            checks.unknown();
        }
        return;
    }
    if !choice.is_object() {
        return;
    }
    checks.typed(choice.get("type"), &["string"], true, "tool_choice.type");
    let kind = choice.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "allowed_tools" {
        checks.typed(choice.get("mode"), &["string"], true, "tool_choice.mode");
        checks.typed(choice.get("tools"), &["array"], true, "tool_choice.tools");
        if let Some(allowed) = choice.get("tools").and_then(Value::as_array) {
            for item in allowed {
                inspect_choice(Some(item), tools, checks, depth + 1);
            }
        }
        return;
    }
    // The create reference retains preview search choices; the search guide
    // also permits a specific modern web-search choice.
    if !contract().tool_choice_types.iter().any(|t| t == kind)
        && !matches!(kind, "web_search" | "web_search_2025_08_26")
    {
        checks.unknown();
        return;
    }
    if matches!(kind, "function" | "custom") {
        checks.typed(choice.get("name"), &["string"], true, "tool_choice.name");
    }
    let matches = tools.iter().any(|tool| {
        let declared_kind = tool.get("type").and_then(Value::as_str).unwrap_or("");
        (kind == declared_kind
            || (kind.starts_with("web_search") && declared_kind.starts_with("web_search"))
            || (matches!(kind, "computer" | "computer_use" | "computer_use_preview")
                && matches!(
                    declared_kind,
                    "computer" | "computer_use" | "computer_use_preview"
                )))
            && (!matches!(kind, "function" | "custom") || choice.get("name") == tool.get("name"))
            && (kind != "mcp" || choice.get("server_label") == tool.get("server_label"))
    });
    if !matches {
        checks.finding(
            "undeclared_tool_choice",
            // Dynamic tool search and namespaces can supply declarations later.
            if tools.iter().any(|tool| {
                matches!(
                    tool.get("type").and_then(Value::as_str),
                    Some("tool_search" | "namespace")
                )
            }) {
                "warning"
            } else {
                "error"
            },
            "An explicit tool choice has no matching declaration in tools or additional_tools",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn codes(body: Value) -> Vec<&'static str> {
        inspect(&body, true)
            .iter()
            .map(|finding| finding.code)
            .collect()
    }

    #[test]
    fn accepts_optional_nulls_prompt_only_and_current_documented_extensions() {
        for body in [
            json!({}),
            json!({"prompt":{"id":"fixture"}}),
            json!({"input":"text","stream":null,"reasoning":null,"tools":null,"tool_choice":null}),
            json!({"input":[
                {"type":"additional_tools","role":"developer","tools":[{"type":"web_search"}]},
                {"type":"web_search_call"},
                {"type":"compaction_trigger"}
            ],"tool_choice":"none"}),
            json!({"input":[{"type":"message","role":"user","content":[
                {"type":"input_text","text":"fixture"},
                {"type":"input_audio","audio_url":"https://example.invalid/audio","format":{"type":"audio/wav"}},
                {"type":"input_video_reference","execution":"client","video_id":"video-fixture"}
            ]}]}),
            json!({"tools":[{"type":"clock"},{"type":"video_read","execution":"client"}]}),
            json!({"input":[{"id":"server-item"},{"type":"function_call_output","output":[]}]}),
        ] {
            assert!(codes(body).is_empty());
        }
    }

    #[test]
    fn checks_the_documented_background_image_and_storage_option_types() {
        assert!(codes(json!({
            "background_options": {"completion_window": "soonest"},
            "image": {"context_compression": "auto"},
            "storage_routing": {"routing_key": "fixture"}
        }))
        .is_empty());
        assert!(codes(json!({"storage_routing": null})).is_empty());

        let findings = inspect(
            &json!({"background_options": [], "image": false, "storage_routing": "fixture"}),
            true,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_field_type");
        assert_eq!(findings[0].count, 3);
        assert!(!findings[0].detail.contains("fixture"));
    }

    #[test]
    fn validates_new_nested_fields_and_integer_fields() {
        assert!(codes(json!({
            "max_output_tokens": 4,
            "max_tool_calls": 2,
            "top_logprobs": 0,
            "context_management": [{"type": "compact", "compact_threshold": 120}],
            "conversation": {"id": "conv_fixture"},
            "prompt_cache_options": {"prewarm": true, "ttl": "30m"}
        }))
        .is_empty());

        let findings = inspect(
            &json!({
                "max_output_tokens": 1.5,
                "context_management": [{"type": "compact", "compact_threshold": 1.5}],
                "conversation": {"id": false},
                "prompt_cache_options": {"prewarm": "yes"}
            }),
            false,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_field_type");
        assert_eq!(findings[0].count, 4);
        assert!(findings[0].detail.contains("max_output_tokens"));
        assert!(findings[0].detail.contains("conversation.id"));
    }

    #[test]
    fn malformed_history_does_not_suppress_orphaned_output_detection() {
        assert!(!uses_server_history(&json!({"conversation": []})));
        assert!(!uses_server_history(&json!({"conversation": {"id": 42}})));
        assert!(uses_server_history(
            &json!({"conversation": {"id": "fixture"}})
        ));
    }

    #[test]
    fn type_less_items_are_advisory_when_they_are_not_messages_or_references() {
        let findings = inspect(&json!({"input": [{"id": "fixture", "extra": true}]}), false);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_unverified_extension");
        assert_eq!(findings[0].severity, "info");
    }

    #[test]
    fn unknown_typed_items_with_message_like_fields_remain_extensions() {
        let findings = inspect(
            &json!({
                "input": [{"type": "future_message_variant", "role": "user", "content": "fixture"}]
            }),
            false,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_unverified_extension");
        assert_eq!(findings[0].severity, "info");
    }

    #[test]
    fn validates_new_official_call_item_shapes() {
        assert!(codes(json!({
            "input": [
                {"type":"apply_patch_call", "call_id":"c", "operation":{"type":"update_file", "path":"p", "diff":"d"}, "status":"completed"},
                {"type":"shell_call", "call_id":"c", "action":{"commands":["echo ok"]}},
                {"type":"program", "id":"p", "call_id":"c", "code":"x", "fingerprint":"f"},
                {"type":"clock_call", "id":"i", "call_id":"c"},
                {"type":"reasoning_deadline", "id":"i", "deadline":"24h", "reason":"updated"}
            ]
        }))
        .is_empty());

        let findings = inspect(
            &json!({
                "input": [
                    {"type":"apply_patch_call", "call_id":false, "operation":{"type":"update_file", "path":"p"}, "status":"completed"},
                    {"type":"shell_call", "call_id":"c", "action":{"commands":"echo ok"}},
                    {"type":"program_output", "id":"p", "call_id":"c", "result":false, "status":"completed"}
                ]
            }),
            false,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_field_type");
        assert_eq!(findings[0].count, 4);
    }

    #[test]
    fn validates_media_message_content_shapes() {
        let findings = inspect(
            &json!({
                "input": [{
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_audio", "audio_url": false},
                        {"type": "input_video_reference", "execution": 7}
                    ]
                }]
            }),
            false,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_field_type");
        assert_eq!(findings[0].count, 2);
        assert!(findings[0].detail.contains("input[0].content[0].audio_url"));
        assert!(findings[0].detail.contains("input[0].content[1].execution"));
    }

    #[test]
    fn validates_new_video_tool_shape() {
        let findings = inspect(
            &json!({"tools":[{"type":"video_read","execution":false}]}),
            false,
        );
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_field_type");
        assert_eq!(findings[0].count, 1);
        assert!(findings[0].detail.contains("tools[0].execution"));
    }

    #[test]
    fn undocumented_legacy_local_shell_items_remain_advisory() {
        let body = json!({
            "input": [{"type": "local_shell_call"}, {"type": "local_shell_call_output"}],
            "tools": [{"type": "local_shell"}]
        });
        let findings = inspect(&body, true);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "responses_unverified_extension");
        assert_eq!(findings[0].severity, "info");
        assert_eq!(findings[0].count, 3);
    }

    #[test]
    fn known_field_types_are_redacted_and_bounded() {
        let body = json!({"model":42,"stream":"private","reasoning":{"effort":42},
            "input":[{"type":"function_call","call_id":"private","name":"private","arguments":{"secret":true}}]});
        let findings = inspect(&body, true);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].count, 4);
        assert!(findings[0].detail.contains("input[0].arguments"));
        assert!(!findings[0].detail.contains("private"));
        assert!(!findings[0].detail.contains("secret"));
        let body = json!({"input":vec![Value::Bool(false); 1000]});
        let findings = inspect(&body, true);
        assert_eq!(findings[0].count, 1000);
        assert!(findings[0].detail.len() < 400);
    }

    #[test]
    fn checks_replay_invariants_without_mutation() {
        let body = json!({"conversation":"private","previous_response_id":"private",
            "input":[{"type":"compaction_trigger"},{"type":"additional_tools","role":"user","tools":[]},
            {"type":"web_search_call"}]});
        let original = body.clone();
        assert_eq!(
            codes(body.clone()),
            vec![
                "additional_tools_role",
                "compaction_trigger_not_last",
                "conversation_previous_response_conflict",
                "undeclared_web_search_history"
            ]
        );
        assert_eq!(body, original);
        assert!(uses_server_history(&json!({"previous_response_id":"id"})));
        assert!(!uses_server_history(&json!({"conversation":null})));
        assert!(!inspect(&body, false)
            .iter()
            .any(|f| f.code == "undeclared_web_search_history"));
    }

    #[test]
    fn checks_explicit_tool_choices_and_reuses_lite_declarations() {
        assert_eq!(
            codes(json!({"tools":[],"tool_choice":"required"})),
            vec!["tool_choice_without_tools"]
        );
        assert_eq!(
            codes(json!({"tools":[{"type":"function","name":"a"}],
            "tool_choice":{"type":"function","name":"b"}})),
            vec!["undeclared_tool_choice"]
        );
        assert!(codes(json!({"input":[{"type":"additional_tools","role":"developer",
            "tools":[{"type":"function","name":"a"}]}],"tool_choice":{"type":"function","name":"a"}})).is_empty());
        assert!(codes(json!({"tools":[{"type":"web_search_preview"}],
            "tool_choice":{"type":"web_search"}}))
        .is_empty());
        assert!(codes(json!({"tools":[{"type":"namespace","name":"n","tools":[{"type":"function","name":"a"}]}],
            "tool_choice":{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"a"}]}})).is_empty());
    }

    #[test]
    fn unknown_extensions_pass_through_and_are_never_echoed() {
        let body = json!({"private_key":true,"input":[{"type":"private_kind"}],
            "tools":[{"type":"private_tool"}],"tool_choice":{"type":"future_choice"}});
        let findings = inspect(&body, true);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].count, 4);
        assert_eq!(findings[0].severity, "info");
        assert!(!findings[0].detail.contains("private"));
    }

    #[test]
    fn accepts_reviewed_optional_find_in_page_urls_without_mutating_history() {
        for url in [
            None,
            Some(Value::Null),
            Some(json!("https://example.invalid/page")),
        ] {
            let mut action = json!({"type":"find_in_page", "pattern":"redacted fixture"});
            if let Some(url) = url {
                action["url"] = url;
            }
            let body = json!({"input":[{"type":"web_search_call", "id":"fixture", "status":"completed", "action":action}]});
            let before = body.clone();
            assert!(inspect(&body, false).is_empty());
            assert_eq!(body, before);
        }
    }

    #[test]
    fn accepts_nullable_item_references_without_weakening_other_item_types() {
        for item in [
            json!({"id":"server-item"}),
            json!({"id":"server-item","type":null}),
            json!({"id":"server-item","type":"item_reference"}),
        ] {
            assert!(codes(json!({"input":[item]})).is_empty());
        }
        for item in [
            json!({"id":false,"type":null}),
            json!({"type":"item_reference"}),
            json!({"id":"server-item","type":null,"role":"user","content":"text"}),
            json!({"id":"server-item","type":null,"call_id":"call","name":"tool","arguments":"{}"}),
        ] {
            assert_eq!(codes(json!({"input":[item]})), vec!["responses_field_type"]);
        }
    }

    #[test]
    fn tool_choices_use_their_own_union_and_computer_aliases() {
        for (choice, declared) in [
            ("computer", "computer"),
            ("computer_use", "computer"),
            ("computer_use_preview", "computer_use_preview"),
            ("web_search", "web_search"),
            ("web_search", "web_search_preview"),
            ("web_search_preview_2025_03_11", "web_search_2025_08_26"),
        ] {
            assert!(
                codes(json!({
                    "tools":[{"type":declared}],
                    "tool_choice":{"type":choice}
                }))
                .is_empty(),
                "{choice} must match its {declared} declaration"
            );
        }
        assert_eq!(
            codes(json!({"tool_choice":{"type":"computer_use"}})),
            vec!["undeclared_tool_choice"]
        );
        for kind in ["namespace", "tool_search", "local_shell"] {
            let findings = inspect(
                &json!({
                    "tools":[{"type":kind,"name":"fixture","tools":[]}],
                    "tool_choice":{"type":kind}
                }),
                false,
            );
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].code, "responses_unverified_extension");
            assert_eq!(findings[0].severity, "info");
        }
    }
}
