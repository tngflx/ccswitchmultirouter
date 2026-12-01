pub(crate) mod catalog;
pub(crate) mod compile_inputs;
pub mod compiler;
pub mod migration;
pub mod mutation;
mod owner_scope;
pub(crate) use owner_scope::owner_scope_fingerprint;
pub mod projection;
pub(crate) mod protocol_capability;
pub mod provider_set;
pub mod schema;

use crate::app_config::AppType;
use crate::database::Database;
use crate::error::AppError;

/// Resolve the Router that owns the single shared Codex live projection.
/// Follow the committed device-local or SQLite provider, like request routing.
/// A workspace snapshot supplies the selection when neither has a live provider.
pub(crate) fn active_codex_router_id(db: &Database) -> Result<Option<String>, AppError> {
    let local = crate::settings::get_current_provider(&AppType::Codex);
    active_codex_router_id_with_local(db, local.as_deref())
}

pub(crate) fn active_codex_router_id_with_local(
    db: &Database,
    local_provider_id: Option<&str>,
) -> Result<Option<String>, AppError> {
    if let Some(id) = local_provider_id.filter(|id| !id.is_empty()) {
        if let Some(id) = canonical_codex_router_id(db, id)? {
            return Ok(Some(id));
        }
    }
    if let Some(id) = db.get_current_provider("codex")? {
        if let Some(id) = canonical_codex_router_id(db, &id)? {
            return Ok(Some(id));
        }
    }
    if let Some(profile_id) = db.get_current_profile_id("codex")? {
        if let Some(profile) = db.get_profile(&profile_id)? {
            let payload: serde_json::Value =
                serde_json::from_str(&profile.payload).map_err(|error| {
                    AppError::Database(format!("Failed to parse profile payload: {error}"))
                })?;
            if let Some(id) = payload
                .get("providers")
                .and_then(|providers| providers.get("codex"))
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
            {
                if let Some(id) = canonical_codex_router_id(db, id)? {
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}

/// Provider Set leaves are persistence/runtime implementation details. Resolve
/// them back to their user-facing facade before projection ownership checks.
fn canonical_codex_router_id(db: &Database, provider_id: &str) -> Result<Option<String>, AppError> {
    let Some(provider) = db.get_provider_by_id(provider_id, "codex")? else {
        return Ok(None);
    };
    let Some(parent_id) = provider_set::codex_provider_set_leaf_parent_id(&provider) else {
        return Ok(Some(provider_id.to_string()));
    };
    let parent = db.get_provider_by_id(parent_id, "codex")?;
    if parent
        .as_ref()
        .is_some_and(provider_set::is_codex_provider_set_facade)
    {
        return Ok(Some(parent_id.to_string()));
    }
    log::warn!(
        "Codex current Provider points to an orphaned internal Provider Set leaf: {provider_id}"
    );
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Profile;
    use crate::provider::Provider;

    #[test]
    fn active_router_reads_only_the_selected_profile() {
        let db = Database::memory().expect("memory db");
        let router = Provider::with_id(
            "active-router".to_string(),
            "Active Router".to_string(),
            serde_json::json!({}),
            None,
        );
        db.save_provider("codex", &router).expect("save router");
        let committed_router = Provider::with_id(
            "committed-router".to_string(),
            "Committed Router".to_string(),
            serde_json::json!({}),
            None,
        );
        db.save_provider("codex", &committed_router)
            .expect("save committed router");
        db.save_profile(&Profile {
            id: "workspace".to_string(),
            name: "Workspace".to_string(),
            payload: serde_json::json!({ "providers": { "codex": router.id } }).to_string(),
            sort_order: None,
            created_at: None,
            updated_at: None,
        })
        .expect("save profile");
        db.set_current_profile_id("codex", Some("workspace"))
            .expect("activate profile");

        // A BLOB in the unrelated TEXT payload fails if its row is decoded.
        db.conn
            .lock()
            .expect("lock database")
            .execute(
                "INSERT INTO profiles (id, name, payload) VALUES ('other', 'Other', X'00')",
                [],
            )
            .expect("insert unreadable profile");

        assert_eq!(
            active_codex_router_id_with_local(&db, Some("missing-local-router"))
                .expect("resolve workspace fallback"),
            Some(router.id)
        );

        db.set_current_provider("codex", &committed_router.id)
            .expect("commit provider selection");
        assert_eq!(
            active_codex_router_id_with_local(&db, None).expect("resolve committed router"),
            Some(committed_router.id)
        );
    }

    #[test]
    fn stale_profile_provider_falls_back_to_device_local_provider() {
        let db = Database::memory().expect("memory db");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "router-local".to_string(),
                "Local Router".to_string(),
                serde_json::json!({}),
                None,
            ),
        )
        .expect("save local router");
        db.save_profile(&Profile {
            id: "workspace".to_string(),
            name: "Workspace".to_string(),
            payload: r#"{"providers":{"codex":"deleted-router"}}"#.to_string(),
            sort_order: None,
            created_at: Some(1),
            updated_at: Some(1),
        })
        .expect("save profile");
        db.set_current_profile_id("codex", Some("workspace"))
            .expect("activate profile");

        assert_eq!(
            active_codex_router_id_with_local(&db, Some("router-local"))
                .expect("resolve active router"),
            Some("router-local".to_string())
        );
    }

    #[test]
    fn generated_leaf_current_provider_resolves_to_its_facade() {
        let db = Database::memory().expect("memory db");
        let facade = Provider::with_id(
            "router-facade".to_string(),
            "Router facade".to_string(),
            serde_json::json!({
                "codexProtocolSet": {
                    "version": 1,
                    "role": "facade",
                    "responsesProviderId": "router-facade::responses",
                    "chatProviderId": "router-facade::chat"
                }
            }),
            None,
        );
        let leaf = Provider::with_id(
            "router-facade::chat".to_string(),
            "Router facade (Chat)".to_string(),
            serde_json::json!({
                "codexProtocolSet": {
                    "version": 1,
                    "role": "leaf",
                    "transport": "open_ai_chat",
                    "parentProviderId": "router-facade"
                }
            }),
            None,
        );
        db.save_provider("codex", &facade).expect("save facade");
        db.save_provider("codex", &leaf).expect("save leaf");
        db.set_current_provider("codex", &leaf.id)
            .expect("set leaf current");

        assert_eq!(
            active_codex_router_id_with_local(&db, None).expect("resolve active router"),
            Some(facade.id)
        );
    }
}
