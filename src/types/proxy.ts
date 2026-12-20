import type { SessionMessage } from "@/types";

export interface ProxyConfig {
  listen_address: string;
  listen_port: number;
  max_retries: number;
  request_timeout: number;
  enable_logging: boolean;
  live_takeover_active?: boolean;
  // 超时配置
  streaming_first_byte_timeout: number;
  streaming_idle_timeout: number;
  non_streaming_timeout: number;
}

export interface ProxyStatus {
  running: boolean;
  address: string;
  port: number;
  active_connections: number;
  total_requests: number;
  success_requests: number;
  failed_requests: number;
  success_rate: number;
  uptime_seconds: number;
  current_provider: string | null;
  current_provider_id: string | null;
  last_request_at: string | null;
  last_error: string | null;
  failover_count: number;
  active_targets?: ActiveTarget[];
}

export interface ActiveTarget {
  app_type: string;
  provider_name: string;
  provider_id: string;
}

export interface ProxyServerInfo {
  address: string;
  port: number;
  started_at: string;
}

export interface ProxyTakeoverStatus {
  claude: boolean;
  "claude-desktop"?: boolean;
  codex: boolean;
  gemini: boolean;
  grokbuild: boolean;
  opencode: boolean;
  openclaw: boolean;
  hermes: boolean;
}

export type RequestOptimizationMode = "off" | "diagnose" | "safe";
export type RequestHealthReviewMode =
  "off" | "first_large_request" | "sustained_growth";

export interface RequestHealthConfig {
  enabled: boolean;
  optimizationMode: RequestOptimizationMode;
  largeRequestThresholdBytes: number;
  maxCodexInputTokens: number;
  reviewTimeoutSeconds: number;
  reviewMode: RequestHealthReviewMode;
  summarizeAndRestartEnabled: boolean;
  windowsNotificationsEnabled: boolean;
  windowsNotificationSnoozeHours: number;
  windowsNotificationsSnoozedUntilMs: number | null;
}

export interface RequestHealthFinding {
  code: string;
  severity: string;
  count: number;
  detail: string;
}

export interface RequestHealthBreakdown {
  category: string;
  itemCount: number;
  bytes: number;
}

export interface RequestHealthDiagnostic {
  generatedAt: string;
  traceId: string | null;
  sessionId: string;
  appType: string;
  providerId: string;
  providerName: string;
  model: string;
  endpoint: string;
  clientRequestBytes: number;
  originalBytes: number;
  optimizedBytes: number;
  bytesRemoved: number;
  thresholdBytes: number;
  thresholdExceeded: boolean;
  estimatedInputTokens: number;
  maxInputTokens: number;
  tokenLimitExceeded: boolean;
  blocked: boolean;
  reviewAction?: string;
  itemCount: number;
  largestItemBytes: number;
  largestItemCategory: string | null;
  mediaBytes: number;
  mediaItems: number;
  mediaDominated: boolean;
  dominantCategory: string | null;
  recommendedAction: string;
  optimizationMode: RequestOptimizationMode;
  optimizationApplied: boolean;
  compactionRequest: boolean;
  compactionRecommended: boolean;
  sessionClientProvided: boolean;
  actualInputTokens?: number;
  cachedInputTokens?: number;
  freshInputTokens?: number;
  cacheHitRatio?: number;
  anomaly?: RequestHealthFinding;
  findings: RequestHealthFinding[];
  breakdown: RequestHealthBreakdown[];
}

export interface RequestHealthSnapshot {
  config: RequestHealthConfig;
  diagnostics: RequestHealthDiagnostic[];
  contract?: OpenAIResponsesContractStatus;
}

export interface RequestHealthThroughputWindow {
  sampleCount: number;
  outputTokensPerSecondP50: number | null;
  outputTokensPerSecondMax: number | null;
  ttftP50Ms: number | null;
  ttftP95Ms: number | null;
  inputTokensP50: number | null;
}

export interface RequestHealthThroughputSignals {
  rateLimited: number;
  upstreamUnavailable: number;
  streamInterrupted: number;
  localQueue?: number;
  protocolMismatch?: number;
}

export interface RequestHealthThroughputCohort {
  scope: {
    appType: string;
    providerId: string | null;
    providerName: string | null;
    model: string | null;
    openAiOfficial: boolean;
  };
  current: RequestHealthThroughputWindow;
  baseline: RequestHealthThroughputWindow;
  week: RequestHealthThroughputWindow;
  signals: {
    current: RequestHealthThroughputSignals;
    baseline: RequestHealthThroughputSignals;
  };
  comparison: {
    baselineRatio: number | null;
    weekRatio: number | null;
    slowdownPercent: number | null;
    status: "insufficient_data" | "within_baseline" | "slower";
  };
}

export type ThroughputMinutes = 1 | 60;

export interface RequestHealthThroughputMetrics {
  currentMinutes: ThroughputMinutes;
  baselineHours: number;
  weekHours: number;
  scanLimit: number;
  minimumSamples: number;
  slowdownThresholdPercent: number;
  minimumOutputTokens: number;
  minimumOutputDurationMs: number;
  coverage: Record<
    "current" | "baseline" | "week",
    { scannedRows: number; sampleCapped: boolean }
  >;
  cohorts: RequestHealthThroughputCohort[];
}

export type RequestHealthAgentScope = "all" | "main" | "subagent";

export interface RequestHealthCohort {
  requestCount: number;
  successfulRequests: number;
  failedRequests: number;
  rateLimited: number;
  capacityErrors: number;
  localQueue?: number;
  latencyP95Ms: number | null;
  firstTokenP95Ms: number | null;
}

export interface RequestHealthCohorts {
  main: RequestHealthCohort;
  subAgent: RequestHealthCohort;
  unknown?: RequestHealthCohort;
}

export interface RequestRuntimeCohort {
  requests: number | null;
  attemptedRequests?: number | null;
  upstreamAttempts?: number | null;
  replayBytes?: number | null;
  upstreamSuccesses: number | null;
  upstream429s: number | null;
  upstreamResponses?: number | null;
  capacityEvents: number | null;
  admissionObservedRequests: number | null;
  queueWaitP95Ms: number | null;
  admissionAcquisitions?: number | null;
  admissionReacquisitions: number | null;
}

export interface RequestRuntimeSnapshot {
  capturedAt: string;
  startedAt: string;
  retainedRequests: number;
  limit: number;
  sampleCapped: boolean;
  diagnosticsEnabled: boolean;
  cohorts: {
    main: RequestRuntimeCohort;
    subAgent: RequestRuntimeCohort;
    unknown: RequestRuntimeCohort;
  };
}

export interface RequestContextIntegrity {
  observedRequests?: number;
  usableRequests?: number;
  usageUnavailable?: number;
  missingInputTokens?: number;
  cacheTokenViolations?: number;
  semanticsCounts?: Record<string, number>;
  markedChildren?: number;
  scopeObservedRequests?: number | null;
  ownThreadRequests?: number | null;
  legacyScopeRequests?: number | null;
  missingOrAmbiguousRequests?: number | null;
  historyObservedRequests?: number | null;
  restoredItems?: number | null;
  enrichedItems?: number | null;
  duplicateObservedRequests?: number | null;
  exactDuplicatesDropped?: number | null;
  taskObservedRequests?: number | null;
  tasksForwarded?: number | null;
}

/** Sanitized tripwire hit: category bits only, never detected text. */
export interface SuspiciousInstructionActivity {
  timestamp: string;
  providerId: string;
  model: string;
  flags: number;
}

export type CockpitEffortWindow = 24 | 168;

export interface CockpitEffortRow {
  requestedEffort: string | null;
  forwardedEffort: string | null;
  forwardedThinking?:
    | { mode: "enabled"; budgetTokens: number | null }
    | { mode: "disabled" | "adaptive" }
    | null;
  isSubagent: boolean;
  requests: number;
  successfulRequests: number;
  pricedRequests: number;
  meanCostUsd: number | null;
  p95LatencyMs: number | null;
  p95FirstVisibleMs: number | null;
  firstVisibleSamples: number;
  medianVisibleTokensPerSecond: number | null;
  visibleSpeedSamples: number;
  medianReasoningTokens: number | null;
  reasoningTokenSamples: number;
}

export interface CockpitEffortCohort {
  providerId: string;
  providerName: string | null;
  model: string;
  protocol: string;
  serviceTier: string | null;
  rows: CockpitEffortRow[];
}

export interface CockpitEffortReport {
  windowHours: CockpitEffortWindow;
  sampledRequests: number;
  sampleCapped: boolean;
  cohorts: CockpitEffortCohort[];
}

export type OpenAIComponentStatus =
  "operational" | "degraded" | "outage" | "maintenance" | "unknown";

export interface RequestHealthOpenAIIncident {
  id: string;
  title: string;
  reportedAt: string;
  resolvedAt: string | null;
  status:
    "investigating" | "identified" | "monitoring" | "resolved" | "unknown";
}

export interface RequestHealthOpenAIStatus {
  checkedAt: string;
  sourceAvailable: boolean;
  codexApi: OpenAIComponentStatus;
  responses: OpenAIComponentStatus;
  incidentHistoryCheckedAt: string;
  incidentHistoryAvailable: boolean;
  incidents: RequestHealthOpenAIIncident[];
}

export interface RequestHealthOverview {
  capturedAt: string;
  runtime?: RequestRuntimeSnapshot;
  contextIntegrity?: RequestContextIntegrity;
  throughput?: RequestHealthThroughputMetrics | null;
  requestLog: {
    loggingEnabled: boolean | null;
    metrics: {
      windowHours: number;
      scanLimit: number;
      sampleCapped: boolean;
      logged: number;
      hourlyLogged?: number[];
      usageUnavailable?: number;
      failed: number;
      rateLimited: number;
      localQueue?: number;
      capacityErrors?: number;
      serverErrors: number;
      latencyP95Ms: number | null;
      firstTokenP95Ms: number | null;
      cohorts?: RequestHealthCohorts;
      recentFailures: {
        requestId: string | null;
        sessionId?: string | null;
        sessionTitle?: string | null;
        providerId?: string | null;
        providerName?: string | null;
        model?: string | null;
        requestModel?: string | null;
        category?: string;
        failureSource?:
          "upstream_sse" | "upstream_http" | "transport" | "proxy";
        failureCode?: string;
        upstreamStatus?: number;
        traceId?: string;
        error?: string | null;
        appType: string;
        at: string;
        statusCode: number;
        recordedError: boolean;
        streaming: boolean;
        latencyMs: number;
        firstTokenMs?: number | null;
        durationMs?: number | null;
        inputTokens?: number | null;
        outputTokens?: number | null;
      }[];
    } | null;
  };
  admission?: {
    routes: number;
    active: number;
    effectiveLimit: number;
    ceiling: number;
    waiting: number;
    oldestWaitMs: number | null;
    waitBudgetMs: number;
    nearTimeout: boolean;
    coolingRoutes: number;
    maxCooldownRemainingMs: number | null;
    probeUps: number;
    capacityDowngrades: number;
  } | null;
  retries: {
    streamScheduled: number;
    streamDispatched: number;
    streamExhausted: number;
    transportRetries: number;
    latestAt: string | null;
  } | null;
  lifecycle: {
    history: {
      starts: number;
      runtimeReady: number;
      uncleanExits: number;
      forcedExits: number;
      latestStartAt: string | null;
      latestReadyAt: string | null;
      latestStartupMs: number | null;
      recentEvents: {
        at: string;
        kind:
          | "startup"
          | "runtime_ready"
          | "unclean_exit"
          | "forced_exit"
          | "panic";
        durationMs: number | null;
      }[];
      oldestAt: string | null;
      historyTruncated: boolean;
    } | null;
    recovery: {
      owner: "rust" | "pnpm-dev";
      enabled: boolean;
      restartAttempts: number | null;
      windowMinutes: number;
    };
  };
}

export type OpenAIResponsesContractStatusKind =
  "not_checked" | "up_to_date" | "drift_detected" | "check_failed";

export interface OpenAIContractDeclarationChanges {
  addedCount: number;
  removedCount: number;
  added: string[];
  removed: string[];
}

export interface OpenAIResponsesContractStatus {
  version: number;
  source: string;
  verifiedAt: string;
  coverage: string;
  declarationsSha256: string;
  status: OpenAIResponsesContractStatusKind;
  checkedAt: string | null;
  latestCheckFailure?: { checkedAt: string; error: string };
  changedSections: string[];
  declarationChanges?: OpenAIContractDeclarationChanges;
  error: string | null;
}

export type CodexDiagnosticStatus = "pass" | "warn" | "fail" | "info";

export interface CodexDiagnosticCheck {
  id: string;
  label: string;
  status: CodexDiagnosticStatus;
  detail: string;
  evidence: string[];
}

export interface CodexLiveConfigDiagnostics {
  path: string;
  exists: boolean;
  configModifiedAt: string | null;
  parseError: string | null;
  modelProvider: string | null;
  activeBaseUrl: string | null;
  openaiBaseUrl: string | null;
  providerBaseUrl: string | null;
  supportsWebsockets: boolean | null;
  wireApi: string | null;
  modelCatalogJson: string | null;
  modelCatalogPath: string | null;
  modelCatalogModifiedAt: string | null;
  modelCatalogModelCount: number | null;
  modelCatalogFirstModels: string[] | null;
  spawnAgentVisibleModelLimit: number;
  spawnAgentMissingPriorityModels: string[];
  usesBuiltinOpenAIWithLocalBase: boolean;
  pointsToLocalProxy: boolean;
}

export interface CodexAppServerProcessDiagnostics {
  pid: number;
  name: string | null;
  executablePath: string | null;
  commandLine: string | null;
  startedAt: string | null;
  isAppServer: boolean;
}

export interface CodexDesktopRuntimeDiagnostics {
  running: boolean;
  appServerRunning: boolean;
  remoteDebuggingEnabled: boolean;
  remoteDebuggingPort: number | null;
  modelPickerPatchable: boolean;
  processCount: number;
  appServerCount: number;
  processes: CodexAppServerProcessDiagnostics[];
  newestAppServerStartedAt: string | null;
  mayHaveStaleModelCatalog: boolean;
  staleReason: string | null;
  detectionError: string | null;
}

export interface CodexRouterLogEvent {
  timestamp: string;
  event: string;
  routeId: string | null;
  model: string | null;
  provider: string | null;
  outerProvider: string | null;
  effectiveProvider: string | null;
  endpoint: string | null;
  effectiveEndpoint: string | null;
  upstreamUrl: string | null;
  actualProtocol: string | null;
  responsesToChat: boolean | null;
  responsesToMessages: boolean | null;
  tool: string | null;
  status: string | null;
  error: string | null;
  reason: string | null;
  line: string;
}

export interface CodexRouterLogDiagnostics {
  path: string;
  exists: boolean;
  totalScanned: number;
  matchedScanned: number;
  hasRecentRequest: boolean;
  latestRequestAt: string | null;
  latestError: string | null;
  latestHostedToolWarning: string | null;
  recentEvents: CodexRouterLogEvent[];
}

export type StreamRetryActivityEvent =
  | "retry_scheduled"
  | "reconnected"
  | "reconnect_failed"
  | "retries_exhausted"
  | string;

export interface StreamRetryActivity {
  timestamp: string;
  stage: string;
  event: StreamRetryActivityEvent;
  attempt: number;
  maxAttempts: number | null;
  sessionId: string;
  model: string;
  providerId: string;
  reasonClass: string | null;
  retryAfterSeconds?: number;
}

export interface CodexBulkRecoveryCounts {
  detectedCount: number;
  loadableCount: number;
  readyCount: number;
}

export type CodexModelPickerReadiness =
  "ready" | "pending" | "error" | "mismatch" | "unverified" | "not_required";

/** Counts from the current renderer observation, never a readiness certificate. */
export interface CodexModelPickerDiagnosticsCounts {
  pickerObserverCount: number;
  successObserverCount: number;
  errorObserverCount: number;
  pendingObserverCount: number;
  unsupportedObserverCount: number;
  unreadableObserverCount: number;
  nativeVisibilityUnverifiedObserverCount: number;
  // Older native builds may omit Boolean control telemetry.
  booleanControlUnverifiedModelCount?: number;
  booleanControlReadyModelCount?: number;
  booleanControlNotObservedModelCount?: number;
  effortMismatchCount: number;
  flagMismatchCount: number;
  missingMaxModelCount: number;
  missingUltraModelCount: number;
  selectedMaxModelCount: number;
  selectedUltraModelCount: number;
}

export interface CodexGuardianStatus {
  active: boolean;
  codexRunning: boolean;
  cdpAvailable: boolean;
  desktopConnectionState?:
    "closed" | "connecting" | "connected" | "unconfirmed" | "noListener";
  injectedTargetCount: number;
  injected: boolean;
  // A running older native build may only report installation currentness.
  // Missing readiness evidence must never be treated as picker-ready.
  pickerReadyTargetCount?: number;
  pickerStatus?: CodexModelPickerReadiness;
  pickerDiagnostics?: CodexModelPickerDiagnosticsCounts | null;
  composerEffortOptions?: {
    model: string;
    // Efforts with an unlocked row in the mounted composer.
    efforts: string[];
    catalogDeclaresMax: boolean;
  } | null;
  // Only allowlisted, localized reason codes are displayed by the renderer.
  pickerVerificationIssues?: string[];
  lastEvent: string;
  message: string;
}
export interface CodexModelPickerUnlockResult {
  attemptedPorts: number[];
  debugPort: number | null;
  targetId: string | null;
  targetTitle: string | null;
  targetUrl: string | null;
  modelCount: number;
  modelNames: string[];
  injected: boolean;
  launched: boolean;
  codexExecutable: string | null;
  historySyncRequested?: boolean;
  historyCatalogComplete?: boolean | null;
  historyCatalogCount?: number | null;
  allProviderHistoryPatched?: boolean;
  historyRefreshRequested?: boolean;
  message: string;
}

export interface CodexRouteSummary {
  id: string | null;
  label: string | null;
  enabled: boolean;
  targetProviderId: string | null;
  targetProviderName: string | null;
  targetExists: boolean;
  apiFormat: string | null;
  baseUrl: string | null;
  configuredProtocol: string | null;
  configuredProtocolSource: string | null;
  configuredProtocolDetail: string | null;
  models: string[];
  prefixes: string[];
}

export interface CodexRoutePlanDiagnostics {
  providerId: string | null;
  providerName: string | null;
  exists: boolean;
  routingEnabled: boolean;
  routeCount: number;
  enabledRouteCount: number;
  defaultRouteId: string | null;
  routeSummaries: CodexRouteSummary[];
}

export interface CodexMultiRouterDiagnostics {
  generatedAt: string;
  ready: boolean;
  nextAction: string;
  blockingIssues: string[];
  warnings: string[];
  checks: CodexDiagnosticCheck[];
  proxyStatus: ProxyStatus;
  takeover: ProxyTakeoverStatus;
  liveConfig: CodexLiveConfigDiagnostics;
  desktopRuntime: CodexDesktopRuntimeDiagnostics;
  routerLog: CodexRouterLogDiagnostics;
  routePlan: CodexRoutePlanDiagnostics;
}

export interface CodexHistoryProviderBucketSyncOutcome {
  sourceProviderIds: string[];
  migratedJsonlFiles: number;
  migratedStateRows: number;
  skippedReason: string | null;
}

export interface CodexHistoryVisibilityRepairOptions {
  dryRun: boolean;
  codexHome?: string | null;
  stateDbPath?: string | null;
  projectPath?: string | null;
  sessionIds?: string[] | null;
  targetProvider?: string | null;
  count?: number | null;
  windowLimit?: number | null;
  balanceRecentWindow?: boolean | null;
  maxPerProject?: number | null;
  maxTotal?: number | null;
  sourceFilter?: string | null;
  includeArchived?: boolean | null;
  includeSubagents?: boolean | null;
  skipProviderBucketSync?: boolean | null;
}

export interface CodexHistoryVisibilityRepairOutcome {
  dryRun: boolean;
  codexHome: string;
  stateDbPath: string | null;
  activeDbKind: string | null;
  liveConfigModelProvider: string | null;
  targetProvider: string;
  sourceProviderIds: string[];
  sqliteThreads: number;
  rolloutThreadsDiscovered: number;
  threadRowsToInsert: number;
  threadRowsInserted: number;
  prefixDuplicateRowsToRemove: number;
  prefixDuplicateRowsRemoved: number;
  internalTranscriptRowsToRemove: number;
  internalTranscriptRowsRemoved: number;
  threadMetadataRowsToRebuild: number;
  threadMetadataRowsRebuilt: number;
  backfillStateToUpdate: boolean;
  backfillStateUpdated: boolean;
  providerRowsToUpdate: number;
  providerRowsUpdated: number;
  rolloutFirstLinesToUpdate: number;
  rolloutFirstLinesUpdated: number;
  paginatedRolloutProviderUpdatesSkipped: number;
  userEventRowsToUpdate: number;
  userEventRowsUpdated: number;
  visibleCandidateRows: number;
  sessionIndexMissingToAppend: number;
  sessionIndexAppended: number;
  sessionIndexDuplicateRowsToRemove: number;
  sessionIndexDuplicateRowsRemoved: number;
  projectRows: number;
  focusSelectedCount: number;
  balancedRecentWindowEnabled: boolean;
  balancedRecentWindowRows: number;
  balancedRecentWindowProjects: number;
  maxPerProject: number;
  maxTotal: number;
  sourceFilter: string | null;
  sqliteFocusRowsToUpdate: number;
  sqliteFocusRowsUpdated: number;
  sessionIndexTitlesToUpdate: number;
  sessionIndexTitlesUpdated: number;
  sessionIndexRowsToMove: number;
  sessionIndexRowsMoved: number;
  workspaceHintsToFix: number;
  workspaceHintsFixed: number;
  projectlessIdsToRemove: number;
  projectlessIdsRemoved: number;
  savedWorkspaceRootsToAdd: number;
  savedWorkspaceRootsAdded: number;
  rolloutMtimesToTouch: number;
  rolloutMtimesTouched: number;
  visibleProjectRowsInWindowBefore: number;
  backupDir: string | null;
  skippedReason: string | null;
}

export interface CodexHistorySessionListOptions {
  codexHome?: string | null;
  stateDbPath?: string | null;
  projectPath?: string | null;
  provider?: string | null;
  sourceFilter?: string | null;
  query?: string | null;
  limit?: number | null;
  includeArchived?: boolean | null;
  includeSubagents?: boolean | null;
  skipRolloutMetadataScan?: boolean | null;
  forceRolloutMetadataScan?: boolean | null;
}

export interface CodexHistoryValueCount {
  value: string | null;
  count: number;
}

export interface CodexHistorySessionSummary {
  id: string;
  title: string;
  cwd: string | null;
  model: string | null;
  modelProvider: string | null;
  source: string | null;
  threadSource: string | null;
  archived: boolean;
  hasUserEvent: boolean;
  updatedAtMs: number;
  updatedAt: string | null;
  rolloutPath: string | null;
}

export interface CodexHistorySessionListOutcome {
  codexHome: string;
  stateDbPath: string | null;
  activeDbKind: string | null;
  liveConfigModelProvider: string | null;
  targetProviderCandidates: string[];
  sourceCounts: CodexHistoryValueCount[];
  providerCounts: CodexHistoryValueCount[];
  totalMatched: number;
  items: CodexHistorySessionSummary[];
  skippedReason: string | null;
}

export interface CodexHistorySessionDetailOptions {
  codexHome?: string | null;
  stateDbPath?: string | null;
  sessionId: string;
}

export interface CodexHistorySessionDetailOutcome {
  codexHome: string;
  stateDbPath: string | null;
  activeDbKind: string | null;
  session: CodexHistorySessionSummary | null;
  messages: SessionMessage[];
  rolloutPath: string | null;
  skippedReason: string | null;
}

export interface ProviderHealth {
  provider_id: string;
  is_healthy: boolean;
  consecutive_failures: number;
}

// 熔断器相关类型
export interface CircuitBreakerConfig {
  failureThreshold: number;
  successThreshold: number;
  timeoutSeconds: number;
  errorRateThreshold: number;
  minRequests: number;
}

export type CircuitState = "closed" | "open" | "half_open";

export interface CircuitBreakerStats {
  state: CircuitState;
  consecutiveFailures: number;
  consecutiveSuccesses: number;
  totalRequests: number;
  failedRequests: number;
}

// 供应商健康状态枚举
export enum ProviderHealthStatus {
  Healthy = "healthy",
  Degraded = "degraded",
  Failed = "failed",
  Unknown = "unknown",
}

// 扩展 ProviderHealth 以包含前端计算的状态
export interface ProviderHealthWithStatus extends ProviderHealth {
  status: ProviderHealthStatus;
  circuitState?: CircuitState;
}

export interface ProxyUsageRecord {
  provider_id: string;
  app_type: string;
  endpoint: string;
  request_tokens: number | null;
  response_tokens: number | null;
  status_code: number;
  latency_ms: number;
  error: string | null;
  timestamp: string;
}

// 故障转移队列条目
export interface FailoverQueueItem {
  providerId: string;
  providerName: string;
  providerNotes?: string;
  sortIndex?: number;
}

// 全局代理配置（统一字段，三行镜像）
export interface GlobalProxyConfig {
  proxyEnabled: boolean;
  listenAddress: string;
  listenPort: number;
  enableLogging: boolean;
  codexRespectSystemProxy?: boolean;
}

// 应用级代理配置（每个 app 独立）
export interface AppProxyConfig {
  appType: string;
  enabled: boolean;
  autoFailoverEnabled: boolean;
  capacityRetryEnabled: boolean;
  maxRetries: number;
  streamingFirstByteTimeout: number;
  streamingIdleTimeout: number;
  nonStreamingTimeout: number;
  circuitFailureThreshold: number;
  circuitSuccessThreshold: number;
  circuitTimeoutSeconds: number;
  circuitErrorRateThreshold: number;
  circuitMinRequests: number;
}

export interface ExternalOpenAIAPIProfile {
  enabled: boolean;
  backendType: "provider" | "codex_router_route";
  appType?: string | null;
  providerId?: string | null;
  routeId?: string | null;
  defaultModel?: string | null;
  listenAddress: string;
  listenPort: number;
  apiKeyPrefix?: string | null;
  hasApiKey: boolean;
  apiKeys: ExternalOpenAIAPIKey[];
}

export interface ExternalOpenAIAPIKey {
  id: string;
  prefix: string;
  createdAt: number;
  apiKey?: string | null;
  legacy: boolean;
}

export interface ExternalOpenAIAPIProfileUpdate {
  enabled: boolean;
  backendType: "provider" | "codex_router_route";
  appType?: string | null;
  providerId?: string | null;
  routeId?: string | null;
  defaultModel?: string | null;
  listenAddress?: string | null;
  listenPort?: number | null;
}

export interface GeneratedExternalOpenAIAPIKey {
  profile: ExternalOpenAIAPIProfile;
  apiKey: string;
  key: ExternalOpenAIAPIKey;
}

export interface ExternalOpenAIAPIBackendOption {
  key: string;
  backendType: "provider" | "codex_router_route";
  appType: string;
  providerId: string;
  routeId?: string | null;
  label: string;
  description: string;
  models: string[];
  isManagedOAuth: boolean;
  available: boolean;
  error?: string | null;
}

export interface ExternalOpenAIAPIRuntimeStatus {
  profile: ExternalOpenAIAPIProfile;
  selectedBackend?: ExternalOpenAIAPIBackendOption | null;
  backendOptions: ExternalOpenAIAPIBackendOption[];
  effectiveModel?: string | null;
  ready: boolean;
  issues: string[];
}
