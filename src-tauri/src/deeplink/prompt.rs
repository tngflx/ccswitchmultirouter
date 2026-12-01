//! Prompt import from deep link
//!
//! Handles importing prompt configurations via ccswitch:// URLs.

use super::utils::decode_base64_param;
use super::DeepLinkImportRequest;
use crate::error::AppError;
use crate::prompt::Prompt;
use crate::services::PromptService;
use crate::store::AppState;
use crate::AppType;
use std::str::FromStr;

/// Import a prompt from deep link request
pub fn import_prompt_from_deeplink(
    state: &AppState,
    request: DeepLinkImportRequest,
) -> Result<String, AppError> {
    // Verify this is a prompt request
    if request.resource != "prompt" {
        return Err(AppError::InvalidInput(format!(
            "Expected prompt resource, got '{}'",
            request.resource
        )));
    }

    // Extract required fields
    let app_str = request
        .app
        .as_ref()
        .ok_or_else(|| AppError::InvalidInput("Missing 'app' field for prompt".to_string()))?;

    let name = request
        .name
        .ok_or_else(|| AppError::InvalidInput("Missing 'name' field for prompt".to_string()))?;

    // Parse app type
    let app_type = AppType::from_str(app_str)
        .map_err(|_| AppError::InvalidInput(format!("Invalid app type: {app_str}")))?;

    // Decode content
    let content_b64 = request
        .content
        .as_ref()
        .ok_or_else(|| AppError::InvalidInput("Missing 'content' field for prompt".to_string()))?;

    let content = decode_base64_param("content", content_b64)?;
    let content = String::from_utf8(content)
        .map_err(|e| AppError::InvalidInput(format!("Invalid UTF-8 in content: {e}")))?;

    // Generate ID
    let timestamp = chrono::Utc::now().timestamp_millis();
    let sanitized_name = name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect::<String>()
        .to_lowercase();
    let id = format!("{sanitized_name}-{timestamp}");

    // Check if we should enable this prompt
    let should_enable = request.enabled.unwrap_or(false);

    let prompt = Prompt {
        id: id.clone(),
        name: name.clone(),
        content,
        description: request.description,
        enabled: false,
        created_at: Some(timestamp),
        updated_at: Some(timestamp),
    };

    if should_enable {
        PromptService::import_enabled_prompt(state, app_type, prompt)?;
        log::info!("Successfully imported and enabled prompt '{name}' for {app_str}");
    } else {
        PromptService::upsert_prompt(state, app_type, &id, prompt)?;
        log::info!("Successfully imported prompt '{name}' for {app_str} (disabled)");
    }

    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TestHomeGuard;
    use crate::deeplink::parse_deeplink_url;
    use crate::prompt_files::prompt_file_path;
    use crate::Database;
    use std::sync::Arc;

    #[test]
    #[serial_test::serial]
    fn enabled_prompt_import_preserves_unmanaged_live_content() {
        let _test_home = TestHomeGuard::new();
        let state = AppState::new(Arc::new(Database::memory().expect("database")));
        let path = prompt_file_path(&AppType::Codex).expect("prompt file path");
        std::fs::create_dir_all(path.parent().expect("prompt directory"))
            .expect("create prompt directory");
        std::fs::write(&path, "unmanaged instructions").expect("seed live prompt");
        let request = parse_deeplink_url(
            "ccswitch://v1/import?resource=prompt&app=codex&name=Imported&content=bmV3&enabled=true",
        )
        .expect("parse enabled import");

        let id = import_prompt_from_deeplink(&state, request).expect("import and activate prompt");

        let prompts = state.db.get_prompts("codex").expect("list prompts");
        assert_eq!(prompts.len(), 2);
        assert!(prompts[&id].enabled);
        assert!(prompts
            .values()
            .any(|prompt| !prompt.enabled && prompt.content == "unmanaged instructions"));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "new");
    }
}
