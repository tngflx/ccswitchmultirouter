use super::{SchemaChannel, SchemaCheck, SchemaStatus};
use chrono::{DateTime, Utc};
use reqwest::{redirect::Policy, Client};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

const LATEST_STABLE: &str = "https://api.github.com/repos/openai/codex/releases/latest";
const RECENT_RELEASES: &str = "https://api.github.com/repos/openai/codex/releases?per_page=5";
const SCHEMA_ORIGIN: &str = "https://raw.githubusercontent.com/openai/codex";
const CONFIG_SCHEMA: &str = "codex-rs/core/config.schema.json";
const CONFIG_READ_SCHEMA: &str =
    "codex-rs/app-server-protocol/schema/json/v2/ConfigReadResponse.json";
const RELEASE_BYTES: usize = 3 * 1024 * 1024;
const SCHEMA_BYTES: usize = 1024 * 1024;

struct ReviewedSchemas {
    version: &'static str,
    config: &'static str,
    config_read: &'static str,
}

// To advance either baseline, review both official schema files at the
// replacement release tag against CCSwitchMulti's generated config and native
// config/read probe. Record the new version and the two schema_digest hashes
// (SHA-256 of compact, recursively key-sorted JSON after schema annotation removal).
const STABLE_BASELINE: ReviewedSchemas = ReviewedSchemas {
    version: "0.174.0",
    config: "f5f6ecb08b9e51b3a74358c75404d23d09afd4ebb8a271d2734f9c9719e85e6c",
    config_read: "969afc083048f9d98faeb3215dff63f12121938e76c100254645c2c62d4544ef",
};
const PRERELEASE_BASELINE: ReviewedSchemas = ReviewedSchemas {
    version: "0.176.0-alpha.28",
    config: "598a7d066732580ee2d21f08aa06763852e34266370cdbbf5217376b35319cde",
    config_read: "969afc083048f9d98faeb3215dff63f12121938e76c100254645c2c62d4544ef",
};

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<DateTime<Utc>>,
}

impl Release {
    fn version(&self, prerelease: bool) -> Option<&str> {
        if self.draft || self.prerelease != prerelease || self.published_at.is_none() {
            return None;
        }
        let version = self.tag_name.strip_prefix("rust-v")?;
        let parsed = semver::Version::parse(version).ok()?;
        (version.len() <= 48 && parsed.build.is_empty() && prerelease != parsed.pre.is_empty())
            .then_some(version)
    }
}

fn latest_prerelease(releases: &[Release]) -> Option<&str> {
    releases
        .iter()
        .filter_map(|release| Some((release.published_at?, release.version(true)?)))
        .max_by_key(|(published_at, _)| *published_at)
        .map(|(_, version)| version)
}

/// Visit schema nodes only. Maps of properties and definitions may themselves
/// contain names such as "description", and defaults/enums may contain objects.
fn strip_schema_annotations(value: &mut Value) {
    let Some(schema) = value.as_object_mut() else {
        return;
    };
    for annotation in ["description", "title", "$comment", "examples"] {
        schema.remove(annotation);
    }
    for (key, child) in schema {
        match key.as_str() {
            "properties" | "patternProperties" | "definitions" | "$defs" | "dependentSchemas"
            | "dependencies" => {
                if let Some(map) = child.as_object_mut() {
                    map.values_mut().for_each(strip_schema_annotations);
                }
            }
            "items" | "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Some(items) = child.as_array_mut() {
                    items.iter_mut().for_each(strip_schema_annotations);
                } else if key == "items" {
                    strip_schema_annotations(child);
                }
            }
            "additionalProperties"
            | "additionalItems"
            | "unevaluatedProperties"
            | "unevaluatedItems"
            | "propertyNames"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "contentSchema" => strip_schema_annotations(child),
            _ => {}
        }
    }
}

fn schema_digest(mut value: Value) -> Option<String> {
    if !value.get("$schema")?.is_string()
        || value.get("type")?.as_str()? != "object"
        || value.get("properties")?.as_object()?.is_empty()
    {
        return None;
    }
    strip_schema_annotations(&mut value);
    value.sort_all_objects();
    Some(hex::encode(Sha256::digest(
        serde_json::to_vec(&value).ok()?,
    )))
}

fn schema_status(result: Option<Value>, baseline: &str) -> SchemaStatus {
    match result.and_then(schema_digest) {
        Some(digest) if digest == baseline => SchemaStatus::Unchanged,
        Some(_) => SchemaStatus::Changed,
        None => SchemaStatus::Unavailable,
    }
}

fn compare_contracts(
    config: Option<Value>,
    config_read: Option<Value>,
    reviewed_config: &str,
    reviewed_config_read: &str,
) -> SchemaStatus {
    match (
        schema_status(config, reviewed_config),
        schema_status(config_read, reviewed_config_read),
    ) {
        (SchemaStatus::Changed, _) | (_, SchemaStatus::Changed) => SchemaStatus::Changed,
        (SchemaStatus::Unchanged, SchemaStatus::Unchanged) => SchemaStatus::Unchanged,
        _ => SchemaStatus::Unavailable,
    }
}

async fn fetch_json<T: DeserializeOwned>(client: &Client, url: &str, limit: usize) -> Option<T> {
    let mut response = client.get(url).send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

async fn discover_version(client: &Client, channel: &SchemaChannel) -> Option<String> {
    match channel {
        SchemaChannel::Stable => {
            let release: Release = fetch_json(client, LATEST_STABLE, RELEASE_BYTES).await?;
            release.version(false).map(str::to_owned)
        }
        SchemaChannel::Prerelease => {
            let releases: Vec<Release> = fetch_json(client, RECENT_RELEASES, RELEASE_BYTES).await?;
            latest_prerelease(&releases).map(str::to_owned)
        }
    }
}

async fn check_channel(client: Option<&Client>, channel: SchemaChannel) -> SchemaCheck {
    let baseline = match channel {
        SchemaChannel::Stable => &STABLE_BASELINE,
        SchemaChannel::Prerelease => &PRERELEASE_BASELINE,
    };
    let version = match client {
        Some(client) => discover_version(client, &channel).await,
        None => None,
    };
    let (config, config_read) = match (client, version.as_deref()) {
        (Some(client), Some(version)) => {
            let config_url = format!("{SCHEMA_ORIGIN}/rust-v{version}/{CONFIG_SCHEMA}");
            let config_read_url = format!("{SCHEMA_ORIGIN}/rust-v{version}/{CONFIG_READ_SCHEMA}");
            tokio::join!(
                fetch_json(client, &config_url, SCHEMA_BYTES),
                fetch_json(client, &config_read_url, SCHEMA_BYTES),
            )
        }
        _ => (None, None),
    };
    SchemaCheck {
        channel,
        reviewed_version: baseline.version.to_owned(),
        version,
        status: compare_contracts(config, config_read, baseline.config, baseline.config_read),
    }
}

pub(super) async fn check() -> Vec<SchemaCheck> {
    // A dedicated public client follows reqwest's standard system proxy behavior.
    // It carries no app/provider credentials and accepts no redirected origin.
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .user_agent("CCSwitchMulti/codex-schema-monitor")
        .build()
        .ok();
    let (stable, prerelease) = tokio::join!(
        check_channel(client.as_ref(), SchemaChannel::Stable),
        check_channel(client.as_ref(), SchemaChannel::Prerelease),
    );
    vec![stable, prerelease]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema_fixture() -> Value {
        json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "description": "Original wording",
            "properties": {
                "desktop": {"type": "object", "properties": {"description": {"type": "string"}}},
                "model_providers": {"additionalProperties": {"$ref": "#/definitions/Provider"}},
            },
            "definitions": {
                "Provider": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": {"type": "string"},
                        "wire_api": {"enum": ["responses", "chat"]},
                        "preference": {"default": {"description": "literal"}},
                    }
                }
            }
        })
    }

    #[test]
    fn schema_monitor_ignores_annotation_churn_and_object_key_order() {
        let fixture = schema_fixture();
        let mut annotated = fixture.clone();
        annotated["description"] = json!("Updated wording");
        annotated["definitions"]["Provider"]["title"] = json!("Provider settings");
        annotated["properties"]["desktop"]["properties"]["description"]["examples"] =
            json!(["example desktop description"]);
        annotated.sort_all_objects();
        assert_eq!(schema_digest(fixture), schema_digest(annotated));
    }

    #[test]
    fn schema_monitor_reports_required_fields_and_enums_as_structural_changes() {
        let fixture = schema_fixture();
        let baseline = schema_digest(fixture.clone()).unwrap();
        for (pointer, replacement) in [
            (
                "/definitions/Provider/required",
                json!(["name", "wire_api"]),
            ),
            (
                "/definitions/Provider/properties/wire_api/enum",
                json!(["responses"]),
            ),
            (
                "/properties/desktop/properties/description/type",
                json!("number"),
            ),
            (
                "/definitions/Provider/properties/preference/default/description",
                json!("changed literal"),
            ),
        ] {
            let mut edited = fixture.clone();
            *edited.pointer_mut(pointer).unwrap() = replacement;
            assert!(matches!(
                schema_status(Some(edited), &baseline),
                SchemaStatus::Changed
            ));
        }
        assert!(matches!(
            schema_status(Some(fixture), &baseline),
            SchemaStatus::Unchanged
        ));
    }

    #[test]
    fn schema_monitor_leaves_failed_or_malformed_lookups_unavailable() {
        for input in [
            None,
            Some(json!({})),
            Some(json!({"message": "rate limit"})),
        ] {
            assert!(matches!(
                schema_status(input, STABLE_BASELINE.config),
                SchemaStatus::Unavailable
            ));
        }
        assert_eq!(latest_prerelease(&[]), None);
    }

    #[test]
    fn schema_monitor_reports_change_to_either_contract() {
        let config = schema_fixture();
        let config_read = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "required": ["config"],
            "properties": {"config": {"type": "object"}},
        });
        let config_hash = schema_digest(config.clone()).unwrap();
        let config_read_hash = schema_digest(config_read.clone()).unwrap();
        let mut changed_config = config.clone();
        changed_config["properties"]["model_provider"] = json!({"type": "string"});
        let mut changed_config_read = config_read.clone();
        changed_config_read["required"] = json!(["config", "origins"]);

        assert!(matches!(
            compare_contracts(
                Some(config.clone()),
                Some(config_read.clone()),
                &config_hash,
                &config_read_hash
            ),
            SchemaStatus::Unchanged
        ));
        assert!(matches!(
            compare_contracts(
                Some(changed_config),
                Some(config_read.clone()),
                &config_hash,
                &config_read_hash
            ),
            SchemaStatus::Changed
        ));
        assert!(matches!(
            compare_contracts(
                Some(config.clone()),
                Some(changed_config_read.clone()),
                &config_hash,
                &config_read_hash
            ),
            SchemaStatus::Changed
        ));
        assert!(matches!(
            compare_contracts(Some(config), None, &config_hash, &config_read_hash),
            SchemaStatus::Unavailable
        ));
        assert!(matches!(
            compare_contracts(
                None,
                Some(changed_config_read),
                &config_hash,
                &config_read_hash
            ),
            SchemaStatus::Changed
        ));
    }

    #[test]
    fn schema_monitor_selects_latest_published_codex_prerelease() {
        let releases: Vec<Release> = serde_json::from_value(json!([
            {"tag_name":"rust-v0.175.0", "draft":false, "prerelease":false, "published_at":"2026-12-08T20:00:00Z"},
            {"tag_name":"rust-v0.177.0-alpha.2", "draft":true, "prerelease":true, "published_at":"2026-12-08T20:00:00Z"},
            {"tag_name":"rust-v0.177.0-alpha.3", "draft":false, "prerelease":true, "published_at":null},
            {"tag_name":"rust-v0.176.0-alpha.7/../../not-a-tag", "draft":false, "prerelease":true, "published_at":"2026-12-08T20:00:00Z"},
            {"tag_name":"rust-v0.176.0-alpha.6", "draft":false, "prerelease":true, "published_at":"2026-12-06T01:00:00Z"},
            {"tag_name":"rust-v0.176.0-alpha.7", "draft":false, "prerelease":true, "published_at":"2026-12-06T20:00:00Z"},
        ])).unwrap();
        assert_eq!(releases[0].version(false), Some("0.175.0"));
        assert_eq!(latest_prerelease(&releases), Some("0.176.0-alpha.7"));
    }
}
