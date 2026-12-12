use crate::app_config::AppType;
use crate::codex_config;
use crate::error::AppError;
#[cfg(test)]
use crate::services::provider::build_codex_live_config_for_provider;
use crate::services::provider::{
    prepare_codex_live_config_for_provider, PreparedCodexProviderConfig,
};
use crate::store::AppState;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{Emitter, Manager, State};

const LAST_ACTION_KEY: &str = "codex_config_consistency:last_action";
const LAST_ACTUAL_FINGERPRINT_KEY: &str = "codex_config_consistency:last_actual_fingerprint";
const LAST_PROVIDER_ID_KEY: &str = "codex_config_consistency:last_provider_id";
const ACKNOWLEDGEMENT_KEY: &str = "codex_config_consistency:acknowledgement_v1";
const MANAGED_ACTIVATION_RECEIPT_FILENAME: &str = "codex-managed-config-activation.json";

#[cfg(test)]
thread_local! {
    static RUNTIME_ACTIVATION_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexManagedConfigActivationReceipt {
    managed_fingerprint: String,
    written_at_ms: i64,
    written_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexConfigConsistencyState {
    Consistent,
    ExternalDrift,
    NotApplicable,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexConfigRuntimeActivationState {
    NotRunning,
    Current,
    RestartRequired,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexConfigRuntimeActivation {
    pub state: CodexConfigRuntimeActivationState,
    pub app_server_started_at: Option<String>,
    pub config_modified_at: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexConfigConsistencyReport {
    pub state: CodexConfigConsistencyState,
    pub provider_id: Option<String>,
    pub expected_fingerprint: Option<String>,
    pub actual_fingerprint: Option<String>,
    pub changed_keys: Vec<String>,
    pub reason: Option<String>,
    pub runtime_activation: CodexConfigRuntimeActivation,
}

impl CodexConfigConsistencyReport {
    /// Runtime activation can settle independently of the displayed config
    /// evidence. Acknowledgements only bind the latter, so an action must not
    /// be rejected just because a Codex app-server timestamp advanced after
    /// the dialog was shown.
    fn matches_config_evidence(&self, observed: &Self) -> bool {
        self.state == observed.state
            && self.provider_id == observed.provider_id
            && self.expected_fingerprint == observed.expected_fingerprint
            && self.actual_fingerprint == observed.actual_fingerprint
            && self.changed_keys == observed.changed_keys
            && self.reason == observed.reason
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexConfigConsistencyAction {
    ApplyCcsm,
    KeepCodex,
    Later,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodexConfigConsistencyAcknowledgement {
    provider_id: Option<String>,
    expected_fingerprint: Option<String>,
    actual_fingerprint: Option<String>,
    app_server_started_at: Option<String>,
    config_modified_at: Option<String>,
    reason: Option<String>,
    action: CodexConfigConsistencyAction,
    acknowledged_at_ms: i64,
}

fn canonicalize_toml_value(value: &toml::Value) -> JsonValue {
    match value {
        toml::Value::String(value) => JsonValue::String(value.clone()),
        toml::Value::Integer(value) => JsonValue::Number((*value).into()),
        toml::Value::Float(value) => serde_json::Number::from_f64(*value)
            .map(JsonValue::Number)
            .unwrap_or_else(|| JsonValue::String(value.to_string())),
        toml::Value::Boolean(value) => JsonValue::Bool(*value),
        toml::Value::Datetime(value) => JsonValue::String(value.to_string()),
        toml::Value::Array(values) => {
            JsonValue::Array(values.iter().map(canonicalize_toml_value).collect())
        }
        toml::Value::Table(values) => {
            let mut object = JsonMap::new();
            for (name, value) in values {
                object.insert(name.clone(), canonicalize_toml_value(value));
            }
            JsonValue::Object(object)
        }
    }
}

#[cfg(test)]
fn canonicalize_toml(text: &str) -> Result<JsonValue, AppError> {
    let value = text.parse::<toml::Value>().map_err(|error| {
        AppError::Config(format!("Codex config.toml semantic parse failed: {error}"))
    })?;
    Ok(canonicalize_toml_value(&value))
}

#[cfg(test)]
pub(crate) fn fingerprint_toml(text: &str) -> Result<String, AppError> {
    let canonical = canonicalize_toml(text)?;
    let bytes = serde_json::to_vec(&canonical)
        .map_err(|error| AppError::JsonSerialize { source: error })?;
    let digest = Sha256::digest(bytes);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

const CCSM_MANAGED_TOP_LEVEL_KEYS: &[&str] = &[
    "model",
    "model_provider",
    "model_catalog_json",
    "openai_base_url",
    "experimental_bearer_token",
];
const CCSM_CATALOG_REVISION_KEY: &str = "model_catalog_json.ccswitch_revision";
const CODEX_GLOBAL_CONTEXT_KEYS: &[&str] =
    &["model_context_window", "model_auto_compact_token_limit"];

fn active_model_provider_id(value: &toml::Value) -> Option<String> {
    value
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn ccsm_owned_projection(
    text: &str,
    provider_id_hint: Option<&str>,
    owns_official_context: bool,
) -> Result<JsonValue, AppError> {
    let value = text.parse::<toml::Value>().map_err(|error| {
        AppError::Config(format!("Codex config.toml semantic parse failed: {error}"))
    })?;
    let root = value
        .as_table()
        .ok_or_else(|| AppError::Config("Codex config.toml root must be a table".to_string()))?;
    let mut managed = toml::map::Map::new();

    for key in CCSM_MANAGED_TOP_LEVEL_KEYS {
        if let Some(value) = root.get(*key) {
            managed.insert((*key).to_string(), value.clone());
        }
    }

    if root
        .get(crate::codex_config::CODEX_WEB_SEARCH_FIELD)
        .and_then(toml::Value::as_str)
        == Some(crate::codex_config::CODEX_WEB_SEARCH_DISABLED)
    {
        managed.insert(
            crate::codex_config::CODEX_WEB_SEARCH_FIELD.to_string(),
            root[crate::codex_config::CODEX_WEB_SEARCH_FIELD].clone(),
        );
    }

    let provider_id = provider_id_hint
        .map(str::to_string)
        .or_else(|| active_model_provider_id(&value));
    if owns_official_context
        || provider_id.as_deref() == Some(codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
    {
        for key in CODEX_GLOBAL_CONTEXT_KEYS {
            if let Some(value) = root.get(*key) {
                managed.insert((*key).to_string(), value.clone());
            }
        }
    }

    if let Some(provider_id) = provider_id {
        if let Some(provider) = root
            .get("model_providers")
            .and_then(toml::Value::as_table)
            .and_then(|providers| providers.get(&provider_id))
        {
            let mut providers = toml::map::Map::new();
            providers.insert(provider_id, provider.clone());
            managed.insert("model_providers".to_string(), toml::Value::Table(providers));
        }
    }

    if let Some(revision) = codex_config::codex_model_catalog_revision_from_config(text) {
        managed.insert(
            CCSM_CATALOG_REVISION_KEY.to_string(),
            toml::Value::String(revision),
        );
    }

    Ok(canonicalize_toml_value(&toml::Value::Table(managed)))
}

fn fingerprint_json(value: &JsonValue) -> Result<String, AppError> {
    let bytes =
        serde_json::to_vec(value).map_err(|error| AppError::JsonSerialize { source: error })?;
    let digest = Sha256::digest(bytes);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn managed_fingerprint(
    text: &str,
    provider_id_hint: Option<&str>,
    owns_official_context: bool,
) -> Result<String, AppError> {
    fingerprint_json(&ccsm_owned_projection(
        text,
        provider_id_hint,
        owns_official_context,
    )?)
}

fn active_model_provider_id_from_text(text: &str) -> Result<Option<String>, AppError> {
    let value = text.parse::<toml::Value>().map_err(|error| {
        AppError::Config(format!("Codex config.toml semantic parse failed: {error}"))
    })?;
    Ok(active_model_provider_id(&value))
}

fn flatten_json(value: &JsonValue, prefix: &str, output: &mut BTreeMap<String, String>) {
    match value {
        JsonValue::Object(object) if object.is_empty() && !prefix.is_empty() => {
            output.insert(prefix.to_string(), "{}".to_string());
        }
        JsonValue::Object(object) => {
            for (key, child) in object {
                let child_prefix = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_json(child, &child_prefix, output);
            }
        }
        JsonValue::Array(array) if array.is_empty() => {
            output.insert(prefix.to_string(), "[]".to_string());
        }
        JsonValue::Array(array) => {
            for (index, child) in array.iter().enumerate() {
                flatten_json(child, &format!("{prefix}[{index}]"), output);
            }
        }
        other => {
            output.insert(prefix.to_string(), other.to_string());
        }
    }
}

#[cfg(test)]
pub(crate) fn changed_key_paths(before: &str, after: &str) -> Result<Vec<String>, AppError> {
    let before = canonicalize_toml(before)?;
    let after = canonicalize_toml(after)?;
    let mut before_paths = BTreeMap::new();
    let mut after_paths = BTreeMap::new();
    flatten_json(&before, "", &mut before_paths);
    flatten_json(&after, "", &mut after_paths);
    Ok(before_paths
        .keys()
        .chain(after_paths.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|key| before_paths.get(*key) != after_paths.get(*key))
        .take(64)
        .cloned()
        .collect())
}

fn changed_managed_key_paths(
    expected: &str,
    actual: &str,
    provider_id_hint: Option<&str>,
    owns_official_context: bool,
) -> Result<Vec<String>, AppError> {
    let expected = ccsm_owned_projection(expected, provider_id_hint, owns_official_context)?;
    let actual = ccsm_owned_projection(actual, provider_id_hint, owns_official_context)?;
    let mut expected_paths = BTreeMap::new();
    let mut actual_paths = BTreeMap::new();
    flatten_json(&expected, "", &mut expected_paths);
    flatten_json(&actual, "", &mut actual_paths);
    let revision_changed = expected_paths.remove(CCSM_CATALOG_REVISION_KEY)
        != actual_paths.remove(CCSM_CATALOG_REVISION_KEY);
    let mut changed: std::collections::BTreeSet<_> = expected_paths
        .keys()
        .chain(actual_paths.keys())
        .filter(|key| expected_paths.get(*key) != actual_paths.get(*key))
        .map(String::as_str)
        .collect();
    if revision_changed {
        changed.insert("model_catalog_json");
    }
    Ok(changed.into_iter().take(64).map(str::to_owned).collect())
}

fn copy_or_remove_top_level_item(
    target: &mut toml_edit::DocumentMut,
    expected: &toml_edit::DocumentMut,
    key: &str,
) {
    match expected.get(key).cloned() {
        Some(item) => {
            target.as_table_mut().insert(key, item);
        }
        None => {
            target.as_table_mut().remove(key);
        }
    }
}

fn merge_ccsm_owned_projection(
    current: &str,
    expected: &str,
    owns_official_context: bool,
) -> Result<String, AppError> {
    let mut target = current
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| AppError::Config(format!("Invalid live Codex config.toml: {error}")))?;
    let expected = expected
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| {
            AppError::Config(format!("Invalid expected Codex config.toml: {error}"))
        })?;

    for key in CCSM_MANAGED_TOP_LEVEL_KEYS {
        copy_or_remove_top_level_item(&mut target, &expected, key);
    }
    // An empty canonical catalog cannot use Codex's native pointer on recent
    // clients. Its managed revision is carried by a standalone CCSwitch
    // comment instead; copy/remove that marker without disturbing user
    // comments or other unmanaged document trivia.
    codex_config::copy_codex_empty_catalog_revision(&mut target, &expected);

    match expected
        .get(crate::codex_config::CODEX_WEB_SEARCH_FIELD)
        .and_then(toml_edit::Item::as_str)
    {
        Some(crate::codex_config::CODEX_WEB_SEARCH_DISABLED) => copy_or_remove_top_level_item(
            &mut target,
            &expected,
            crate::codex_config::CODEX_WEB_SEARCH_FIELD,
        ),
        _ => {
            if target
                .get(crate::codex_config::CODEX_WEB_SEARCH_FIELD)
                .and_then(toml_edit::Item::as_str)
                == Some(crate::codex_config::CODEX_WEB_SEARCH_DISABLED)
            {
                target
                    .as_table_mut()
                    .remove(crate::codex_config::CODEX_WEB_SEARCH_FIELD);
            }
        }
    }

    let expected_provider_id = expected
        .get("model_provider")
        .and_then(toml_edit::Item::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    if owns_official_context
        || expected_provider_id.as_deref()
            == Some(codex_config::CC_SWITCH_CODEX_ROUTER_MODEL_PROVIDER_ID)
    {
        for key in CODEX_GLOBAL_CONTEXT_KEYS {
            copy_or_remove_top_level_item(&mut target, &expected, key);
        }
    }

    if let Some(provider_id) = expected_provider_id {
        let expected_provider = expected
            .get("model_providers")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|providers| providers.get(&provider_id))
            .cloned();

        if target.get("model_providers").is_none() {
            target["model_providers"] = toml_edit::table();
        }
        let providers = target
            .get_mut("model_providers")
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| AppError::Config("Codex model_providers must be a table".to_string()))?;
        match expected_provider {
            Some(provider) => {
                providers.insert(&provider_id, provider);
            }
            None => {
                providers.remove(&provider_id);
            }
        }
        if providers.is_empty() {
            target.as_table_mut().remove("model_providers");
        }
    }

    Ok(target.to_string())
}

struct CodexConfigConsistencySnapshot {
    state: CodexConfigConsistencyState,
    provider_id: Option<String>,
    expected_fingerprint: Option<String>,
    actual_fingerprint: Option<String>,
    // The drift fingerprint can include the expected provider's scope or
    // external catalog changes. Activation receipts bind only the live TOML.
    activation_fingerprint: Option<String>,
    changed_keys: Vec<String>,
    reason: Option<String>,
}

impl CodexConfigConsistencySnapshot {
    fn matches_config_evidence(&self, observed: &CodexConfigConsistencyReport) -> bool {
        self.state == observed.state
            && self.provider_id == observed.provider_id
            && self.expected_fingerprint == observed.expected_fingerprint
            && self.actual_fingerprint == observed.actual_fingerprint
            && self.changed_keys == observed.changed_keys
            && self.reason == observed.reason
    }

    fn with_activation_fingerprint(mut self, fingerprint: String) -> Self {
        self.activation_fingerprint = Some(fingerprint);
        self
    }

    fn into_report(self) -> CodexConfigConsistencyReport {
        self.into_report_with_activation(runtime_activation_from_system)
    }

    fn into_report_with_activation(
        self,
        inspect_activation: impl FnOnce(Option<&str>) -> CodexConfigRuntimeActivation,
    ) -> CodexConfigConsistencyReport {
        let runtime_activation = if self.reason.as_deref() == Some("startup_reconciliation_pending")
        {
            CodexConfigRuntimeActivation {
                state: CodexConfigRuntimeActivationState::Unknown,
                app_server_started_at: None,
                config_modified_at: None,
                reason: self.reason.clone(),
            }
        } else {
            inspect_activation(self.activation_fingerprint.as_deref())
        };
        CodexConfigConsistencyReport {
            state: self.state,
            provider_id: self.provider_id,
            expected_fingerprint: self.expected_fingerprint,
            actual_fingerprint: self.actual_fingerprint,
            changed_keys: self.changed_keys,
            reason: self.reason,
            runtime_activation,
        }
    }
}

fn config_snapshot(
    state: CodexConfigConsistencyState,
    provider_id: Option<String>,
    expected_fingerprint: Option<String>,
    actual_fingerprint: Option<String>,
    changed_keys: Vec<String>,
    reason: Option<&str>,
) -> CodexConfigConsistencySnapshot {
    CodexConfigConsistencySnapshot {
        state,
        provider_id,
        expected_fingerprint,
        actual_fingerprint,
        activation_fingerprint: None,
        changed_keys,
        reason: reason.map(str::to_string),
    }
}

fn report_needs_attention(report: &CodexConfigConsistencyReport) -> bool {
    report.state == CodexConfigConsistencyState::ExternalDrift
        || report.runtime_activation.state == CodexConfigRuntimeActivationState::RestartRequired
}

fn short_fingerprint(fingerprint: Option<&str>) -> &str {
    fingerprint
        .filter(|value| value.len() >= 8)
        .map(|value| &value[..8])
        .unwrap_or("none")
}

fn acknowledgement_for_report(
    report: &CodexConfigConsistencyReport,
    action: CodexConfigConsistencyAction,
) -> Option<CodexConfigConsistencyAcknowledgement> {
    if !report_needs_attention(report) || report.actual_fingerprint.is_none() {
        return None;
    }
    Some(CodexConfigConsistencyAcknowledgement {
        provider_id: report.provider_id.clone(),
        expected_fingerprint: report.expected_fingerprint.clone(),
        actual_fingerprint: report.actual_fingerprint.clone(),
        app_server_started_at: report.runtime_activation.app_server_started_at.clone(),
        config_modified_at: report.runtime_activation.config_modified_at.clone(),
        reason: report.reason.clone(),
        action,
        acknowledged_at_ms: system_time_to_millis(SystemTime::now()).unwrap_or_default(),
    })
}

fn read_acknowledgement(
    state: &AppState,
) -> Result<Option<CodexConfigConsistencyAcknowledgement>, AppError> {
    let Some(value) = state.db.get_setting(ACKNOWLEDGEMENT_KEY)? else {
        return Ok(None);
    };
    match serde_json::from_str(&value) {
        Ok(acknowledgement) => Ok(Some(acknowledgement)),
        Err(error) => {
            log::warn!("[CCX-002] Codex config acknowledgement is invalid; ignoring it: {error}");
            Ok(None)
        }
    }
}

fn write_acknowledgement(
    state: &AppState,
    report: &CodexConfigConsistencyReport,
    action: CodexConfigConsistencyAction,
) -> Result<(), AppError> {
    let Some(acknowledgement) = acknowledgement_for_report(report, action) else {
        return Ok(());
    };
    let value = serde_json::to_string(&acknowledgement)
        .map_err(|error| AppError::JsonSerialize { source: error })?;
    state.db.set_setting(ACKNOWLEDGEMENT_KEY, &value)?;
    // Remove the pre-v1 split keys so a legacy partial acknowledgement cannot
    // accidentally suppress a different runtime evidence tuple.
    state.db.delete_setting(LAST_ACTION_KEY)?;
    state.db.delete_setting(LAST_ACTUAL_FINGERPRINT_KEY)?;
    state.db.delete_setting(LAST_PROVIDER_ID_KEY)?;
    log::info!(
        "[CCX-003] Codex config acknowledgement stored: action={action:?}, provider={:?}, actual={}..., reason={:?}",
        report.provider_id,
        short_fingerprint(report.actual_fingerprint.as_deref()),
        report.reason
    );
    Ok(())
}

fn clear_acknowledgement(state: &AppState) -> Result<(), AppError> {
    state.db.delete_setting(ACKNOWLEDGEMENT_KEY)?;
    state.db.delete_setting(LAST_ACTION_KEY)?;
    state.db.delete_setting(LAST_ACTUAL_FINGERPRINT_KEY)?;
    state.db.delete_setting(LAST_PROVIDER_ID_KEY)?;
    Ok(())
}

fn acknowledgement_matches(
    acknowledgement: &CodexConfigConsistencyAcknowledgement,
    report: &CodexConfigConsistencyReport,
) -> bool {
    acknowledgement.provider_id == report.provider_id
        && acknowledgement.expected_fingerprint == report.expected_fingerprint
        && acknowledgement.actual_fingerprint == report.actual_fingerprint
        && acknowledgement.app_server_started_at == report.runtime_activation.app_server_started_at
        && acknowledgement.config_modified_at == report.runtime_activation.config_modified_at
        && acknowledgement.reason == report.reason
}

fn suppress_acknowledged_report(
    state: &AppState,
    report: CodexConfigConsistencyReport,
    include_acknowledged: bool,
) -> Result<CodexConfigConsistencyReport, AppError> {
    if include_acknowledged || !report_needs_attention(&report) {
        return Ok(report);
    }
    let Some(acknowledgement) = read_acknowledgement(state)? else {
        return Ok(report);
    };
    if !acknowledgement_matches(&acknowledgement, &report) {
        return Ok(report);
    }
    log::debug!(
        "[CCX-004] Suppressing acknowledged Codex config evidence: action={:?}, provider={:?}, actual={}..., reason={:?}",
        acknowledgement.action,
        report.provider_id,
        short_fingerprint(report.actual_fingerprint.as_deref()),
        report.reason
    );
    Ok(CodexConfigConsistencyReport {
        state: CodexConfigConsistencyState::Consistent,
        provider_id: report.provider_id,
        expected_fingerprint: report.expected_fingerprint,
        actual_fingerprint: report.actual_fingerprint,
        changed_keys: Vec::new(),
        reason: Some("acknowledged".to_string()),
        runtime_activation: CodexConfigRuntimeActivation {
            state: CodexConfigRuntimeActivationState::Current,
            app_server_started_at: report.runtime_activation.app_server_started_at,
            config_modified_at: report.runtime_activation.config_modified_at,
            reason: Some("acknowledged".to_string()),
        },
    })
}

fn runtime_activation_from_managed_receipt_evidence(
    app_server_started_at_ms: Option<i64>,
    managed_config_written_at_ms: Option<i64>,
    receipt_managed_fingerprint: Option<&str>,
    actual_managed_fingerprint: Option<&str>,
    app_server_started_at: Option<String>,
    managed_config_written_at: Option<String>,
    detection_error: Option<String>,
) -> CodexConfigRuntimeActivation {
    let (state, reason) = if detection_error.is_some() {
        (
            CodexConfigRuntimeActivationState::Unknown,
            Some("app_server_detection_failed".to_string()),
        )
    } else if app_server_started_at_ms.is_none() {
        (CodexConfigRuntimeActivationState::NotRunning, None)
    } else if managed_config_written_at_ms.is_none() {
        (
            CodexConfigRuntimeActivationState::Unknown,
            Some("managed_config_activation_receipt_unavailable".to_string()),
        )
    } else if receipt_managed_fingerprint != actual_managed_fingerprint {
        (
            CodexConfigRuntimeActivationState::Unknown,
            Some("managed_config_activation_receipt_mismatch".to_string()),
        )
    } else if app_server_started_at_ms < managed_config_written_at_ms {
        (
            CodexConfigRuntimeActivationState::RestartRequired,
            Some("app_server_started_before_managed_config".to_string()),
        )
    } else {
        (CodexConfigRuntimeActivationState::Current, None)
    };

    CodexConfigRuntimeActivation {
        state,
        app_server_started_at,
        config_modified_at: managed_config_written_at,
        reason,
    }
}

fn system_time_to_millis(time: SystemTime) -> Option<i64> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_millis()).ok()
}

pub(crate) fn managed_activation_receipt_path() -> std::path::PathBuf {
    crate::config::get_app_config_dir().join(MANAGED_ACTIVATION_RECEIPT_FILENAME)
}

fn read_managed_activation_receipt() -> Result<Option<CodexManagedConfigActivationReceipt>, AppError>
{
    let path = managed_activation_receipt_path();
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(AppError::io(&path, error)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|source| AppError::Json {
            path: path.display().to_string(),
            source,
        })
}

fn managed_activation_fingerprint(config_text: &str) -> Result<String, AppError> {
    managed_fingerprint(config_text, None, false)
}

pub(crate) fn record_managed_config_write(config_text: &str) -> Result<(), AppError> {
    let managed_fingerprint = managed_activation_fingerprint(config_text)?;
    if read_managed_activation_receipt()?
        .as_ref()
        .is_some_and(|receipt| receipt.managed_fingerprint == managed_fingerprint)
    {
        return Ok(());
    }

    let now = SystemTime::now();
    let written_at_ms = system_time_to_millis(now)
        .ok_or_else(|| AppError::Config("managed config write timestamp overflow".to_string()))?;
    let written_at: chrono::DateTime<chrono::Local> = now.into();
    let receipt = CodexManagedConfigActivationReceipt {
        managed_fingerprint,
        written_at_ms,
        written_at: written_at.to_rfc3339(),
    };
    let bytes =
        serde_json::to_vec_pretty(&receipt).map_err(|source| AppError::JsonSerialize { source })?;
    crate::config::atomic_write(&managed_activation_receipt_path(), &bytes)
}

fn runtime_activation_from_system(
    activation_fingerprint: Option<&str>,
) -> CodexConfigRuntimeActivation {
    #[cfg(test)]
    RUNTIME_ACTIVATION_PROBES.with(|count| count.set(count.get() + 1));
    let (processes, detection_error) = crate::commands::query_codex_processes();
    let newest_app_server = processes
        .iter()
        .filter(|process| process.is_app_server)
        .filter_map(|process| {
            let text = process.started_at.as_deref()?;
            let parsed = chrono::DateTime::parse_from_rfc3339(text).ok()?;
            Some((parsed.timestamp_millis(), text.to_string()))
        })
        .max_by_key(|(timestamp, _)| *timestamp);
    let (receipt, receipt_error) = match read_managed_activation_receipt() {
        Ok(receipt) => (receipt, None),
        Err(error) => (
            None,
            Some(format!("managed_activation_receipt_read_failed: {error}")),
        ),
    };
    let detection_error = detection_error.or(receipt_error);
    let discovered_fingerprint = if activation_fingerprint.is_none() {
        read_consistency_live_config()
            .ok()
            .flatten()
            .and_then(|live| managed_activation_fingerprint(&live).ok())
    } else {
        None
    };
    let activation_fingerprint = activation_fingerprint.or(discovered_fingerprint.as_deref());

    runtime_activation_from_managed_receipt_evidence(
        newest_app_server.as_ref().map(|(timestamp, _)| *timestamp),
        receipt.as_ref().map(|receipt| receipt.written_at_ms),
        receipt
            .as_ref()
            .map(|receipt| receipt.managed_fingerprint.as_str()),
        activation_fingerprint,
        newest_app_server.map(|(_, text)| text),
        receipt.as_ref().map(|receipt| receipt.written_at.clone()),
        detection_error,
    )
}

fn should_emit_report(_report: &CodexConfigConsistencyReport) -> bool {
    // Startup completion is itself meaningful: a renderer may have queried while
    // recovery was pending. Always publish the settled snapshot so a healthy
    // result can clear any stale attention state without waiting for polling.
    true
}

pub(crate) fn repair_current_profile_provider_before_inspection(
    state: &AppState,
) -> Result<(), AppError> {
    let Some(provider_id) =
        crate::settings::get_effective_current_provider(&state.db, &AppType::Codex)?
    else {
        return Ok(());
    };
    crate::services::provider::ProviderService::sync_active_profile_provider_snapshot(
        state,
        &AppType::Codex,
        &provider_id,
    )
}

/// Run the one-shot live-config reconciliation after startup writers and proxy
/// recovery have settled. Emitting an event is deliberately best-effort for
/// startup: a UI listener can query the same report as a race-free fallback.
pub(crate) async fn reconcile_after_startup(app: &tauri::AppHandle) -> Result<(), AppError> {
    let state = app.state::<AppState>();
    if repair_current_profile_provider_before_inspection(&state).is_err() {
        log::warn!(
            "Codex 当前 Provider 已恢复，但活跃项目快照仍无法同步，error_kind=profile_provider_snapshot_sync_failed"
        );
    }
    state.finish_codex_startup_reconciliation();
    let report = suppress_acknowledged_report(&state, inspect(&state)?, false)?;
    if should_emit_report(&report) {
        app.emit("codex-config-consistency", &report)
            .map_err(|error| {
                AppError::Message(format!("Codex config consistency event failed: {error}"))
            })?;
    }
    Ok(())
}

pub fn inspect(state: &AppState) -> Result<CodexConfigConsistencyReport, AppError> {
    Ok(inspect_with_preparation(state, &mut None)?.into_report())
}

fn inspect_with_preparation(
    state: &AppState,
    prepared: &mut Option<PreparedCodexProviderConfig>,
) -> Result<CodexConfigConsistencySnapshot, AppError> {
    if state.codex_startup_reconciliation_pending() {
        return Ok(config_snapshot(
            CodexConfigConsistencyState::NotApplicable,
            None,
            None,
            None,
            Vec::new(),
            Some("startup_reconciliation_pending"),
        ));
    }

    let provider_id = crate::settings::get_effective_current_provider(&state.db, &AppType::Codex)?;
    let Some(provider_id) = provider_id else {
        return Ok(config_snapshot(
            CodexConfigConsistencyState::NotApplicable,
            None,
            None,
            None,
            Vec::new(),
            Some("no_current_provider"),
        ));
    };

    let live_takeover_active = state
        .proxy_service
        .detect_takeover_in_live_config_for_app(&AppType::Codex);
    let takeover_expected =
        futures::executor::block_on(state.db.get_proxy_config_for_app(AppType::Codex.as_str()))
            .map(|config| config.enabled)
            .unwrap_or(false);
    if live_takeover_active {
        return Ok(config_snapshot(
            CodexConfigConsistencyState::NotApplicable,
            Some(provider_id),
            None,
            None,
            Vec::new(),
            Some("proxy_takeover_active"),
        ));
    }

    if takeover_expected {
        let live_path = codex_config::get_codex_config_path();
        let actual_text = match fs::read_to_string(&live_path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(config_snapshot(
                    CodexConfigConsistencyState::Unavailable,
                    Some(provider_id),
                    None,
                    None,
                    Vec::new(),
                    Some("live_config_missing"),
                ));
            }
            Err(error) => return Err(AppError::io(&live_path, error)),
        };
        let actual_fingerprint = managed_activation_fingerprint(&actual_text)?;
        return Ok(config_snapshot(
            CodexConfigConsistencyState::ExternalDrift,
            Some(provider_id),
            None,
            Some(actual_fingerprint.clone()),
            Vec::new(),
            Some("takeover_projection_drift"),
        )
        .with_activation_fingerprint(actual_fingerprint));
    }

    let provider = state
        .db
        .get_provider_by_id(&provider_id, AppType::Codex.as_str())?
        .ok_or_else(|| AppError::Config("Codex current provider is missing".to_string()))?;
    let actual_text = read_consistency_live_config()?;
    let projection = match prepare_codex_live_config_for_provider(
        &state.db,
        &provider,
        actual_text.as_deref().unwrap_or(""),
    ) {
        Ok(projection) => projection,
        Err(error) => {
            if actual_text
                .as_deref()
                .is_some_and(|text| text.parse::<toml::Value>().is_err())
            {
                return Ok(config_snapshot(
                    CodexConfigConsistencyState::Unavailable,
                    Some(provider_id),
                    None,
                    None,
                    Vec::new(),
                    Some("invalid_toml"),
                ));
            }
            log::warn!("Codex config consistency expected config build failed: {error}");
            return Ok(config_snapshot(
                CodexConfigConsistencyState::Unavailable,
                Some(provider_id),
                None,
                None,
                Vec::new(),
                Some("expected_config_unavailable"),
            ));
        }
    };
    let result = inspect_direct_config(provider_id, projection.config(), actual_text.as_deref())?;
    *prepared = Some(projection);
    Ok(result)
}

fn read_consistency_live_config() -> Result<Option<String>, AppError> {
    let live_path = codex_config::get_codex_config_path();
    match fs::read_to_string(&live_path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io(&live_path, error)),
    }
}

fn inspect_direct_config(
    provider_id: String,
    expected: &codex_config::PreparedCodexConfig,
    actual_text: Option<&str>,
) -> Result<CodexConfigConsistencySnapshot, AppError> {
    let expected_text = &expected.config_text;
    let expected_provider_id = active_model_provider_id_from_text(expected_text)?;
    let owns_official_context = expected.owns_official_context;
    let expected_fingerprint = managed_fingerprint(
        expected_text,
        expected_provider_id.as_deref(),
        owns_official_context,
    )?;

    let Some(actual_text) = actual_text else {
        return Ok(config_snapshot(
            CodexConfigConsistencyState::Unavailable,
            Some(provider_id),
            Some(expected_fingerprint),
            None,
            Vec::new(),
            Some("live_config_missing"),
        ));
    };

    let (actual_fingerprint, catalog_drift) = match direct_config_actual_fingerprint(
        actual_text,
        &expected_fingerprint,
        expected,
        expected_provider_id.as_deref(),
        owns_official_context,
    ) {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            log::warn!("Codex config consistency live TOML parse failed: {error}");
            return Ok(config_snapshot(
                CodexConfigConsistencyState::Unavailable,
                Some(provider_id),
                Some(expected_fingerprint),
                None,
                Vec::new(),
                Some("invalid_toml"),
            ));
        }
    };

    let activation_fingerprint = managed_activation_fingerprint(actual_text)?;
    let (state, changed_keys, reason) = if expected_fingerprint == actual_fingerprint {
        (CodexConfigConsistencyState::Consistent, Vec::new(), None)
    } else {
        let changed_keys = if catalog_drift {
            vec!["model_catalog_json".to_owned()]
        } else {
            changed_managed_key_paths(
                expected_text,
                actual_text,
                expected_provider_id.as_deref(),
                owns_official_context,
            )?
        };
        (
            CodexConfigConsistencyState::ExternalDrift,
            changed_keys,
            Some("live_config_changed"),
        )
    };
    Ok(config_snapshot(
        state,
        Some(provider_id),
        Some(expected_fingerprint),
        Some(actual_fingerprint),
        changed_keys,
        reason,
    )
    .with_activation_fingerprint(activation_fingerprint))
}

fn direct_config_actual_fingerprint(
    actual_text: &str,
    expected_fingerprint: &str,
    expected: &codex_config::PreparedCodexConfig,
    provider_id_hint: Option<&str>,
    owns_official_context: bool,
) -> Result<(String, bool), AppError> {
    let actual_fingerprint =
        managed_fingerprint(actual_text, provider_id_hint, owns_official_context)?;
    // Only compare JSON when the managed TOML names the expected revision.
    if actual_fingerprint == expected_fingerprint
        && !expected.matches_published_catalog(actual_text)
    {
        let evidence = serde_json::json!({
            "managedFingerprint": actual_fingerprint,
            "catalogDrift": true,
        });
        return Ok((fingerprint_json(&evidence)?, true));
    }
    Ok((actual_fingerprint, false))
}

fn stale_report_error() -> AppError {
    AppError::InvalidInput("codex_config_consistency_stale_fingerprint".to_string())
}

async fn resolve_for_command(
    state: &AppState,
    observed_report: &CodexConfigConsistencyReport,
    action: CodexConfigConsistencyAction,
) -> Result<CodexConfigConsistencyReport, AppError> {
    if action != CodexConfigConsistencyAction::ApplyCcsm {
        let _guard = state
            .proxy_service
            .lock_switch_for_app(AppType::Codex.as_str())
            .await;
        let current = inspect(state)?;
        if !current.matches_config_evidence(observed_report) {
            return Err(stale_report_error());
        }
        if action == CodexConfigConsistencyAction::KeepCodex
            && current.reason.as_deref() == Some("takeover_projection_drift")
        {
            return Err(AppError::InvalidInput(
                "cannot_keep_codex_changes_while_takeover_enabled".to_string(),
            ));
        }
        write_acknowledgement(state, &current, action)?;
        return Ok(current);
    }

    let observed_live_fingerprint = observed_report
        .actual_fingerprint
        .as_deref()
        .filter(|_| observed_report.state == CodexConfigConsistencyState::ExternalDrift)
        .ok_or_else(stale_report_error)?;
    let mut prewarmed = false;
    loop {
        let guard = state
            .proxy_service
            .lock_switch_for_app(AppType::Codex.as_str())
            .await;
        let mut prepared = None;
        let current = inspect_with_preparation(state, &mut prepared)?;
        // Disk repair is scoped to the displayed provider and projection.
        // Runtime evidence can settle independently of a live config change.
        if !current.matches_config_evidence(observed_report) {
            return Err(stale_report_error());
        }
        if current.reason.as_deref() != Some("takeover_projection_drift") {
            let provider_id = current
                .provider_id
                .ok_or_else(|| AppError::Config("Codex current provider is missing".to_string()))?;
            let prepared = prepared.ok_or_else(|| {
                AppError::Config("Codex expected config is unavailable".to_string())
            })?;
            let applied = apply_direct_projection(
                provider_id,
                &prepared,
                Some(observed_live_fingerprint),
                "drift",
            )?;
            clear_acknowledgement(state)?;
            drop(guard);
            return Ok(applied.into_report());
        }

        if prewarmed {
            state
                .proxy_service
                .set_takeover_for_app_after_switch_lock(AppType::Codex, true)
                .await
                .map_err(AppError::Message)?;
            let applied = inspect_with_preparation(state, &mut None)?;
            drop(guard);
            return Ok(applied.into_report());
        }

        // Warm the bundled catalog outside the lock, then inspect the live state again.
        drop(guard);
        codex_config::prewarm_codex_projection_processes().await;
        prewarmed = true;
    }
}

/// 在 Codex 完全退出后重新投影 CCSM 管理的配置片段。
///
/// 该入口只更新 CCSM 拥有的键：接管模式复用 `ProxyService` 的正式投影；
/// 普通 Provider 模式使用与一致性修复相同的合并器，保留 Codex 与用户管理的其余键。
/// 调用方必须负责先关闭 Codex，以免 app-server 在写入后再次覆盖 live TOML。
pub(crate) async fn reproject_current_ccsm_config(
    state: &AppState,
) -> Result<CodexConfigConsistencyReport, AppError> {
    let mut prewarmed = false;
    loop {
        let guard = state
            .proxy_service
            .lock_switch_for_app(AppType::Codex.as_str())
            .await;
        let provider_id =
            crate::settings::get_effective_current_provider(&state.db, &AppType::Codex)?
                .ok_or_else(|| AppError::Config("Codex current provider is missing".to_string()))?;
        let takeover_expected = state
            .db
            .get_proxy_config_for_app(AppType::Codex.as_str())
            .await
            .map(|config| config.enabled)
            .unwrap_or(false);

        if !takeover_expected {
            let provider = state
                .db
                .get_provider_by_id(&provider_id, AppType::Codex.as_str())?
                .ok_or_else(|| AppError::Config("Codex current provider is missing".to_string()))?;
            let actual = read_consistency_live_config()?;
            let prepared = prepare_codex_live_config_for_provider(
                &state.db,
                &provider,
                actual.as_deref().unwrap_or(""),
            )?;
            let applied = apply_direct_projection(provider_id, &prepared, None, "runtime-refresh")?;
            drop(guard);
            return Ok(applied.into_report());
        }
        if prewarmed {
            state
                .proxy_service
                .set_takeover_for_app_after_switch_lock(AppType::Codex, true)
                .await
                .map_err(AppError::Message)?;
            let applied = inspect_with_preparation(state, &mut None)?;
            drop(guard);
            return Ok(applied.into_report());
        }

        drop(guard);
        codex_config::prewarm_codex_projection_processes().await;
        prewarmed = true;
    }
}

fn apply_direct_projection(
    provider_id: String,
    prepared: &PreparedCodexProviderConfig,
    expected_live_fingerprint: Option<&str>,
    backup_kind: &str,
) -> Result<CodexConfigConsistencySnapshot, AppError> {
    let candidate = prepared.config();
    let owns_official_context = candidate.owns_official_context;
    let provider_id_hint = active_model_provider_id_from_text(&candidate.config_text)?;
    let expected_fingerprint = managed_fingerprint(
        &candidate.config_text,
        provider_id_hint.as_deref(),
        owns_official_context,
    )?;
    let backup_path = codex_config::get_codex_config_path().with_file_name(format!(
        "config.toml.ccsm-{backup_kind}-{}.bak",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.fZ")
    ));
    let replanned = std::cell::RefCell::new(None);
    codex_config::reconcile_codex_live_config_with_publication(
        |before| {
            if let Some(expected) = expected_live_fingerprint {
                let (observed, _) = direct_config_actual_fingerprint(
                    before,
                    &expected_fingerprint,
                    candidate,
                    provider_id_hint.as_deref(),
                    owns_official_context,
                )?;
                if observed != expected {
                    return Err(stale_report_error());
                }
            }
            let updated = prepared.replan_if_live_changed(before)?;
            let latest_candidate = updated.as_ref().unwrap_or(candidate);
            let merged = merge_ccsm_owned_projection(
                before,
                &latest_candidate.config_text,
                latest_candidate.owns_official_context,
            )?;
            replanned.replace(updated);
            Ok(merged)
        },
        |before, commit| {
            fs::write(&backup_path, before.as_bytes())
                .map_err(|error| AppError::io(&backup_path, error))?;
            prepared.publish_and_commit(replanned.borrow().as_ref(), commit)
        },
    )?;
    let replanned = replanned.into_inner();
    let candidate = replanned.as_ref().unwrap_or(candidate);
    let actual = read_consistency_live_config()?;
    inspect_direct_config(provider_id, candidate, actual.as_deref())
}

#[tauri::command]
pub async fn inspect_codex_config_consistency(
    app: tauri::AppHandle,
    include_acknowledged: Option<bool>,
) -> Result<CodexConfigConsistencyReport, String> {
    crate::commands::run_app_state_blocking(&app, move |state| {
        suppress_acknowledged_report(
            state,
            inspect(state).map_err(String::from)?,
            include_acknowledged.unwrap_or(false),
        )
        .map_err(String::from)
    })
    .await
}

#[tauri::command]
pub async fn resolve_codex_config_consistency(
    state: State<'_, AppState>,
    observed_report: CodexConfigConsistencyReport,
    action: CodexConfigConsistencyAction,
) -> Result<CodexConfigConsistencyReport, String> {
    resolve_for_command(&state, &observed_report, action)
        .await
        .map_err(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::provider::Provider;
    use serde_json::json;
    use serial_test::serial;

    #[test]
    fn consistency_poll_is_dispatched_as_an_async_ipc() {
        fn assert_future<T>(_: impl std::future::Future<Output = Result<T, String>>) {}

        let _: fn(tauri::AppHandle) = |app| {
            assert_future(inspect_codex_config_consistency(app, Some(false)));
        };
    }

    struct TestHomeGuard {
        _dir: tempfile::TempDir,
        original: Option<String>,
    }

    impl TestHomeGuard {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp home");
            let original = std::env::var("CC_SWITCH_TEST_HOME").ok();
            std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());
            Self {
                _dir: dir,
                original,
            }
        }
    }

    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            match &self.original {
                Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
                None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    fn seed_provider() -> (crate::store::AppState, String) {
        let db = std::sync::Arc::new(Database::memory().expect("memory db"));
        let provider = Provider::with_id(
            "consistency-provider".to_string(),
            "Consistency Provider".to_string(),
            json!({
                "auth": {},
                "config": "model = \"gpt-5.5\"\nmodel_provider = \"ccsm-provider\"\nmodel_reasoning_effort = \"medium\"\n\n[model_providers.ccsm-provider]\nname = \"CCSM Provider\"\nbase_url = \"https://example.test/v1\"\nwire_api = \"responses\"\n",
                "modelCatalog": {"models": [{"model": "gpt-5.5"}]}
            }),
            None,
        );
        db.save_provider(AppType::Codex.as_str(), &provider)
            .expect("save provider");
        db.set_current_provider(AppType::Codex.as_str(), &provider.id)
            .expect("set current provider");
        crate::settings::set_current_provider(&AppType::Codex, Some(&provider.id))
            .expect("set local current provider");
        (crate::store::AppState::new(db), provider.id)
    }

    fn inspect_with_app_server_start(
        state: &AppState,
        start_offset_ms: i64,
    ) -> CodexConfigConsistencyReport {
        let receipt = read_managed_activation_receipt()
            .expect("read managed activation receipt")
            .expect("managed activation receipt exists");
        inspect_with_preparation(state, &mut None)
            .expect("inspect config snapshot")
            .into_report_with_activation(|fingerprint| {
                runtime_activation_from_managed_receipt_evidence(
                    Some(receipt.written_at_ms + start_offset_ms),
                    Some(receipt.written_at_ms),
                    Some(&receipt.managed_fingerprint),
                    fingerprint,
                    None,
                    None,
                    None,
                )
            })
    }

    #[test]
    fn semantic_fingerprint_ignores_comments_whitespace_and_key_order() {
        let first = "# user note\nmodel = \"gpt-5.5\"\nmodel_reasoning_effort = \"medium\"\n";
        let second = "model_reasoning_effort = \"medium\"\nmodel = \"gpt-5.5\" # inline note\n";

        assert_eq!(
            fingerprint_toml(first).expect("first fingerprint"),
            fingerprint_toml(second).expect("second fingerprint")
        );
        assert!(changed_key_paths(first, second)
            .expect("semantic diff")
            .is_empty());
    }

    #[test]
    fn semantic_diff_reports_changed_paths_without_values() {
        let before = "model = \"gpt-5.5\"\n[features]\nweb_search = true\n";
        let after = "model = \"gpt-5.5\"\n[features]\nweb_search = false\n";

        let changed = changed_key_paths(before, after).expect("semantic diff");

        assert_eq!(changed, vec!["features.web_search"]);
        let serialized = serde_json::to_string(&changed).expect("serialize paths");
        assert!(!serialized.contains("true"));
        assert!(!serialized.contains("false"));
    }

    #[test]
    fn runtime_activation_requires_restart_when_app_server_predates_managed_config() {
        let activation = runtime_activation_from_managed_receipt_evidence(
            Some(1_788_186_514_000),
            Some(1_788_189_533_000),
            Some("managed-fingerprint"),
            Some("managed-fingerprint"),
            Some("2026-08-31T21:48:34+08:00".to_string()),
            Some("2026-08-31T22:38:53+08:00".to_string()),
            None,
        );

        assert_eq!(
            activation.state,
            CodexConfigRuntimeActivationState::RestartRequired
        );
        assert_eq!(
            activation.reason.as_deref(),
            Some("app_server_started_before_managed_config")
        );
    }

    #[test]
    fn runtime_activation_is_current_after_app_server_restart() {
        let activation = runtime_activation_from_managed_receipt_evidence(
            Some(1_788_190_000_000),
            Some(1_788_189_533_000),
            Some("managed-fingerprint"),
            Some("managed-fingerprint"),
            Some("2026-08-31T22:46:40+08:00".to_string()),
            Some("2026-08-31T22:38:53+08:00".to_string()),
            None,
        );

        assert_eq!(activation.state, CodexConfigRuntimeActivationState::Current);
        assert!(activation.reason.is_none());
    }

    #[test]
    fn codex_owned_rewrite_after_startup_does_not_invalidate_managed_activation_receipt() {
        let activation = runtime_activation_from_managed_receipt_evidence(
            Some(1_788_190_000_000),
            Some(1_788_189_533_000),
            Some("managed-fingerprint"),
            Some("managed-fingerprint"),
            Some("2026-08-31T22:46:40+08:00".to_string()),
            Some("2026-08-31T22:38:53+08:00".to_string()),
            None,
        );

        assert_eq!(activation.state, CodexConfigRuntimeActivationState::Current);
        assert!(activation.reason.is_none());
    }

    #[test]
    fn managed_write_after_app_server_start_still_requires_refresh() {
        let activation = runtime_activation_from_managed_receipt_evidence(
            Some(1_788_186_514_000),
            Some(1_788_189_533_000),
            Some("managed-fingerprint"),
            Some("managed-fingerprint"),
            Some("2026-08-31T21:48:34+08:00".to_string()),
            Some("2026-08-31T22:38:53+08:00".to_string()),
            None,
        );

        assert_eq!(
            activation.state,
            CodexConfigRuntimeActivationState::RestartRequired
        );
        assert_eq!(
            activation.reason.as_deref(),
            Some("app_server_started_before_managed_config")
        );
    }

    #[test]
    #[serial]
    fn activation_receipt_changes_only_when_ccsm_owned_projection_changes() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload isolated settings");
        let first = r#"
model = "qwen3.8"
model_provider = "router"
[model_providers.router]
base_url = "http://127.0.0.1:15721/v1"
wire_api = "responses"
"#;
        codex_config::write_codex_live_config_atomic(Some(first))
            .expect("write initial managed projection");
        let initial = read_managed_activation_receipt()
            .expect("read initial receipt")
            .expect("initial receipt exists");

        let codex_owned_change =
            format!("developer_instructions = \"written by Codex Desktop\"\n{first}");
        codex_config::write_codex_live_config_atomic(Some(&codex_owned_change))
            .expect("write Codex-owned change");
        let after_codex_change = read_managed_activation_receipt()
            .expect("read receipt after Codex-owned change")
            .expect("receipt remains");
        assert_eq!(after_codex_change, initial);

        let managed_change = codex_owned_change.replace("qwen3.8", "deepseek-v4-flash");
        codex_config::write_codex_live_config_atomic(Some(&managed_change))
            .expect("write changed managed projection");
        let after_managed_change = read_managed_activation_receipt()
            .expect("read changed receipt")
            .expect("changed receipt exists");
        assert_ne!(
            after_managed_change.managed_fingerprint,
            initial.managed_fingerprint
        );
    }

    #[test]
    #[serial]
    fn inspect_reports_only_ccsm_owned_route_drift() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let expected = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build expected live config");
        let mut live = expected
            .parse::<toml_edit::DocumentMut>()
            .expect("parse expected config");
        live["model_providers"]["ccsm-provider"]["wire_api"] = toml_edit::value("chat");
        live["agents"]["max_threads"] = toml_edit::value(16);
        live["desktop"]["composerPlainTextMode"] = toml_edit::value(true);
        live["projects"][r"c:\users\sunda\documents\new-project"]["trust_level"] =
            toml_edit::value("trusted");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write drifted live config");

        let result = inspect(&state).expect("inspect config consistency");

        assert_eq!(result.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(result.provider_id.as_deref(), Some("consistency-provider"));
        assert_eq!(
            result.changed_keys,
            vec!["model_providers.ccsm-provider.wire_api"]
        );
    }

    #[test]
    #[serial]
    fn inspect_ignores_codex_desktop_runtime_and_user_owned_changes() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        crate::services::provider::write_live_with_common_config(
            &state.db,
            &AppType::Codex,
            &provider,
        )
        .expect("activate provider and publish catalog");
        let mut live = codex_config::read_codex_config_text()
            .expect("read activated config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse activated config");
        live["developer_instructions"] = toml_edit::value("updated by the user");
        live["agents"]["max_threads"] = toml_edit::value(16);
        live["desktop"]["composerPlainTextMode"] = toml_edit::value(true);
        live["mcp_servers"]["node_repl"]["command"] =
            toml_edit::value(r"C:\Program Files\Codex\node_repl.exe");
        live["mcp_servers"]["cua_repl"]["command"] =
            toml_edit::value(r"C:\Program Files\Codex\cua_repl.exe");
        live["mcp_servers"]["node_repl"]["env"]["BROWSER_USE_CODEX_APP_VERSION"] =
            toml_edit::value("26.825.6671.0");
        live["mcp_servers"]["node_repl"]["env"]["BROWSER_USE_TINYSKY_ENABLED"] =
            toml_edit::value("true");
        live["mcp_servers"]["node_repl"]["env"]["CODEX_CLI_PATH"] =
            toml_edit::value(r"C:\Program Files\Codex\codex.exe");
        live["mcp_servers"]["node_repl"]["env"]["NODE_REPL_NODE_MODULE_DIRS"] =
            toml_edit::value(r"C:\Program Files\Codex\node_modules");
        live["mcp_servers"]["node_repl"]["env"]["NODE_REPL_NODE_PATH"] =
            toml_edit::value(r"C:\Program Files\Codex\node.exe");
        live["mcp_servers"]["node_repl"]["env"]["NODE_REPL_TRUSTED_CODE_PATHS"] =
            toml_edit::value(r"C:\Program Files\Codex");
        live["mcp_servers"]["node_repl"]["env"]["NODE_REPL_TRUSTED_SERVICES"] =
            toml_edit::value("codex-app");
        live["mcp_servers"]["node_repl"]["env"]["SKY_CUA_NATIVE_PIPE_DIRECTORY"] =
            toml_edit::value(r"C:\Users\sunda\AppData\Local\Temp\codex-cua");
        live["mcp_servers"]["cua_repl"]["enabled"] = toml_edit::value(true);
        live["plugins"]["codex-app-tools@openai-bundled"]["enabled"] = toml_edit::value(true);
        for project in [
            r"c:\users\sunda\appdata\local\temp\ccsm-qwen-coalesce-canary-20260817-1355",
            r"c:\users\sunda\documents\chatgpt\acps比赛",
            r"c:\users\sunda\documents\codex\2026-08-24\w",
            r"c:\users\sunda\documents\llm-api-protocol-bridge",
            r"c:\users\sunda\documents\wit和codex与acps adapter",
        ] {
            live["projects"][project]["trust_level"] = toml_edit::value("trusted");
        }
        live["wire_api"] = toml_edit::value("responses");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write Codex-owned changes");

        let result = inspect(&state).expect("inspect config consistency");

        assert_eq!(result.state, CodexConfigConsistencyState::Consistent);
        assert!(result.changed_keys.is_empty());
    }

    #[test]
    #[serial]
    fn inspect_reports_when_qwen_is_left_on_the_chatgpt_account_provider() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let expected = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build expected live config");
        let mut live = expected
            .parse::<toml_edit::DocumentMut>()
            .expect("parse expected config");
        live["model_provider"] = toml_edit::value("openai");
        live["agents"]["max_threads"] = toml_edit::value(16);
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write provider drift");

        let result = inspect(&state).expect("inspect config consistency");

        assert_eq!(result.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(result.changed_keys, vec!["model_provider"]);
    }

    #[tokio::test]
    #[serial]
    async fn inspect_treats_missing_live_router_as_takeover_projection_drift() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let direct_config = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build direct provider config");
        codex_config::write_codex_live_config_atomic(Some(&direct_config))
            .expect("write non-router live config");
        let mut proxy_config =
            futures::executor::block_on(state.db.get_proxy_config_for_app(AppType::Codex.as_str()))
                .expect("read proxy config");
        proxy_config.enabled = true;
        futures::executor::block_on(state.db.update_proxy_config_for_app(proxy_config))
            .expect("mark takeover enabled");

        let result = inspect(&state).expect("inspect takeover projection");

        assert_eq!(result.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(result.reason.as_deref(), Some("takeover_projection_drift"));
        assert!(
            result.changed_keys.is_empty(),
            "an aggregate takeover projection failure is not a semantic field diff"
        );
        let error = resolve_for_command(&state, &result, CodexConfigConsistencyAction::KeepCodex)
            .await
            .expect_err("takeover drift cannot be accepted as an external edit");
        assert!(error
            .to_string()
            .contains("cannot_keep_codex_changes_while_takeover_enabled"));
    }

    #[test]
    #[serial]
    fn inspect_defers_takeover_drift_until_startup_reconciliation_finishes() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let direct_config = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build direct provider config");
        codex_config::write_codex_live_config_atomic(Some(&direct_config))
            .expect("write non-router live config");
        let mut proxy_config =
            futures::executor::block_on(state.db.get_proxy_config_for_app(AppType::Codex.as_str()))
                .expect("read proxy config");
        proxy_config.enabled = true;
        futures::executor::block_on(state.db.update_proxy_config_for_app(proxy_config))
            .expect("mark takeover enabled");

        state.begin_codex_startup_reconciliation();
        let pending = inspect(&state).expect("inspect during startup reconciliation");

        assert_eq!(pending.state, CodexConfigConsistencyState::NotApplicable);
        assert_eq!(
            pending.reason.as_deref(),
            Some("startup_reconciliation_pending")
        );
        assert!(pending.changed_keys.is_empty());

        state.finish_codex_startup_reconciliation();
        let completed = inspect(&state).expect("inspect after startup reconciliation");
        assert_eq!(completed.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(
            completed.reason.as_deref(),
            Some("takeover_projection_drift")
        );
    }

    #[test]
    #[serial]
    fn startup_inspection_repairs_a_legacy_stale_profile_provider() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        state
            .db
            .save_provider(
                AppType::Codex.as_str(),
                &Provider::with_id(
                    "old-provider".to_string(),
                    "Old provider".to_string(),
                    json!({}),
                    None,
                ),
            )
            .expect("save old provider");
        state
            .db
            .save_profile(&crate::database::Profile {
                id: "workspace".to_string(),
                name: "Workspace".to_string(),
                payload: json!({
                    "providers": {"codex": "old-provider"},
                    "mcp": {"codex": ["matrix"]}
                })
                .to_string(),
                sort_order: None,
                created_at: Some(1),
                updated_at: Some(1),
            })
            .expect("save stale profile");
        state
            .db
            .set_current_profile_id("codex", Some("workspace"))
            .expect("activate stale profile");

        repair_current_profile_provider_before_inspection(&state)
            .expect("repair startup provider ownership");

        let profile = state
            .db
            .get_profile("workspace")
            .expect("read profile")
            .expect("profile exists");
        let payload: serde_json::Value =
            serde_json::from_str(&profile.payload).expect("parse payload");
        assert_eq!(payload["providers"]["codex"], "consistency-provider");
        assert_eq!(payload["mcp"]["codex"][0], "matrix");
    }

    #[test]
    #[serial]
    fn inspect_reports_a_changed_ccsm_model_catalog_pointer() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id("consistency-provider", AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let expected = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build expected live config");
        let mut live = expected
            .parse::<toml_edit::DocumentMut>()
            .expect("parse expected config");
        live["model_catalog_json"] = toml_edit::value(r"C:\other\catalog.json");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write changed catalog pointer");
        let agents_dir = codex_config::get_codex_agents_dir();
        fs::create_dir_all(&agents_dir).expect("create agents directory");
        let artifacts = [
            (
                codex_config::get_codex_model_catalog_path(),
                r#"{"models":[{"slug":"existing-model"}]}"#,
            ),
            (
                codex_config::get_codex_models_cache_path(),
                r#"{"models":[{"slug":"official-model"}]}"#,
            ),
            (
                codex_config::get_codex_config_dir().join("models_cache.cc-switch-backup.json"),
                r#"{"models":[{"slug":"backup-model"}]}"#,
            ),
            (
                agents_dir.join("old-managed-role.toml"),
                "# Managed by CCSwitchMulti. Do not edit this file by hand.\nname = \"old-managed-role\"\nmodel = \"old-model\"\nmodel_provider = \"codex_model_router\"\n",
            ),
        ];
        for (path, contents) in &artifacts {
            fs::write(path, contents).expect("seed projection artifact");
        }
        let publications = codex_config::codex_catalog_publication_count();

        let result = inspect(&state).expect("inspect config consistency");

        assert_eq!(result.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(result.changed_keys, vec!["model_catalog_json"]);
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications
        );
        for (path, contents) in artifacts {
            assert_eq!(
                fs::read_to_string(&path).expect("read projection artifact"),
                contents
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_restores_a_missing_catalog_revision_at_the_same_path() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, provider_id) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let expected = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build expected live config");
        let revision = codex_config::codex_model_catalog_revision_from_config(&expected)
            .expect("prepared catalog revision");
        let mut live = expected
            .parse::<toml_edit::DocumentMut>()
            .expect("parse expected config");
        live["model_catalog_json"]
            .as_value_mut()
            .expect("catalog pointer")
            .decor_mut()
            .set_suffix(" # user comment");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write config with a missing revision");

        let before = inspect(&state).expect("inspect unbound catalog");
        assert_eq!(before.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(before.changed_keys, vec!["model_catalog_json"]);
        let applied = resolve_for_command(&state, &before, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect("repair unbound catalog");

        assert_eq!(applied.state, CodexConfigConsistencyState::Consistent);
        let committed = codex_config::read_codex_config_text().expect("read repaired config");
        assert_eq!(
            codex_config::codex_model_catalog_revision_from_config(&committed).as_deref(),
            Some(revision.as_str())
        );
        let catalog = codex_config::read_codex_model_catalog_snapshot(&committed)
            .expect("validate repaired catalog binding")
            .expect("published catalog");
        assert_eq!(catalog["models"][0]["slug"].as_str(), Some("gpt-5.5"));
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_restores_catalog_rows_with_unchanged_toml_and_revision() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, provider_id) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        crate::services::provider::write_live_with_common_config(
            &state.db,
            &AppType::Codex,
            &provider,
        )
        .expect("activate provider and publish catalog");
        let live = codex_config::read_codex_config_text().expect("read activated config");
        let original = codex_config::read_codex_model_catalog_snapshot(&live)
            .expect("validate catalog binding")
            .expect("published catalog");
        assert_eq!(original["models"][0]["slug"].as_str(), Some("gpt-5.5"));
        let mut altered = original.clone();
        altered["models"] = json!([]);
        let catalog_path = codex_config::get_codex_model_catalog_path();
        fs::write(&catalog_path, altered.to_string()).expect("replace catalog rows only");

        let report = inspect_with_app_server_start(&state, 1);
        assert_eq!(report.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(report.changed_keys, vec!["model_catalog_json"]);
        assert_eq!(
            report.runtime_activation.state,
            CodexConfigRuntimeActivationState::Current,
            "catalog-content drift must not replace the live TOML activation fingerprint"
        );
        fs::write(&catalog_path, original.to_string()).expect("restore catalog externally");
        let stale = resolve_for_command(&state, &report, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect_err("recheck must reject already resolved drift");
        assert!(stale.to_string().contains("stale_fingerprint"));

        fs::write(&catalog_path, altered.to_string()).expect("recreate catalog drift");
        let applied = resolve_for_command(&state, &report, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect("repair catalog rows");
        assert_eq!(applied.state, CodexConfigConsistencyState::Consistent);
        let repaired = codex_config::read_codex_model_catalog_snapshot(&live)
            .expect("validate repaired catalog against original TOML")
            .expect("published repaired catalog");
        assert_eq!(repaired, original);
    }

    #[tokio::test]
    #[serial]
    async fn direct_repair_removes_global_context_overrides_for_official_catalog() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, provider_id) = seed_provider();
        let mut provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        provider.category = Some("official".to_owned());
        provider.settings_config["config"] = json!("model = \"unpinned-context-test\"\n");
        provider.settings_config["modelCatalog"]["models"][0]["model"] =
            json!("unpinned-context-test");
        state
            .db
            .save_provider(AppType::Codex.as_str(), &provider)
            .expect("save official catalog provider");
        crate::services::provider::write_live_with_common_config(
            &state.db,
            &AppType::Codex,
            &provider,
        )
        .expect("activate official catalog provider");
        let live = codex_config::read_codex_config_text().expect("read activated config");
        let original = codex_config::read_codex_model_catalog_snapshot(&live)
            .expect("validate official catalog binding")
            .expect("published official catalog");
        assert_eq!(original["models"][0]["context_window"], 128_000);
        let mut drifted = live
            .parse::<toml_edit::DocumentMut>()
            .expect("parse activated config");
        drifted["model_context_window"] = toml_edit::value(8192);
        drifted["model_auto_compact_token_limit"] = toml_edit::value(4096);
        codex_config::write_codex_live_config_atomic(Some(&drifted.to_string()))
            .expect("write stale global overrides");

        let report = inspect_with_app_server_start(&state, -1);
        assert_eq!(report.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(
            report.changed_keys,
            vec!["model_auto_compact_token_limit", "model_context_window"]
        );
        assert_eq!(
            report.runtime_activation.state,
            CodexConfigRuntimeActivationState::RestartRequired,
            "drift comparison includes stale official context keys outside the activation receipt"
        );
        let applied = resolve_for_command(&state, &report, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect("remove official global overrides");
        assert_eq!(applied.state, CodexConfigConsistencyState::Consistent);
        let committed = codex_config::read_codex_config_text().expect("read repaired config");
        let repaired = committed
            .parse::<toml_edit::DocumentMut>()
            .expect("parse repaired config");
        for key in CODEX_GLOBAL_CONTEXT_KEYS {
            assert!(repaired.get(key).is_none());
        }
        let catalog = codex_config::read_codex_model_catalog_snapshot(&committed)
            .expect("validate repaired official catalog binding")
            .expect("published repaired catalog");
        assert_eq!(
            catalog, original,
            "stale globals must never enter the catalog"
        );
    }

    #[test]
    #[serial]
    fn inspect_marks_invalid_live_toml_unavailable() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, _) = seed_provider();
        codex_config::write_codex_live_config_atomic(Some("model = [\n"))
            .expect_err("invalid TOML must not be written by the atomic writer");
        let path = codex_config::get_codex_config_path();
        std::fs::create_dir_all(path.parent().expect("config parent")).expect("create parent");
        std::fs::write(&path, "model = [\n").expect("seed invalid external TOML");

        let result = inspect(&state).expect("inspect invalid config");

        assert_eq!(result.state, CodexConfigConsistencyState::Unavailable);
        assert_eq!(result.reason.as_deref(), Some("invalid_toml"));
        assert!(result.actual_fingerprint.is_none());
    }

    #[tokio::test]
    #[serial]
    async fn direct_repair_preserves_migrated_provider_catalog_and_bearer() {
        let _home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, provider_id) = seed_provider();
        let mut provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        provider.settings_config["config"] = json!(
            "model = \"gpt-5.5\"\nmodel_provider = \"openai\"\n\n[model_providers.openai]\nname = \"Custom\"\nbase_url = \"https://example.test/v1\"\nwire_api = \"responses\"\n"
        );
        provider.settings_config["auth"]["OPENAI_API_KEY"] = json!("<redacted>");
        state
            .db
            .save_provider(AppType::Codex.as_str(), &provider)
            .expect("save legacy reserved provider");
        let native_auth = json!({"auth_mode":"chatgpt","tokens":{"access_token":"<redacted>"}});
        codex_config::write_codex_live_atomic(&native_auth, None).expect("seed native login");
        crate::services::provider::write_live_with_common_config(
            &state.db,
            &AppType::Codex,
            &provider,
        )
        .expect("activate reserved provider");

        let configured = codex_config::read_codex_config_text().expect("read activated config");
        let provider_alias = active_model_provider_id_from_text(&configured)
            .expect("parse configured provider")
            .expect("migrated provider alias");
        assert_ne!(provider_alias, "openai");
        assert_eq!(
            inspect(&state).expect("inspect activated provider").state,
            CodexConfigConsistencyState::Consistent
        );

        let mut drifted = configured
            .parse::<toml_edit::DocumentMut>()
            .expect("parse activated config");
        drifted["model_providers"][provider_alias.as_str()]["base_url"] =
            toml_edit::value("https://foreign.example.test/v1");
        codex_config::write_codex_live_config_atomic(Some(&drifted.to_string()))
            .expect("write endpoint drift");
        let report = inspect(&state).expect("inspect endpoint drift");
        assert_eq!(report.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(
            report.changed_keys,
            vec![format!("model_providers.{provider_alias}.base_url")]
        );

        let applied = resolve_for_command(&state, &report, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect("repair endpoint drift");
        assert_eq!(applied.state, CodexConfigConsistencyState::Consistent);
        let repaired = codex_config::read_codex_config_text().expect("read repaired config");
        assert_eq!(
            codex_config::extract_codex_experimental_bearer_token(&repaired).as_deref(),
            Some("<redacted>")
        );
        let catalog = codex_config::read_codex_model_catalog_snapshot(&repaired)
            .expect("validate repaired catalog binding")
            .expect("published catalog");
        assert_eq!(
            catalog["ccSwitchModelProvider"].as_str(),
            Some(provider_alias.as_str())
        );
        let observed_auth: serde_json::Value =
            crate::config::read_json_file(&codex_config::get_codex_auth_path())
                .expect("read preserved native login");
        assert_eq!(observed_auth, native_auth);
    }

    fn seed_drifted_state() -> (TestHomeGuard, crate::store::AppState, String) {
        let home = TestHomeGuard::new();
        crate::settings::reload_settings().expect("reload settings");
        let (state, provider_id) = seed_provider();
        let provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let expected = build_codex_live_config_for_provider(&state.db, &provider)
            .expect("build expected live config");
        let mut live = expected
            .parse::<toml_edit::DocumentMut>()
            .expect("parse expected config");
        live["model_providers"]["ccsm-provider"]["wire_api"] = toml_edit::value("chat");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write drifted live config");
        (home, state, provider_id)
    }

    #[tokio::test]
    #[serial]
    async fn keep_codex_records_the_full_evidence_acknowledgement() {
        let (_home, state, provider_id) = seed_drifted_state();
        let before = inspect(&state).expect("inspect drift");
        let actual = before
            .actual_fingerprint
            .clone()
            .expect("actual fingerprint");

        let after = resolve_for_command(&state, &before, CodexConfigConsistencyAction::KeepCodex)
            .await
            .expect("keep Codex changes");

        assert_eq!(after.state, CodexConfigConsistencyState::ExternalDrift);
        let acknowledgement = read_acknowledgement(&state)
            .expect("read acknowledgement")
            .expect("acknowledgement exists");
        assert_eq!(
            acknowledgement.action,
            CodexConfigConsistencyAction::KeepCodex
        );
        assert_eq!(
            acknowledgement.actual_fingerprint.as_deref(),
            Some(actual.as_str())
        );
        assert_eq!(
            acknowledgement.provider_id.as_deref(),
            Some(provider_id.as_str())
        );
    }

    #[tokio::test]
    #[serial]
    async fn later_persists_an_acknowledgement_for_the_same_evidence() {
        let (_home, state, _) = seed_drifted_state();
        let before = inspect(&state).expect("inspect drift");
        resolve_for_command(&state, &before, CodexConfigConsistencyAction::Later)
            .await
            .expect("defer Codex changes");

        let acknowledgement = read_acknowledgement(&state)
            .expect("read acknowledgement")
            .expect("acknowledgement exists");
        assert_eq!(acknowledgement.action, CodexConfigConsistencyAction::Later);
        assert_eq!(
            acknowledgement.actual_fingerprint,
            before.actual_fingerprint
        );
        assert_eq!(acknowledgement.provider_id, before.provider_id);
    }

    #[tokio::test]
    #[serial]
    async fn keep_codex_accepts_a_report_whose_runtime_evidence_settled() {
        let (_home, state, _) = seed_drifted_state();
        let current = inspect(&state).expect("inspect drift");
        let mut presented = current.clone();
        presented.runtime_activation = CodexConfigRuntimeActivation {
            state: CodexConfigRuntimeActivationState::Unknown,
            app_server_started_at: None,
            config_modified_at: None,
            reason: Some("old runtime evidence".to_string()),
        };

        let after =
            resolve_for_command(&state, &presented, CodexConfigConsistencyAction::KeepCodex)
                .await
                .expect("keep Codex changes after runtime evidence settles");

        assert_eq!(after.runtime_activation, current.runtime_activation);
        let acknowledgement = read_acknowledgement(&state)
            .expect("read acknowledgement")
            .expect("acknowledgement exists");
        assert_eq!(
            acknowledgement.app_server_started_at,
            current.runtime_activation.app_server_started_at
        );
        assert_eq!(
            acknowledgement.config_modified_at,
            current.runtime_activation.config_modified_at
        );
    }

    #[tokio::test]
    #[serial]
    async fn stale_actions_cannot_resolve_a_changed_saved_projection_with_the_same_live_toml() {
        let (_home, state, provider_id) = seed_drifted_state();
        let before = inspect(&state).expect("inspect original drift");
        let mut provider = state
            .db
            .get_provider_by_id(&provider_id, AppType::Codex.as_str())
            .expect("read provider")
            .expect("provider exists");
        let mut saved_config = provider.settings_config["config"]
            .as_str()
            .expect("saved config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse saved config");
        saved_config["model_providers"]["ccsm-provider"]["base_url"] =
            toml_edit::value("https://updated.example.test/v1");
        provider.settings_config["config"] = json!(saved_config.to_string());
        state
            .db
            .save_provider(AppType::Codex.as_str(), &provider)
            .expect("save changed projection for the same provider");

        let current = inspect(&state).expect("inspect changed projection");
        assert_eq!(current.state, CodexConfigConsistencyState::ExternalDrift);
        assert_eq!(before.actual_fingerprint, current.actual_fingerprint);
        assert_ne!(before.expected_fingerprint, current.expected_fingerprint);
        let live_before = read_consistency_live_config().expect("read live TOML");
        let publications = codex_config::codex_catalog_publication_count();
        for action in [
            CodexConfigConsistencyAction::KeepCodex,
            CodexConfigConsistencyAction::Later,
            CodexConfigConsistencyAction::ApplyCcsm,
        ] {
            let error = resolve_for_command(&state, &before, action)
                .await
                .expect_err("only the displayed projection can be resolved");
            assert_eq!(error.to_string(), stale_report_error().to_string());
        }
        assert!(read_acknowledgement(&state)
            .expect("read acknowledgement")
            .is_none());
        assert_eq!(read_consistency_live_config().unwrap(), live_before);
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications,
        );

        resolve_for_command(&state, &current, CodexConfigConsistencyAction::Later)
            .await
            .expect("deferring the reviewed projection succeeds");
        let acknowledgement = read_acknowledgement(&state)
            .expect("read acknowledgement")
            .expect("reviewed projection was acknowledged");
        assert_eq!(
            acknowledgement.expected_fingerprint,
            current.expected_fingerprint,
        );
    }

    #[tokio::test]
    #[serial]
    async fn acknowledged_evidence_is_hidden_from_automatic_inspection_but_manual_check_can_show_it(
    ) {
        let (_home, state, _) = seed_drifted_state();
        let before = inspect(&state).expect("inspect drift");
        resolve_for_command(&state, &before, CodexConfigConsistencyAction::Later)
            .await
            .expect("defer Codex changes");

        let hidden = suppress_acknowledged_report(&state, inspect(&state).expect("inspect"), false)
            .expect("suppress acknowledged report");
        assert_eq!(hidden.state, CodexConfigConsistencyState::Consistent);
        assert_eq!(hidden.reason.as_deref(), Some("acknowledged"));

        let manual = suppress_acknowledged_report(&state, inspect(&state).expect("inspect"), true)
            .expect("manual report");
        assert_eq!(manual.state, CodexConfigConsistencyState::ExternalDrift);

        let live_path = codex_config::get_codex_config_path();
        let mut live = fs::read_to_string(&live_path)
            .expect("read drifted live config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse drifted config");
        live["model_providers"]["ccsm-provider"]["wire_api"] = toml_edit::value("responses");
        live["model"] = toml_edit::value("changed-model");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write changed evidence");
        let changed =
            suppress_acknowledged_report(&state, inspect(&state).expect("inspect"), false)
                .expect("changed report");
        assert_eq!(changed.state, CodexConfigConsistencyState::ExternalDrift);
        assert_ne!(changed.reason.as_deref(), Some("acknowledged"));
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_uses_compare_and_swap_and_creates_a_drift_backup() {
        let (_home, state, _) = seed_drifted_state();
        let live_path = codex_config::get_codex_config_path();
        let mut live = fs::read_to_string(&live_path)
            .expect("read drifted live config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse drifted live config");
        live["desktop"]["composerPlainTextMode"] = toml_edit::value(true);
        live["mcp_servers"]["node_repl"]["env"]["BROWSER_USE_CODEX_APP_VERSION"] =
            toml_edit::value("26.825.6671.0");
        live["projects"][r"c:\users\sunda\documents\new-project"]["trust_level"] =
            toml_edit::value("trusted");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write unmanaged live fields");
        let before = inspect(&state).expect("inspect drift");

        let publications = codex_config::codex_catalog_publication_count();
        let activation_probes = RUNTIME_ACTIVATION_PROBES.get();
        let after = resolve_for_command(&state, &before, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect("apply CCSM config");

        assert_eq!(after.state, CodexConfigConsistencyState::Consistent);
        assert_eq!(RUNTIME_ACTIVATION_PROBES.get(), activation_probes + 1);
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications + 1
        );
        let applied = fs::read_to_string(&live_path)
            .expect("read applied live config")
            .parse::<toml::Value>()
            .expect("parse applied live config");
        assert_eq!(
            applied
                .get("desktop")
                .and_then(|desktop| desktop.get("composerPlainTextMode"))
                .and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            applied
                .get("mcp_servers")
                .and_then(|servers| servers.get("node_repl"))
                .and_then(|server| server.get("env"))
                .and_then(|env| env.get("BROWSER_USE_CODEX_APP_VERSION"))
                .and_then(toml::Value::as_str),
            Some("26.825.6671.0")
        );
        assert_eq!(
            applied
                .get("projects")
                .and_then(|projects| projects.get(r"c:\users\sunda\documents\new-project"))
                .and_then(|project| project.get("trust_level"))
                .and_then(toml::Value::as_str),
            Some("trusted")
        );
        assert_eq!(
            applied
                .get("model_providers")
                .and_then(|providers| providers.get("ccsm-provider"))
                .and_then(|provider| provider.get("wire_api"))
                .and_then(toml::Value::as_str),
            Some("responses")
        );
        let backups = std::fs::read_dir(codex_config::get_codex_config_dir())
            .expect("read Codex config directory")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("config.toml.ccsm-drift-")
            })
            .count();
        assert_eq!(backups, 1, "apply must create one recoverable drift backup");
    }

    #[tokio::test]
    #[serial]
    async fn runtime_refresh_reprojection_preserves_unmanaged_codex_settings() {
        let (_home, state, _) = seed_drifted_state();
        let live_path = codex_config::get_codex_config_path();
        let mut live = fs::read_to_string(&live_path)
            .expect("read drifted live config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse drifted config");
        live["desktop"]["composerPlainTextMode"] = toml_edit::value(true);
        live["projects"][r"c:\users\sunda\documents\runtime-refresh"]["trust_level"] =
            toml_edit::value("trusted");
        codex_config::write_codex_live_config_atomic(Some(&live.to_string()))
            .expect("write unmanaged settings");

        let report = reproject_current_ccsm_config(&state)
            .await
            .expect("reproject CCSM config");

        assert_eq!(report.state, CodexConfigConsistencyState::Consistent);
        let applied = fs::read_to_string(&live_path)
            .expect("read reprojected config")
            .parse::<toml::Value>()
            .expect("parse reprojected config");
        assert_eq!(
            applied
                .get("desktop")
                .and_then(|desktop| desktop.get("composerPlainTextMode"))
                .and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            applied
                .get("projects")
                .and_then(|projects| { projects.get(r"c:\users\sunda\documents\runtime-refresh") })
                .and_then(|project| project.get("trust_level"))
                .and_then(toml::Value::as_str),
            Some("trusted")
        );
        assert_eq!(
            applied
                .get("model_providers")
                .and_then(|providers| providers.get("ccsm-provider"))
                .and_then(|provider| provider.get("wire_api"))
                .and_then(toml::Value::as_str),
            Some("responses")
        );
    }

    #[tokio::test]
    #[serial]
    async fn runtime_refresh_reprojects_the_provider_selected_by_a_concurrent_switch() {
        let (_home, state, original_id) = seed_drifted_state();
        let app_type = AppType::Codex.as_str();
        let mut next_provider = state
            .db
            .get_provider_by_id(&original_id, app_type)
            .expect("read current provider")
            .expect("current provider exists");
        next_provider.id = "next-consistency-provider".to_string();
        let next_config = next_provider.settings_config["config"]
            .as_str()
            .expect("provider config")
            .replace("https://example.test/v1", "https://next.example.test/v1");
        next_provider.settings_config["config"] = json!(next_config);
        state
            .db
            .save_provider(app_type, &next_provider)
            .expect("save next provider");

        let switch_guard = state.proxy_service.lock_switch_for_app(app_type).await;
        let mut refresh = std::pin::pin!(reproject_current_ccsm_config(&state));
        assert!(futures::poll!(refresh.as_mut()).is_pending());
        state
            .db
            .set_current_provider(app_type, &next_provider.id)
            .expect("switch selected provider");
        crate::settings::set_current_provider(&AppType::Codex, Some(&next_provider.id))
            .expect("switch locally selected provider");
        drop(switch_guard);

        let report = refresh.await.expect("reproject after provider switch");
        assert_eq!(
            report.provider_id.as_deref(),
            Some(next_provider.id.as_str())
        );
        let live = fs::read_to_string(codex_config::get_codex_config_path())
            .expect("read reprojected config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse reprojected config");
        assert_eq!(
            live["model_providers"]["ccsm-provider"]["base_url"].as_str(),
            Some("https://next.example.test/v1")
        );
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_rechecks_the_fingerprint_after_a_concurrent_switch() {
        let (_home, state, _) = seed_drifted_state();
        let before = inspect(&state).expect("inspect drift");
        let switch_guard = state
            .proxy_service
            .lock_switch_for_app(AppType::Codex.as_str())
            .await;
        let mut apply = std::pin::pin!(resolve_for_command(
            &state,
            &before,
            CodexConfigConsistencyAction::ApplyCcsm,
        ));
        let publications = codex_config::codex_catalog_publication_count();
        assert!(futures::poll!(apply.as_mut()).is_pending());
        let live_path = codex_config::get_codex_config_path();
        let mut switched = fs::read_to_string(&live_path)
            .expect("read drifted config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse drifted config");
        switched["model"] = toml_edit::value("switched-model");
        let switched = switched.to_string();
        codex_config::write_codex_live_config_atomic(Some(&switched))
            .expect("write switched provider config");
        drop(switch_guard);

        let error = apply.await.expect_err("the switch invalidated the preview");
        assert!(error
            .to_string()
            .contains("codex_config_consistency_stale_fingerprint"));
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications
        );
        assert_eq!(
            fs::read_to_string(live_path).expect("read live config"),
            switched
        );
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_rejects_a_stale_live_fingerprint_before_writing() {
        let (_home, state, _) = seed_drifted_state();
        let mut before = inspect(&state).expect("inspect drift");
        before.actual_fingerprint = Some("stale-fingerprint".to_owned());
        let publications = codex_config::codex_catalog_publication_count();
        let error = resolve_for_command(&state, &before, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect_err("stale fingerprint must not overwrite Codex changes");

        assert!(error
            .to_string()
            .contains("codex_config_consistency_stale_fingerprint"));
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications
        );
    }

    #[tokio::test]
    #[serial]
    async fn apply_ccsm_rechecks_live_config_before_publishing_catalog() {
        let (_home, state, _) = seed_drifted_state();
        let before = inspect(&state).expect("inspect drift");
        let live_path = codex_config::get_codex_config_path();
        let mut changed = fs::read_to_string(&live_path)
            .expect("read drifted config")
            .parse::<toml_edit::DocumentMut>()
            .expect("parse drifted config");
        changed["model"] = toml_edit::value("external-model");
        let changed = changed.to_string();
        let publications = codex_config::codex_catalog_publication_count();
        codex_config::set_test_codex_reconcile_mutations(vec![changed.as_bytes().to_vec()]);

        let error = resolve_for_command(&state, &before, CodexConfigConsistencyAction::ApplyCcsm)
            .await
            .expect_err("concurrent live edit must invalidate the preview");

        assert!(error
            .to_string()
            .contains("codex_config_consistency_stale_fingerprint"));
        assert_eq!(
            codex_config::codex_catalog_publication_count(),
            publications
        );
        assert_eq!(
            fs::read_to_string(live_path).expect("read live config"),
            changed
        );
        assert!(!fs::read_dir(codex_config::get_codex_config_dir())
            .expect("read Codex config directory")
            .flatten()
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("config.toml.ccsm-drift-")));
    }

    #[test]
    fn startup_reconciliation_always_emits_the_settled_report() {
        let runtime_only = CodexConfigConsistencyReport {
            state: CodexConfigConsistencyState::Consistent,
            provider_id: Some("router".to_string()),
            expected_fingerprint: Some("same".to_string()),
            actual_fingerprint: Some("same".to_string()),
            changed_keys: Vec::new(),
            reason: None,
            runtime_activation: CodexConfigRuntimeActivation {
                state: CodexConfigRuntimeActivationState::RestartRequired,
                app_server_started_at: Some("2026-08-31T21:48:34+08:00".to_string()),
                config_modified_at: Some("2026-08-31T22:38:53+08:00".to_string()),
                reason: Some("app_server_started_before_managed_config".to_string()),
            },
        };
        assert!(should_emit_report(&runtime_only));

        let healthy_completion = CodexConfigConsistencyReport {
            state: CodexConfigConsistencyState::NotApplicable,
            provider_id: Some("router".to_string()),
            expected_fingerprint: None,
            actual_fingerprint: None,
            changed_keys: Vec::new(),
            reason: Some("proxy_takeover_active".to_string()),
            runtime_activation: CodexConfigRuntimeActivation {
                state: CodexConfigRuntimeActivationState::Current,
                app_server_started_at: None,
                config_modified_at: None,
                reason: None,
            },
        };
        assert!(
            should_emit_report(&healthy_completion),
            "startup completion must clear a renderer report captured during recovery"
        );
    }
}
