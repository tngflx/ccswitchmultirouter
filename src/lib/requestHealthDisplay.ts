import type {
  RequestHealthDiagnostic,
  RequestHealthFinding,
  RequestHealthThroughputCohort,
  RequestHealthThroughputSignals,
} from "@/types/proxy";

type DiagnosticSeverity = "error" | "warning" | "info" | "healthy";

export const REQUEST_HEALTH_OVERVIEW_MAX_AGE_MS = 60_000;

/**
 * An overview captured long ago must not drive triage whose finding window is
 * anchored to that capture time: newer diagnostics would be silently excluded.
 */
export function isRequestHealthOverviewFresh(
  capturedAt: string | undefined,
  nowMs: number = Date.now(),
  maxAgeMs: number = REQUEST_HEALTH_OVERVIEW_MAX_AGE_MS,
): boolean {
  if (!capturedAt) return false;
  const capturedMs = Date.parse(capturedAt);
  return (
    Number.isFinite(capturedMs) &&
    capturedMs <= nowMs &&
    nowMs - capturedMs <= maxAgeMs
  );
}

export function findingSeverity(
  finding: RequestHealthFinding,
): DiagnosticSeverity {
  if (finding.severity === "error" || finding.severity === "info") {
    return finding.severity;
  }
  return "warning";
}

export function diagnosticFindings(diagnostic: RequestHealthDiagnostic) {
  const { anomaly, findings } = diagnostic;
  if (
    anomaly &&
    !findings.some(
      ({ code, detail, severity }) =>
        code === anomaly.code &&
        detail === anomaly.detail &&
        severity === anomaly.severity,
    )
  ) {
    return [...findings, anomaly];
  }
  return findings;
}

export function diagnosticSeverity(
  diagnostic: RequestHealthDiagnostic,
  findings = diagnosticFindings(diagnostic),
): DiagnosticSeverity {
  if (
    diagnostic.blocked ||
    diagnostic.tokenLimitExceeded ||
    findings.some((finding) => findingSeverity(finding) === "error")
  ) {
    return "error";
  }
  if (
    diagnostic.thresholdExceeded ||
    findings.some((finding) => findingSeverity(finding) === "warning")
  ) {
    return "warning";
  }
  return findings.length > 0 ? "info" : "healthy";
}

export type ThroughputCause =
  | "local_queue"
  | "protocol_mismatch"
  | "rate_limit"
  | "upstream_unavailable"
  | "stream_interrupted"
  | "delayed_start"
  | "unknown";

/**
 * Pick the most actionable explanation for a measured slowdown. Error counts
 * are read from the same bounded log window as the speed samples. They are
 * evidence of a likely cause, never proof of the upstream's internal state.
 * Older cached overviews without `signals` degrade to the TTFT heuristic.
 */
export function throughputCause(
  cohort: RequestHealthThroughputCohort,
  slowdownThresholdPercent: number,
): ThroughputCause {
  if (cohort.comparison.status !== "slower") return "unknown";
  const current = cohort.signals?.current;
  if ((current?.localQueue ?? 0) > 0) return "local_queue";
  if ((current?.protocolMismatch ?? 0) > 0) return "protocol_mismatch";
  if ((current?.rateLimited ?? 0) > 0) return "rate_limit";
  if ((current?.upstreamUnavailable ?? 0) > 0) return "upstream_unavailable";
  if ((current?.streamInterrupted ?? 0) > 0) return "stream_interrupted";

  const firstEvent = cohort.current.ttftP50Ms;
  if (firstEvent !== null) {
    const factor = 1 + slowdownThresholdPercent / 100;
    const references = [cohort.baseline, cohort.week].flatMap(
      ({ ttftP50Ms }) =>
        ttftP50Ms !== null && ttftP50Ms > 0 ? [ttftP50Ms] : [],
    );
    if (references.some((reference) => firstEvent >= reference * factor)) {
      return "delayed_start";
    }
  }
  return "unknown";
}

export function throughputSignalTotal(
  signals?: RequestHealthThroughputSignals,
): number {
  if (!signals) return 0;
  return (
    signals.rateLimited +
    signals.upstreamUnavailable +
    signals.streamInterrupted +
    (signals.localQueue ?? 0) +
    (signals.protocolMismatch ?? 0)
  );
}

export function requestHealthBytes(value: number): string {
  if (value < 1024) return `${value} B`;
  return `${(value / 1024).toFixed(1)} KB`;
}

export function findingHelpKey(code: string): string {
  switch (code) {
    case "responses_field_type":
      return "settings.requestHealth.findingHelp.schema";
    case "undeclared_tool_choice":
    case "tool_choice_without_tools":
    case "undeclared_web_search_history":
      return "settings.requestHealth.findingHelp.tools";
    case "orphaned_tool_output":
    case "duplicate_tool_call_id":
    case "conversation_previous_response_conflict":
    case "additional_tools_role":
    case "compaction_trigger_not_last":
      return "settings.requestHealth.findingHelp.history";
    case "responses_unverified_extension":
      return "settings.requestHealth.findingHelp.extension";
    case "large_request":
    case "large_history_item":
    case "codex_input_token_limit":
    case "sustained_request_growth":
    case "sustained_uncached_input_growth":
      return "settings.requestHealth.findingHelp.size";
    default:
      return "settings.requestHealth.findingHelp.general";
  }
}

export interface RequestHealthFindingScope {
  appType: string;
  providerId: string;
  model: string;
  startMs: number;
  endMs: number;
}

export function scopedRequestFindings(
  diagnostic: RequestHealthDiagnostic,
  scope: RequestHealthFindingScope,
) {
  const time = Date.parse(diagnostic.generatedAt);
  if (
    diagnostic.appType !== scope.appType ||
    diagnostic.providerId !== scope.providerId ||
    diagnostic.model !== scope.model ||
    !(time >= scope.startMs && time <= scope.endMs)
  ) {
    return null;
  }

  const topics = diagnosticFindings(diagnostic)
    .filter((finding) => findingSeverity(finding) !== "info")
    .map(({ code }) => findingHelpKey(code));
  const payload =
    diagnostic.thresholdExceeded ||
    diagnostic.tokenLimitExceeded ||
    topics.includes("settings.requestHealth.findingHelp.size");
  const structural = ["schema", "tools", "history"].some((topic) =>
    topics.includes(`settings.requestHealth.findingHelp.${topic}`),
  );
  return payload || structural ? { payload, structural } : null;
}
