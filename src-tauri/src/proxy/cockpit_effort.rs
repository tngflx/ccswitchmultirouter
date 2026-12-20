use crate::database::{lock_conn, Database};
use crate::error::AppError;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const REQUEST_SAMPLE_LIMIT: usize = 2_000;
const MAX_MODEL_LABEL_BYTES: usize = 256;

/// Measurements captured on the selected upstream request and client-facing response.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CodexEffortTelemetry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_model: Option<String>,
    pub requested_effort: Option<String>,
    pub forwarded_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forwarded_thinking: Option<CodexForwardedThinking>,
    pub protocol: String,
    pub service_tier: Option<String>,
    pub is_subagent: bool,
    pub first_visible_ms: Option<u64>,
    pub visible_output_tokens: Option<u64>,
    pub visible_duration_ms: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub estimated_cost_available: bool,
}

#[derive(Debug, Clone, Copy, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub(crate) enum CodexForwardedThinking {
    Enabled {
        #[serde(rename = "budgetTokens")]
        budget_tokens: Option<u32>,
    },
    Disabled,
    Adaptive,
}

pub(super) fn effort_model_label(model: &str) -> Option<String> {
    if model.is_empty()
        || model.len() > MAX_MODEL_LABEL_BYTES
        || model.chars().any(char::is_control)
    {
        return None;
    }
    let redacted = super::codex_error_capture::redact(model, MAX_MODEL_LABEL_BYTES);
    (redacted == model).then_some(redacted)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CockpitReasoningEffort {
    window_hours: u16,
    sampled_requests: usize,
    sample_capped: bool,
    cohorts: Vec<Cohort>,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
struct CohortKey {
    provider_id: String,
    provider_name: String,
    model: String,
    protocol: String,
    service_tier: Option<String>,
}

#[derive(Debug, Serialize)]
struct Cohort {
    #[serde(flatten)]
    key: CohortKey,
    rows: Vec<EffortRow>,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
struct EffortKey {
    requested_effort: Option<String>,
    forwarded_effort: Option<String>,
    forwarded_thinking: Option<CodexForwardedThinking>,
    is_subagent: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EffortRow {
    #[serde(flatten)]
    key: EffortKey,
    requests: usize,
    successful_requests: usize,
    priced_requests: usize,
    mean_cost_usd: Option<f64>,
    p95_latency_ms: Option<u64>,
    p95_first_visible_ms: Option<u64>,
    first_visible_samples: usize,
    median_visible_tokens_per_second: Option<f64>,
    visible_speed_samples: usize,
    median_reasoning_tokens: Option<f64>,
    reasoning_token_samples: usize,
}

struct RequestSample {
    provider_id: String,
    provider_name: String,
    model: String,
    telemetry: CodexEffortTelemetry,
    estimated_cost_usd: Option<f64>,
    latency_ms: Option<u64>,
    success: bool,
}

#[derive(Default)]
struct EffortSamples {
    requests: usize,
    successful_requests: usize,
    priced_requests: usize,
    total_estimated_cost_usd: f64,
    latency_ms: Vec<u64>,
    first_visible_ms: Vec<u64>,
    visible_tokens_per_second: Vec<f64>,
    reasoning_tokens: Vec<f64>,
}

impl EffortSamples {
    fn add(
        &mut self,
        telemetry: &CodexEffortTelemetry,
        estimated_cost_usd: Option<f64>,
        latency_ms: Option<u64>,
        success: bool,
    ) {
        self.requests += 1;
        self.successful_requests += usize::from(success);
        if let Some(cost) = estimated_cost_usd {
            self.priced_requests += 1;
            self.total_estimated_cost_usd += cost;
        }
        if let Some(latency_ms) = latency_ms {
            self.latency_ms.push(latency_ms);
            if let Some(first_visible_ms) =
                telemetry.first_visible_ms.filter(|ms| *ms <= latency_ms)
            {
                self.first_visible_ms.push(first_visible_ms);
                if let (Some(tokens), Some(duration_ms)) = (
                    telemetry.visible_output_tokens,
                    telemetry.visible_duration_ms,
                ) {
                    if tokens > 1 && duration_ms > 0 && duration_ms <= latency_ms - first_visible_ms
                    {
                        self.visible_tokens_per_second
                            .push((tokens - 1) as f64 * 1000.0 / duration_ms as f64);
                    }
                }
            }
        }
        if let Some(reasoning_tokens) = telemetry.reasoning_tokens {
            self.reasoning_tokens.push(reasoning_tokens as f64);
        }
    }

    fn summarize(mut self, key: EffortKey) -> EffortRow {
        EffortRow {
            key,
            requests: self.requests,
            successful_requests: self.successful_requests,
            priced_requests: self.priced_requests,
            mean_cost_usd: (self.priced_requests == self.requests)
                .then(|| self.total_estimated_cost_usd / self.requests as f64)
                .filter(|mean| mean.is_finite()),
            p95_latency_ms: p95(&mut self.latency_ms),
            p95_first_visible_ms: p95(&mut self.first_visible_ms),
            first_visible_samples: self.first_visible_ms.len(),
            median_visible_tokens_per_second: median(&mut self.visible_tokens_per_second),
            visible_speed_samples: self.visible_tokens_per_second.len(),
            median_reasoning_tokens: median(&mut self.reasoning_tokens),
            reasoning_token_samples: self.reasoning_tokens.len(),
        }
    }
}

fn p95(values: &mut [u64]) -> Option<u64> {
    values.sort_unstable();
    let rank = (values.len() * 95).div_ceil(100);
    values.get(rank.saturating_sub(1)).copied()
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_unstable_by(f64::total_cmp);
    let midpoint = values.len() / 2;
    let upper = *values.get(midpoint)?;
    let lower = values[(values.len() - 1) / 2];
    Some((lower + upper) / 2.0)
}

fn recent_samples(
    db: &Database,
    since: i64,
    now: i64,
    limit: usize,
) -> Result<(Vec<RequestSample>, bool), AppError> {
    // Limit the underlying Codex time-range scan, including historical rows without telemetry.
    // Filtering the optional measurement column before LIMIT would let those rows defeat the cap.
    let conn = lock_conn!(db.conn);
    let mut statement = conn.prepare_cached(
        "SELECT l.provider_id, COALESCE(p.name, l.provider_id), l.model,
                l.codex_effort_telemetry, l.total_cost_usd, l.latency_ms,
                l.status_code BETWEEN 200 AND 299 AND l.error_message IS NULL,
                COALESCE(l.data_source, 'proxy') = 'proxy'
         FROM proxy_request_logs AS l INDEXED BY idx_request_logs_app_created_at
         LEFT JOIN providers AS p ON p.id = l.provider_id AND p.app_type = l.app_type
         WHERE l.app_type = 'codex' AND l.created_at BETWEEN ?1 AND ?2
         ORDER BY l.created_at DESC
         LIMIT ?3",
    )?;
    let mut rows = statement.query(params![since, now, (limit + 1) as i64])?;
    let mut samples = Vec::new();
    for _ in 0..limit {
        let Some(row) = rows.next()? else {
            return Ok((samples, false));
        };
        if !row.get::<_, bool>(7)? {
            continue;
        }
        let Some(raw): Option<String> = row.get(3)? else {
            continue;
        };
        let Ok(telemetry) = serde_json::from_str::<CodexEffortTelemetry>(&raw) else {
            continue;
        };
        if !matches!(
            telemetry.protocol.as_str(),
            "responses" | "chat" | "messages" | "anthropic" | "responses_ws"
        ) {
            continue;
        }
        let estimated_cost_usd = if telemetry.estimated_cost_available {
            row.get::<_, String>(4)?
                .parse::<f64>()
                .ok()
                .filter(|cost| cost.is_finite() && *cost >= 0.0)
        } else {
            None
        };
        let model = match telemetry.wire_model.as_deref() {
            Some(wire_model) => effort_model_label(wire_model),
            None => effort_model_label(&row.get::<_, String>(2)?),
        };
        let Some(model) = model else {
            continue;
        };
        samples.push(RequestSample {
            provider_id: row.get(0)?,
            provider_name: row.get(1)?,
            model,
            telemetry,
            estimated_cost_usd,
            latency_ms: u64::try_from(row.get::<_, i64>(5)?).ok(),
            success: row.get(6)?,
        });
    }
    Ok((samples, rows.next()?.is_some()))
}

pub(crate) fn snapshot(
    db: &Database,
    window_hours: u16,
) -> Result<CockpitReasoningEffort, AppError> {
    if !matches!(window_hours, 24 | 168) {
        return Err(AppError::InvalidInput(
            "Cockpit reasoning effort supports a 24-hour or 7-day window.".to_owned(),
        ));
    }
    let now = chrono::Utc::now().timestamp();
    snapshot_at(db, window_hours, now, REQUEST_SAMPLE_LIMIT)
}

fn snapshot_at(
    db: &Database,
    window_hours: u16,
    now: i64,
    limit: usize,
) -> Result<CockpitReasoningEffort, AppError> {
    let since = now - i64::from(window_hours) * 60 * 60;
    let (samples, sample_capped) = recent_samples(db, since, now, limit)?;
    let sampled_requests = samples.len();
    let mut cohorts = BTreeMap::<CohortKey, BTreeMap<EffortKey, EffortSamples>>::new();
    for sample in samples {
        let telemetry = &sample.telemetry;
        let cohort = CohortKey {
            provider_id: sample.provider_id,
            provider_name: sample.provider_name,
            model: sample.model,
            protocol: telemetry.protocol.clone(),
            service_tier: telemetry.service_tier.clone(),
        };
        let effort = EffortKey {
            requested_effort: telemetry.requested_effort.clone(),
            forwarded_effort: telemetry.forwarded_effort.clone(),
            forwarded_thinking: telemetry.forwarded_thinking,
            is_subagent: telemetry.is_subagent,
        };
        cohorts
            .entry(cohort)
            .or_default()
            .entry(effort)
            .or_default()
            .add(
                telemetry,
                sample.estimated_cost_usd,
                sample.latency_ms,
                sample.success,
            );
    }
    let cohorts = cohorts
        .into_iter()
        .map(|(key, efforts)| Cohort {
            key,
            rows: efforts
                .into_iter()
                .map(|(effort, samples)| samples.summarize(effort))
                .collect(),
        })
        .collect();
    Ok(CockpitReasoningEffort {
        window_hours,
        sampled_requests,
        sample_capped,
        cohorts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::usage::logger::UsageLogger;
    use crate::proxy::usage::parser::TokenUsage;
    use rust_decimal::Decimal;

    const NOW: i64 = 1_000_000;

    fn telemetry() -> CodexEffortTelemetry {
        CodexEffortTelemetry {
            requested_effort: Some("ultra".to_owned()),
            forwarded_effort: Some("max".to_owned()),
            protocol: "responses".to_owned(),
            service_tier: Some("default".to_owned()),
            first_visible_ms: Some(200),
            visible_output_tokens: Some(81),
            visible_duration_ms: Some(800),
            reasoning_tokens: Some(10),
            estimated_cost_available: true,
            ..Default::default()
        }
    }

    #[test]
    fn cockpit_effort_keeps_messages_and_anthropic_in_distinct_cohorts() -> Result<(), AppError> {
        let db = Database::memory()?;
        for protocol in ["messages", "anthropic"] {
            let evidence = CodexEffortTelemetry {
                protocol: protocol.to_owned(),
                ..telemetry()
            };
            insert_sample(
                &db,
                protocol,
                "proxy",
                NOW,
                Some(&evidence),
                200,
                1_000,
                "0",
            )?;
        }

        let snapshot = snapshot_at(&db, 24, NOW, REQUEST_SAMPLE_LIMIT)?;
        assert_eq!(snapshot.sampled_requests, 2);
        let protocols: Vec<_> = snapshot
            .cohorts
            .iter()
            .map(|cohort| cohort.key.protocol.as_str())
            .collect();
        assert_eq!(protocols, ["anthropic", "messages"]);
        Ok(())
    }

    #[test]
    fn cockpit_effort_groups_forwarded_thinking_modes_and_budgets() -> Result<(), AppError> {
        let db = Database::memory()?;
        for (id, forwarded_thinking) in [
            ("omitted", None),
            ("off", Some(CodexForwardedThinking::Disabled)),
            (
                "budget-1",
                Some(CodexForwardedThinking::Enabled {
                    budget_tokens: Some(1024),
                }),
            ),
            (
                "budget-2",
                Some(CodexForwardedThinking::Enabled {
                    budget_tokens: Some(4096),
                }),
            ),
        ] {
            let captured = CodexEffortTelemetry {
                protocol: "anthropic".to_owned(),
                forwarded_effort: None,
                forwarded_thinking,
                ..telemetry()
            };
            insert_sample(&db, id, "proxy", NOW, Some(&captured), 200, 800, "0.11")?;
        }

        let snapshot = snapshot_at(&db, 24, NOW, REQUEST_SAMPLE_LIMIT)?;
        let [cohort] = snapshot.cohorts.as_slice() else {
            panic!("all settings share the same provider, model and protocol");
        };
        let observed: Vec<_> = cohort
            .rows
            .iter()
            .map(|row| (row.key.forwarded_thinking, row.requests))
            .collect();
        assert_eq!(
            observed,
            [
                (None, 1),
                (
                    Some(CodexForwardedThinking::Enabled {
                        budget_tokens: Some(1024),
                    }),
                    1,
                ),
                (
                    Some(CodexForwardedThinking::Enabled {
                        budget_tokens: Some(4096),
                    }),
                    1,
                ),
                (Some(CodexForwardedThinking::Disabled), 1),
            ]
        );
        let json = serde_json::to_value(&cohort.rows[1]).expect("effort row should serialize");
        assert_eq!(
            json["forwardedThinking"],
            serde_json::json!({"mode": "enabled", "budgetTokens": 1024})
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_sample(
        db: &Database,
        id: &str,
        data_source: &str,
        created_at: i64,
        telemetry: Option<&CodexEffortTelemetry>,
        status: u16,
        latency_ms: i64,
        cost_usd: &str,
    ) -> Result<(), AppError> {
        let conn = lock_conn!(db.conn);
        let telemetry = telemetry.map(crate::database::to_json_string).transpose()?;
        conn.execute(
            "INSERT INTO proxy_request_logs
                (request_id, provider_id, app_type, model, data_source, created_at,
                 codex_effort_telemetry, status_code, latency_ms, total_cost_usd)
             VALUES (?1, 'provider-a', 'codex', 'model-a', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                data_source,
                created_at,
                telemetry,
                status,
                latency_ms,
                cost_usd
            ],
        )?;
        Ok(())
    }

    #[test]
    fn cockpit_effort_groups_alias_failures_with_successful_wire_model() -> Result<(), AppError> {
        let db = Database::memory()?;
        let measured = CodexEffortTelemetry {
            wire_model: Some("model-a".to_owned()),
            ..telemetry()
        };
        insert_sample(
            &db,
            "success",
            "proxy",
            NOW,
            Some(&measured),
            200,
            900,
            "0.12",
        )?;
        insert_sample(
            &db,
            "failure",
            "proxy",
            NOW,
            Some(&measured),
            502,
            1_000,
            "0",
        )?;
        insert_sample(
            &db,
            "older",
            "proxy",
            NOW,
            Some(&telemetry()),
            200,
            800,
            "0.11",
        )?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "UPDATE proxy_request_logs SET model = 'response/model-a' WHERE request_id = 'success'",
                [],
            )?;
            conn.execute(
                "UPDATE proxy_request_logs SET model = 'router-alias' WHERE request_id = 'failure'",
                [],
            )?;
        }

        let snapshot = snapshot_at(&db, 24, NOW, REQUEST_SAMPLE_LIMIT)?;
        assert_eq!(snapshot.sampled_requests, 3);
        let [cohort] = snapshot.cohorts.as_slice() else {
            panic!("all three records should belong to the wire model");
        };
        assert_eq!(cohort.key.model, "model-a");
        let [row] = cohort.rows.as_slice() else {
            panic!("all three records should belong to the same effort");
        };
        assert_eq!((row.requests, row.successful_requests), (3, 2));
        Ok(())
    }

    #[test]
    fn cockpit_effort_model_label_rejects_unsafe_or_oversize_values() {
        assert_eq!(
            effort_model_label("provider/model:free").as_deref(),
            Some("provider/model:free")
        );
        assert!(effort_model_label("Bearer synthetic-placeholder").is_none());
        assert!(effort_model_label("model\nlabel").is_none());
        assert!(effort_model_label(&"界".repeat(MAX_MODEL_LABEL_BYTES / 3 + 1)).is_none());
    }

    #[test]
    fn cockpit_effort_groups_served_route_and_counts_failures_coverage_and_known_zero(
    ) -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO providers (id, app_type, name, settings_config)
                 VALUES ('provider-a', 'codex', 'Provider A', '{}')",
                [],
            )?;
        }
        let parent = telemetry();
        let failed = CodexEffortTelemetry {
            estimated_cost_available: false,
            first_visible_ms: Some(1_500),
            visible_output_tokens: None,
            visible_duration_ms: None,
            reasoning_tokens: Some(0),
            ..parent.clone()
        };
        let child = CodexEffortTelemetry {
            is_subagent: true,
            first_visible_ms: Some(0),
            visible_duration_ms: Some(0),
            reasoning_tokens: None,
            ..parent.clone()
        };
        let chat = CodexEffortTelemetry {
            protocol: "chat".to_owned(),
            ..parent.clone()
        };
        let unknown = CodexEffortTelemetry {
            requested_effort: None,
            forwarded_effort: None,
            service_tier: None,
            ..parent.clone()
        };
        for (id, sample, status, latency, cost) in [
            ("parent", &parent, 200, 1_000, "0.12"),
            ("failed", &failed, 502, 1_500, "0"),
            ("child", &child, 200, 1_000, "0"),
            ("chat", &chat, 200, 1_000, "0.20"),
            ("unknown", &unknown, 200, 1_000, "0"),
        ] {
            insert_sample(&db, id, "proxy", NOW, Some(sample), status, latency, cost)?;
        }
        insert_sample(&db, "legacy", "proxy", NOW, None, 200, 1, "0")?;
        insert_sample(
            &db,
            "imported",
            "codex_session",
            NOW,
            Some(&parent),
            200,
            1,
            "0",
        )?;
        insert_sample(
            &db,
            "older",
            "proxy",
            NOW - 25 * 3600,
            Some(&parent),
            200,
            1_000,
            "0.35",
        )?;
        let snapshot = snapshot_at(&db, 24, NOW, REQUEST_SAMPLE_LIMIT)?;
        assert_eq!(snapshot.sampled_requests, 5);
        assert!(!snapshot.sample_capped);
        assert_eq!(snapshot.cohorts.len(), 3);

        let response = serde_json::to_value(&snapshot).unwrap();
        let row = &response["cohorts"][2]["rows"][0];
        assert_eq!(row["requestedEffort"].as_str(), Some("ultra"));
        assert_eq!(row["forwardedEffort"].as_str(), Some("max"));
        let cohort = &snapshot.cohorts[2];
        assert_eq!(cohort.key.provider_name, "Provider A");
        let [parent, child] = cohort.rows.as_slice() else {
            panic!("parent and child cohorts should contain one row each");
        };
        assert_eq!(
            (
                parent.requests,
                parent.successful_requests,
                parent.priced_requests
            ),
            (2, 1, 1)
        );
        assert_eq!(parent.mean_cost_usd, None);
        assert_eq!(parent.p95_latency_ms, Some(1_500));
        assert_eq!(parent.p95_first_visible_ms, Some(1_500));
        assert_eq!(parent.first_visible_samples, 2);
        assert_eq!(parent.median_visible_tokens_per_second, Some(100.0));
        assert_eq!(parent.visible_speed_samples, 1);
        assert_eq!(parent.median_reasoning_tokens, Some(5.0));
        assert_eq!(child.mean_cost_usd, Some(0.0));
        assert_eq!(child.p95_first_visible_ms, Some(0));
        assert_eq!(child.visible_speed_samples, 0);
        assert_eq!(child.reasoning_token_samples, 0);
        assert_eq!(
            snapshot_at(&db, 168, NOW, REQUEST_SAMPLE_LIMIT)?.sampled_requests,
            6
        );
        Ok(())
    }

    #[test]
    fn cockpit_effort_caps_underlying_codex_rows_even_when_telemetry_is_absent(
    ) -> Result<(), AppError> {
        let db = Database::memory()?;
        for index in 0..5 {
            insert_sample(
                &db,
                &format!("old-{index}"),
                "proxy",
                NOW - index,
                None,
                200,
                1,
                "0",
            )?;
        }
        insert_sample(
            &db,
            "measurement",
            "proxy",
            NOW - 6,
            Some(&telemetry()),
            200,
            1,
            "0",
        )?;
        let capped = snapshot_at(&db, 24, NOW, 3)?;
        assert!(capped.sample_capped);
        assert_eq!(capped.sampled_requests, 0);
        assert!(capped.cohorts.is_empty());
        let exact = snapshot_at(&db, 24, NOW, 6)?;
        assert!(!exact.sample_capped);
        assert_eq!(exact.sampled_requests, 1);
        assert!(snapshot(&db, 25).is_err());
        Ok(())
    }

    #[test]
    fn cockpit_effort_usage_write_marks_estimates_from_observed_usage_and_pricing(
    ) -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        for (id, pricing_model, usage) in [
            (
                "priced",
                "gpt-5.5",
                TokenUsage {
                    output_tokens: 1,
                    ..Default::default()
                },
            ),
            (
                "unpriced",
                "fixture-unpriced",
                TokenUsage {
                    output_tokens: 1,
                    ..Default::default()
                },
            ),
            ("no-usage", "gpt-5.5", TokenUsage::default()),
        ] {
            logger.log_with_calculation_and_effort(
                id.to_owned(),
                "provider-a".to_owned(),
                "codex".to_owned(),
                "model-a".to_owned(),
                "model-a".to_owned(),
                pricing_model.to_owned(),
                usage,
                Decimal::ONE,
                1_000,
                None,
                None,
                200,
                None,
                None,
                true,
                None,
                Some(telemetry()),
                false,
                None,
            )?;
        }
        let conn = lock_conn!(db.conn);
        let mut query = conn.prepare(
            "SELECT request_id, codex_effort_telemetry FROM proxy_request_logs ORDER BY request_id",
        )?;
        let mut rows = query.query([])?;
        for (expected_id, expected_available) in
            [("no-usage", false), ("priced", true), ("unpriced", false)]
        {
            let row = rows.next()?.unwrap();
            assert_eq!(row.get::<_, String>(0)?, expected_id);
            let telemetry: CodexEffortTelemetry =
                serde_json::from_str(&row.get::<_, String>(1)?).unwrap();
            assert_eq!(telemetry.forwarded_effort.as_deref(), Some("max"));
            assert_eq!(telemetry.estimated_cost_available, expected_available);
        }
        assert!(rows.next()?.is_none());
        Ok(())
    }
}
