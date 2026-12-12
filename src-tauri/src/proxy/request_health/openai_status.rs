use std::cmp::Reverse;
use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::services::model_fetch::read_bounded_model_body;

const COMPONENTS_URL: &str = "https://status.openai.com/api/v2/components.json";
const INCIDENTS_URL: &str = "https://status.openai.com/api/v2/incidents.json";
const CODEX_API_ID: &str = "01KMP3KP5MGE23B80K1EK4S8PV";
const RESPONSES_ID: &str = "01JP8CD9JR3HR6Y7G4Q75N4DVW";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const FAILURE_TTL: Duration = Duration::from_secs(60);
const MAX_COMPONENTS_BYTES: usize = 64 * 1024;
const MAX_INCIDENTS_BYTES: usize = 512 * 1024;
const MAX_INCIDENT_ID_BYTES: usize = 64;
const MAX_INCIDENT_TITLE_CHARS: usize = 200;
const MAX_INCIDENTS: usize = 20;

static CACHE: Mutex<StatusCache> = Mutex::const_new(StatusCache {
    components: None,
    incidents: None,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ComponentStatus {
    Operational,
    Degraded,
    Outage,
    Maintenance,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAiStatusSnapshot {
    checked_at: DateTime<Utc>,
    source_available: bool,
    codex_api: ComponentStatus,
    responses: ComponentStatus,
    incident_history_available: bool,
    incident_history_checked_at: DateTime<Utc>,
    incidents: Vec<OpenAiIncident>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum IncidentStatus {
    Investigating,
    Identified,
    Monitoring,
    Resolved,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenAiIncident {
    id: String,
    title: String,
    reported_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
    status: IncidentStatus,
}

#[derive(Default)]
struct StatusCache {
    components: Option<CachedFeed<Components>>,
    incidents: Option<CachedFeed<Vec<OpenAiIncident>>>,
}

struct CachedFeed<T> {
    fetched_at: Instant,
    checked_at: DateTime<Utc>,
    data: Option<T>,
}

impl<T> CachedFeed<T> {
    fn fresh(&self) -> bool {
        let ttl = if self.data.is_some() {
            CACHE_TTL
        } else {
            FAILURE_TTL
        };
        self.fetched_at.elapsed() < ttl
    }
}

#[derive(Deserialize)]
struct Components {
    components: Vec<Component>,
}

#[derive(Deserialize)]
struct Component {
    id: String,
    status: Option<String>,
}

impl Components {
    fn status(&self, id: &str) -> ComponentStatus {
        let status = self
            .components
            .iter()
            .find(|component| component.id == id)
            .and_then(|component| component.status.as_deref());
        match status {
            Some("operational") => ComponentStatus::Operational,
            Some("degraded_performance") => ComponentStatus::Degraded,
            Some("partial_outage" | "major_outage") => ComponentStatus::Outage,
            Some("under_maintenance") => ComponentStatus::Maintenance,
            _ => ComponentStatus::Unknown,
        }
    }
}

#[derive(Deserialize)]
struct IncidentFeed {
    incidents: Vec<Value>,
}

#[derive(Deserialize)]
struct ReportedIncident {
    id: String,
    name: String,
    status: Option<String>,
    created_at: DateTime<Utc>,
    resolved_at: Option<DateTime<Utc>>,
    components: Option<Vec<ComponentReference>>,
}

#[derive(Deserialize)]
struct ComponentReference {
    id: Option<String>,
}

impl ReportedIncident {
    fn relevant(&self) -> bool {
        let mut component_ids = self
            .components
            .iter()
            .flatten()
            .filter_map(|component| component.id.as_deref())
            .filter(|id| !id.is_empty())
            .peekable();
        if component_ids.peek().is_some() {
            return component_ids.any(|id| matches!(id, CODEX_API_ID | RESPONSES_ID));
        }

        // The public incident list can omit component IDs. An explicit service
        // name in the title still gives users context from the official page.
        let mut words = self
            .name
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .peekable();
        while let Some(word) = words.next() {
            if word.eq_ignore_ascii_case("codex")
                || (word.eq_ignore_ascii_case("responses")
                    && words
                        .peek()
                        .is_some_and(|next| next.eq_ignore_ascii_case("api")))
            {
                return true;
            }
        }
        false
    }

    fn project(self) -> Option<OpenAiIncident> {
        let title = self.name.trim();
        if self.id.is_empty()
            || self.id.len() > MAX_INCIDENT_ID_BYTES
            || !self.id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            || title.is_empty()
            || title.chars().any(char::is_control)
            || !self.relevant()
        {
            return None;
        }
        let status = match self.status.as_deref() {
            Some("investigating") => IncidentStatus::Investigating,
            Some("identified") => IncidentStatus::Identified,
            Some("monitoring") => IncidentStatus::Monitoring,
            Some("resolved" | "postmortem") => IncidentStatus::Resolved,
            _ => IncidentStatus::Unknown,
        };
        Some(OpenAiIncident {
            id: self.id,
            title: title.chars().take(MAX_INCIDENT_TITLE_CHARS).collect(),
            reported_at: self.created_at,
            resolved_at: self.resolved_at.filter(|date| *date >= self.created_at),
            status,
        })
    }
}

impl IncidentFeed {
    fn project(self) -> Vec<OpenAiIncident> {
        let mut incidents: Vec<_> = self
            .incidents
            .into_iter()
            .filter_map(|value| {
                serde_json::from_value::<ReportedIncident>(value)
                    .ok()?
                    .project()
            })
            .collect();
        incidents.sort_by_key(|incident| Reverse(incident.reported_at));
        let mut ids = HashSet::new();
        incidents.retain(|incident| ids.insert(incident.id.clone()));
        incidents.truncate(MAX_INCIDENTS);
        incidents
    }
}

pub(crate) async fn check() -> OpenAiStatusSnapshot {
    cached_check(
        &CACHE,
        fetch_feed(COMPONENTS_URL, MAX_COMPONENTS_BYTES),
        async {
            fetch_feed::<IncidentFeed>(INCIDENTS_URL, MAX_INCIDENTS_BYTES)
                .await
                .map(IncidentFeed::project)
        },
    )
    .await
}

async fn refresh_feed<T>(
    cache: &mut Option<CachedFeed<T>>,
    fetch: impl Future<Output = Option<T>>,
) -> &CachedFeed<T> {
    if !cache.as_ref().is_some_and(CachedFeed::fresh) {
        let data = fetch.await;
        *cache = Some(CachedFeed {
            fetched_at: Instant::now(),
            checked_at: Utc::now(),
            data,
        });
    }
    cache
        .as_ref()
        .expect("the public feed check populated the cache")
}

async fn cached_check(
    cache: &Mutex<StatusCache>,
    components: impl Future<Output = Option<Components>>,
    incidents: impl Future<Output = Option<Vec<OpenAiIncident>>>,
) -> OpenAiStatusSnapshot {
    // Hold the lock through the bounded refresh so simultaneous checks share it.
    let mut cache = cache.lock().await;
    let StatusCache {
        components: cached_components,
        incidents: cached_incidents,
    } = &mut *cache;
    let (components, incidents) = tokio::join!(
        refresh_feed(cached_components, components),
        refresh_feed(cached_incidents, incidents),
    );
    let status = |id| {
        components
            .data
            .as_ref()
            .map_or(ComponentStatus::Unknown, |feed| feed.status(id))
    };
    OpenAiStatusSnapshot {
        checked_at: components.checked_at,
        source_available: components.data.is_some(),
        codex_api: status(CODEX_API_ID),
        responses: status(RESPONSES_ID),
        incident_history_available: incidents.data.is_some(),
        incident_history_checked_at: incidents.checked_at,
        incidents: incidents.data.clone().unwrap_or_default(),
    }
}

async fn fetch_feed<T: DeserializeOwned>(url: &str, max_bytes: usize) -> Option<T> {
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .ok()?;
    let response = client.get(url).send().await.ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
    {
        return None;
    }
    read_feed(response.bytes_stream(), max_bytes).await
}

async fn read_feed<T: DeserializeOwned>(
    chunks: impl Stream<Item = Result<Bytes, reqwest::Error>>,
    max_bytes: usize,
) -> Option<T> {
    let body = read_bounded_model_body(chunks, max_bytes).await.ok()?;
    serde_json::from_slice(&body).ok()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use futures::stream;
    use serde_json::json;

    use super::*;

    async fn fetch_fixture<T>(calls: &Cell<usize>, fixture: Option<T>) -> Option<T> {
        calls.set(calls.get() + 1);
        tokio::task::yield_now().await;
        fixture
    }

    #[tokio::test]
    async fn openai_status_projects_only_the_relevant_public_components() {
        let feed = json!({
            "components": [
                {"id": "other", "name": "Codex API", "status": "major_outage"},
                {"id": RESPONSES_ID, "status": "degraded_performance", "position": 1},
                {"id": CODEX_API_ID, "status": "operational"}
            ],
            "incidents": [{"text": "irrelevant fixture"}]
        });
        let body = Bytes::from(serde_json::to_vec(&feed).unwrap());
        let snapshot = cached_check(
            &Mutex::new(StatusCache::default()),
            read_feed(
                stream::iter([Ok(body.slice(..8)), Ok(body.slice(8..))]),
                MAX_COMPONENTS_BYTES,
            ),
            async { None },
        )
        .await;
        let fields = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(
            fields,
            json!({
                "checkedAt": snapshot.checked_at,
                "sourceAvailable": true,
                "codexApi": "operational",
                "responses": "degraded",
                "incidentHistoryAvailable": false,
                "incidentHistoryCheckedAt": snapshot.incident_history_checked_at,
                "incidents": []
            })
        );
    }

    #[tokio::test]
    async fn openai_status_distinguishes_unknown_components_from_unavailable_feed() {
        let feed = json!({"components": [{"id": RESPONSES_ID, "status": "future_status"}]});
        let components = serde_json::from_value(feed).unwrap();
        let snapshot = cached_check(
            &Mutex::new(StatusCache::default()),
            async { components },
            async { Some(Vec::new()) },
        )
        .await;
        assert!(snapshot.source_available);
        assert!(snapshot.incident_history_available);
        assert_eq!(snapshot.codex_api, ComponentStatus::Unknown);
        assert_eq!(snapshot.responses, ComponentStatus::Unknown);

        let malformed = stream::once(async { Ok(Bytes::from_static(b"invalid JSON")) });
        let fallback = cached_check(
            &Mutex::new(StatusCache::default()),
            read_feed(malformed, MAX_COMPONENTS_BYTES),
            async { Some(Vec::new()) },
        )
        .await;
        assert!(!fallback.source_available);
        assert!(fallback.incident_history_available);
        assert_eq!(fallback.codex_api, ComponentStatus::Unknown);
        assert_eq!(fallback.responses, ComponentStatus::Unknown);
    }

    #[tokio::test]
    async fn openai_status_stops_reading_when_chunks_exceed_the_limit() {
        async fn assert_limit<T: DeserializeOwned>(limit: usize) {
            let polls = Cell::new(0);
            let chunks = stream::iter([
                Bytes::from_static(b"{"),
                Bytes::from(vec![b' '; limit]),
                Bytes::from_static(b"}"),
            ]);
            let chunks = futures::StreamExt::map(chunks, |bytes| {
                polls.set(polls.get() + 1);
                Ok(bytes)
            });
            assert!(read_feed::<T>(chunks, limit).await.is_none());
            assert_eq!(polls.get(), 2);
        }
        assert_limit::<Components>(MAX_COMPONENTS_BYTES).await;
        assert_limit::<IncidentFeed>(MAX_INCIDENTS_BYTES).await;
    }

    #[tokio::test]
    async fn openai_status_projects_recent_incidents_using_only_reliable_attribution() {
        let history = json!({"incidents": [
            {"id": "older", "name": "Elevated Responses API errors", "status": "resolved",
                "created_at": "2026-12-01T10:00:00Z", "resolved_at": "2026-12-01T11:00:00Z"},
            {"id": "cloud", "name": "Intermittent errors starting Codex Cloud tasks",
                "status": "monitoring", "created_at": "2026-12-06T10:00:00Z",
                "incident_updates": [{"body": "Incident update text stays on the public page."}]},
            {"id": "identified", "name": "Elevated error rate", "status": "identified",
                "created_at": "2026-12-05T10:00:00Z", "components": [{"id": CODEX_API_ID}]},
            {"id": "chat", "name": "Delayed responses in ChatGPT", "created_at": "2026-12-07T10:00:00Z"},
            {"id": "similar", "name": "Codexian task errors", "created_at": "2026-12-07T10:00:00Z"},
            {"id": "unrelated", "name": "Codex API error", "created_at": "2026-12-07T10:00:00Z",
                "components": [{"id": "other", "name": "Codex API"}]},
            {"id": "../invalid", "name": "Codex errors", "created_at": "2026-12-07T10:00:00Z"},
            {"id": "brokenDate", "name": "Codex errors", "created_at": "someday"},
            {"id": "unverified", "name": "Error rates", "created_at": "2026-12-07T10:00:00Z",
                "incident_updates": [{"body": "Codex API"}]},
            {"id": "cloud", "name": "Codex duplicate", "created_at": "2026-12-01T10:00:00Z"},
            42
        ]});
        let bytes = Bytes::from(serde_json::to_vec(&history).unwrap());
        let feed = read_feed::<IncidentFeed>(stream::iter([Ok(bytes)]), MAX_INCIDENTS_BYTES).await;
        let snapshot = cached_check(&Mutex::new(StatusCache::default()), async { None }, async {
            feed.map(IncidentFeed::project)
        })
        .await;

        assert!(!snapshot.source_available);
        assert!(snapshot.incident_history_available);
        assert_eq!(
            serde_json::to_value(&snapshot.incidents).unwrap(),
            json!([
                {"id": "cloud", "title": "Intermittent errors starting Codex Cloud tasks",
                    "status": "monitoring", "reportedAt": "2026-12-06T10:00:00Z", "resolvedAt": null},
                {"id": "identified", "title": "Elevated error rate", "status": "identified",
                    "reportedAt": "2026-12-05T10:00:00Z", "resolvedAt": null},
                {"id": "older", "title": "Elevated Responses API errors", "status": "resolved",
                    "reportedAt": "2026-12-01T10:00:00Z", "resolvedAt": "2026-12-01T11:00:00Z"}
            ])
        );
    }

    #[test]
    fn openai_status_limits_titles_and_the_returned_incident_count() {
        let incidents = (0..MAX_INCIDENTS + 2)
            .map(|index| {
                json!({
                    "id": format!("event{index}"),
                    "name": format!("Codex {}", "例".repeat(MAX_INCIDENT_TITLE_CHARS)),
                    "created_at": format!("2026-12-01T10:{index:02}:00Z"),
                    "resolved_at": "2026-11-30T11:00:00Z",
                    "status": "unspecified"
                })
            })
            .collect();
        let projected = IncidentFeed { incidents }.project();

        assert_eq!(projected.len(), MAX_INCIDENTS);
        assert_eq!(
            projected.first().unwrap().id,
            format!("event{}", MAX_INCIDENTS + 1)
        );
        assert_eq!(projected.last().unwrap().id, "event2");
        assert!(projected.iter().all(|incident| {
            incident.title.chars().count() == MAX_INCIDENT_TITLE_CHARS
                && incident.resolved_at.is_none()
                && incident.status == IncidentStatus::Unknown
        }));
    }

    #[tokio::test(start_paused = true)]
    async fn openai_status_retries_the_failed_history_feed_on_its_own_clock() {
        let cache = Mutex::new(StatusCache::default());
        let component_calls = Cell::new(0);
        let incident_calls = Cell::new(0);
        let initial = cached_check(
            &cache,
            fetch_fixture(
                &component_calls,
                Some(Components {
                    components: Vec::new(),
                }),
            ),
            fetch_fixture(&incident_calls, None),
        )
        .await;
        assert!(initial.source_available);
        assert!(!initial.incident_history_available);

        // Tokio's paused clock controls TTLs, while check timestamps use UTC.
        // Set a known old timestamp so this assertion is platform-independent.
        let previous_history_check = DateTime::UNIX_EPOCH;
        cache.lock().await.incidents.as_mut().unwrap().checked_at = previous_history_check;
        let cached = cached_check(
            &cache,
            fetch_fixture(&component_calls, None),
            fetch_fixture(&incident_calls, None),
        )
        .await;
        assert_eq!(cached.incident_history_checked_at, previous_history_check);

        tokio::time::advance(FAILURE_TTL).await;
        let recovered = cached_check(
            &cache,
            fetch_fixture(&component_calls, None),
            fetch_fixture(&incident_calls, Some(Vec::new())),
        )
        .await;
        assert_eq!(recovered.checked_at, initial.checked_at);
        assert!(recovered.incident_history_checked_at > previous_history_check);
        assert!(recovered.source_available);
        assert!(recovered.incident_history_available);
        assert_eq!(component_calls.get(), 1);
        assert_eq!(incident_calls.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn openai_status_shares_checks_and_expires_successes_and_failures() {
        let cache = Mutex::new(StatusCache::default());
        let calls = Cell::new(0);
        let incident_calls = Cell::new(0);
        let components = serde_json::from_value(json!({
            "components": [
                {"id": RESPONSES_ID, "status": "partial_outage"},
                {"id": CODEX_API_ID, "status": "under_maintenance"}
            ]
        }))
        .unwrap();
        let (first, concurrent) = tokio::join!(
            cached_check(
                &cache,
                fetch_fixture(&calls, components),
                fetch_fixture(&incident_calls, Some(Vec::new())),
            ),
            cached_check(
                &cache,
                fetch_fixture(&calls, None),
                fetch_fixture(&incident_calls, None),
            ),
        );
        assert_eq!(first, concurrent);
        assert_eq!(first.responses, ComponentStatus::Outage);
        assert_eq!(first.codex_api, ComponentStatus::Maintenance);
        assert_eq!(calls.get(), 1);
        assert_eq!(incident_calls.get(), 1);

        tokio::time::advance(CACHE_TTL - Duration::from_secs(1)).await;
        assert_eq!(
            cached_check(
                &cache,
                fetch_fixture(&calls, None),
                fetch_fixture(&incident_calls, None),
            )
            .await,
            first
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        let unavailable = cached_check(
            &cache,
            fetch_fixture(&calls, None),
            fetch_fixture(&incident_calls, None),
        )
        .await;
        assert!(!unavailable.source_available);
        assert!(!unavailable.incident_history_available);
        assert_eq!(calls.get(), 2);
        assert_eq!(incident_calls.get(), 2);

        tokio::time::advance(FAILURE_TTL - Duration::from_secs(1)).await;
        assert_eq!(
            cached_check(
                &cache,
                fetch_fixture(&calls, None),
                fetch_fixture(&incident_calls, None),
            )
            .await,
            unavailable
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        cached_check(
            &cache,
            fetch_fixture(&calls, None),
            fetch_fixture(&incident_calls, None),
        )
        .await;
        assert_eq!(calls.get(), 3);
        assert_eq!(incident_calls.get(), 3);
    }
}
