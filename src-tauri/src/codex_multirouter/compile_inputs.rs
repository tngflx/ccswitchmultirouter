use crate::codex_config::{
    current_official_models_snapshot, official_models_revision, OfficialModelsRevision,
};
use crate::file_revision::FileRevision;
use crate::proxy::providers::codex_oauth_auth::codex_oauth_store_revision;
use crate::reasoning_capabilities::{
    catalog::{library_revision, LibraryRevision},
    detection_revision,
};
use crate::services::codex_oauth_models::authenticated_model_limits_revision;
use serde_json::Value;
use std::sync::Arc;

/// The compiler combines SQLite routes with evidence owned by these sources.
/// A missing revision means the caller should bypass the compiled-plan cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoutingInputsRevision {
    official_models: OfficialModelsRevision,
    oauth_store: Option<FileRevision>,
    oauth_limits: u64,
    detection: u64,
    library: LibraryRevision,
}

#[cfg(test)]
impl RoutingInputsRevision {
    pub(crate) fn for_test(revision: u64) -> Self {
        Self {
            official_models: OfficialModelsRevision::default(),
            oauth_store: None,
            oauth_limits: 0,
            detection: revision,
            library: LibraryRevision::Unavailable,
        }
    }
}

impl RoutingInputsRevision {
    fn read(official_models: OfficialModelsRevision) -> Option<Self> {
        Some(Self {
            official_models,
            oauth_store: codex_oauth_store_revision()?,
            oauth_limits: authenticated_model_limits_revision()?,
            detection: detection_revision()?,
            library: library_revision()?,
        })
    }
}

pub(crate) fn routing_inputs_revision() -> Option<RoutingInputsRevision> {
    RoutingInputsRevision::read(official_models_revision()?)
}

pub(crate) struct ActivationRoutingInputs {
    pub(crate) revision: RoutingInputsRevision,
    official_models: Option<Arc<[Value]>>,
}

impl ActivationRoutingInputs {
    pub(crate) fn read() -> Option<Self> {
        let (official_revision, official_models) = current_official_models_snapshot();
        Some(Self {
            revision: RoutingInputsRevision::read(official_revision?)?,
            official_models,
        })
    }

    pub(crate) fn matches(&self, current: &Self) -> bool {
        let previous = &self.revision;
        let current_revision = &current.revision;
        previous.oauth_store == current_revision.oauth_store
            && previous.oauth_limits == current_revision.oauth_limits
            && previous.detection == current_revision.detection
            && previous.library == current_revision.library
            // Activation itself replaces the picker cache and may seed its
            // backup. Check the merged Official evidence that the compiler
            // reads if those source stamps changed during publication.
            && (previous.official_models == current_revision.official_models
                || self.official_models == current.official_models)
    }
}
