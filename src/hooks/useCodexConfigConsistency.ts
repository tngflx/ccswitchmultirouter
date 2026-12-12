import i18n from "@/i18n";
import { useCallback, useEffect, useRef, useState } from "react";

import {
  codexConfigConsistencyApi,
  type CodexConfigConsistencyAction,
  type CodexConfigConsistencyReport,
  type CodexRuntimeRefreshPreflight,
  type CodexRuntimeRefreshProgress,
  type CodexRuntimeRefreshResult,
  type CodexRuntimeRefreshStage,
} from "@/lib/api/codexConfigConsistency";
import { extractErrorMessage } from "@/utils/errorUtils";
import { proxyApi } from "@/lib/api/proxy";
import { useTauriEvent } from "./useTauriEvent";

export type CodexRuntimeRefreshPhase =
  | "idle"
  | "inspecting"
  | "status"
  | "status_failed"
  | "confirm"
  | "refreshing"
  | "completed"
  | "failed";

export interface CodexRuntimeRefreshLogEntry {
  sequence: number;
  kind: "stage" | "log";
  stage: CodexRuntimeRefreshStage;
  code: string | null;
  message: string | null;
  emittedAtMs: number;
}

export interface CodexRuntimeRefreshWorkflow {
  phase: CodexRuntimeRefreshPhase;
  preflight: CodexRuntimeRefreshPreflight | null;
  progress: CodexRuntimeRefreshProgress | null;
  result: CodexRuntimeRefreshResult | null;
  error: string | null;
  rendererRetryPending?: boolean;
  logs: CodexRuntimeRefreshLogEntry[];
  lastProgressAt: number | null;
  stageStartedAt: number | null;
}

interface CodexConfigConsistencyState {
  report: CodexConfigConsistencyReport | null;
  pending: boolean;
  error: string | null;
  refresh: CodexRuntimeRefreshWorkflow;
  close: () => void;
  dismiss: () => void;
  resolve: (action: CodexConfigConsistencyAction) => Promise<void>;
  recheck: () => Promise<void>;
  openStatusPanel: () => Promise<void>;
  inspectRuntimeRefresh: () => Promise<void>;
  confirmRuntimeRefresh: () => Promise<void>;
  retryRendererCompatibility: () => Promise<void>;
  cancelRuntimeRefresh: () => void;
}

const CODEX_RUNTIME_REFRESH_STALL_TIMEOUT_MS = 30_000;
const CODEX_RUNTIME_REFRESH_LOG_LIMIT = 200;
const CODEX_CONFIG_POLL_INTERVAL_MS = 30_000;
const CODEX_HISTORY_PREFLIGHT_FALLBACK_MS = 5 * 60_000;

function emptyRuntimeRefresh(): CodexRuntimeRefreshWorkflow {
  return {
    phase: "idle",
    preflight: null,
    progress: null,
    result: null,
    error: null,
    logs: [],
    lastProgressAt: null,
    stageStartedAt: null,
  };
}

function attentionKeyForReport(
  next: CodexConfigConsistencyReport,
): string | null {
  const needsAttention =
    (next.state === "external_drift" && Boolean(next.actualFingerprint)) ||
    next.runtimeActivation?.state === "restart_required";
  return needsAttention ? reportEvidenceKey(next) : null;
}

function reportEvidenceKey(report: CodexConfigConsistencyReport): string {
  return JSON.stringify([
    report.state,
    report.reason,
    report.providerId,
    report.expectedFingerprint,
    report.actualFingerprint,
    report.runtimeActivation?.state,
    report.runtimeActivation?.appServerStartedAt,
    report.runtimeActivation?.configModifiedAt,
    report.runtimeActivation?.reason,
  ]);
}

export function useCodexConfigConsistency(): CodexConfigConsistencyState {
  const [report, setReport] = useState<CodexConfigConsistencyReport | null>(
    null,
  );
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [refresh, setRefresh] =
    useState<CodexRuntimeRefreshWorkflow>(emptyRuntimeRefresh);
  const reportRevisionRef = useRef(0);
  const pendingConfigActionRef = useRef<number | null>(null);
  const lastAttentionRef = useRef<string | null>(null);
  const seenHistoryDamageRef = useRef(new Set<string>());
  const dismissedAttentionRef = useRef<string | null>(null);
  const runtimeRefreshActiveRef = useRef(false);
  const refreshRunIdRef = useRef(0);
  const refreshStartedAtRef = useRef<number | null>(null);
  const lastProgressAtRef = useRef<number | null>(null);

  const acceptReport = useCallback((next: CodexConfigConsistencyReport) => {
    if (runtimeRefreshActiveRef.current) return;
    const attentionKey = attentionKeyForReport(next);
    if (!attentionKey) {
      reportRevisionRef.current += 1;
      lastAttentionRef.current = null;
      dismissedAttentionRef.current = null;
      setReport(null);
      setError(null);
      return;
    }
    if (dismissedAttentionRef.current === attentionKey) return;
    if (
      dismissedAttentionRef.current &&
      dismissedAttentionRef.current !== attentionKey
    ) {
      dismissedAttentionRef.current = null;
    }
    if (lastAttentionRef.current === attentionKey) return;
    reportRevisionRef.current += 1;
    lastAttentionRef.current = attentionKey;
    setError(null);
    setReport(next);
  }, []);

  useTauriEvent<CodexConfigConsistencyReport>(
    "codex-config-consistency",
    acceptReport,
  );

  useTauriEvent<CodexRuntimeRefreshProgress>(
    "codex-runtime-refresh-progress",
    (progress) => {
      if (!runtimeRefreshActiveRef.current) return;
      const receivedAt = Date.now();
      lastProgressAtRef.current = receivedAt;
      setRefresh((current) => {
        if (
          progress.sequence != null &&
          current.progress?.sequence != null &&
          progress.sequence <= current.progress.sequence
        ) {
          return current;
        }
        const kind = progress.kind ?? "stage";
        const stageChanged = current.progress?.stage !== progress.stage;
        const nextLogs =
          kind === "log"
            ? [
                ...current.logs,
                {
                  sequence: progress.sequence ?? current.logs.length + 1,
                  kind: "log" as const,
                  stage: progress.stage,
                  code: progress.code ?? null,
                  message: progress.message ?? null,
                  emittedAtMs:
                    progress.emittedAtMs && progress.emittedAtMs > 0
                      ? progress.emittedAtMs
                      : receivedAt,
                },
              ].slice(-CODEX_RUNTIME_REFRESH_LOG_LIMIT)
            : current.logs;
        return {
          ...current,
          progress,
          logs: nextLogs,
          lastProgressAt: receivedAt,
          stageStartedAt: stageChanged
            ? receivedAt
            : (current.stageStartedAt ?? receivedAt),
        };
      });
    },
  );

  useEffect(() => {
    if (refresh.phase !== "refreshing") return;
    const interval = window.setInterval(() => {
      const lastActivity =
        lastProgressAtRef.current ?? refreshStartedAtRef.current;
      if (lastActivity === null) return;
      if (Date.now() - lastActivity <= CODEX_RUNTIME_REFRESH_STALL_TIMEOUT_MS) {
        return;
      }
      refreshRunIdRef.current += 1;
      runtimeRefreshActiveRef.current = false;
      setRefresh((current) =>
        current.phase === "refreshing"
          ? {
              ...current,
              phase: "failed",
              error: i18n.t("codexRuntimeUi.stalled", {
                defaultValue:
                  "Background refresh has reported no progress for over 30 seconds and may be stalled. Go back and retry. If it still reports a running task, restart CCSM.",
              }),
            }
          : current,
      );
    }, 1000);
    return () => window.clearInterval(interval);
  }, [refresh.phase]);

  useEffect(() => {
    let active = true;
    let requestPending = false;
    let lastHistoryPreflight: { evidence: string; completedAt: number } | null =
      null;
    const inspect = async () => {
      if (runtimeRefreshActiveRef.current) return;
      if (requestPending || pendingConfigActionRef.current !== null) return;
      requestPending = true;
      const revision = reportRevisionRef.current;
      try {
        const next = await codexConfigConsistencyApi.inspect();
        if (
          !active ||
          runtimeRefreshActiveRef.current ||
          reportRevisionRef.current !== revision
        ) {
          return;
        }
        acceptReport(next);
        const configNeedsAttention =
          next.state === "external_drift" ||
          next.runtimeActivation?.state === "restart_required";
        if (configNeedsAttention) {
          lastHistoryPreflight = null;
          return;
        }
        if (runtimeRefreshActiveRef.current) return;

        // The full preflight walks Codex history. Reuse cheap config/runtime
        // evidence to schedule it, but still look for history-only changes.
        const evidence = reportEvidenceKey(next);
        if (
          lastHistoryPreflight?.evidence === evidence &&
          performance.now() - lastHistoryPreflight.completedAt <
            CODEX_HISTORY_PREFLIGHT_FALLBACK_MS
        ) {
          return;
        }
        const preflightRevision = reportRevisionRef.current;
        let preflight: CodexRuntimeRefreshPreflight;
        try {
          preflight = await codexConfigConsistencyApi.inspectRuntimeRefresh();
        } finally {
          // Failed scans must not restart on every unchanged config poll.
          lastHistoryPreflight = { evidence, completedAt: performance.now() };
        }
        if (
          !active ||
          runtimeRefreshActiveRef.current ||
          reportRevisionRef.current !== preflightRevision
        ) {
          return;
        }
        const history = preflight.paginatedHistory;
        // 只有“存在可安全修复项”时才自动弹出状态面板。被保护性跳过
        // （保持原样）的文件不是待办项：把它当作需要处理会导致每次开机都
        // 重复弹出同一个无法处理的提示。
        const historyNeedsAttention = history.affectedRolloutCount > 0;
        if (!historyNeedsAttention) return;
        const historyKey = [
          history.affectedRolloutCount,
          history.duplicateOrdinalCount,
          history.rotatedThreadCount,
          history.rotatedSegmentCount,
        ].join(":");
        if (seenHistoryDamageRef.current.has(historyKey)) return;
        seenHistoryDamageRef.current.add(historyKey);
        runtimeRefreshActiveRef.current = true;
        setReport(next);
        setRefresh({
          phase: "status",
          preflight,
          progress: null,
          result: null,
          error: null,
          logs: [],
          lastProgressAt: null,
          stageStartedAt: null,
        });
      } catch (cause) {
        if (active) console.debug("[CodexConsistency] inspect failed", cause);
      } finally {
        requestPending = false;
      }
    };
    void inspect();
    const interval = window.setInterval(
      () => void inspect(),
      CODEX_CONFIG_POLL_INTERVAL_MS,
    );
    return () => {
      active = false;
      reportRevisionRef.current += 1;
      refreshRunIdRef.current += 1;
      runtimeRefreshActiveRef.current = false;
      window.clearInterval(interval);
    };
  }, [acceptReport]);

  const close = useCallback(() => {
    reportRevisionRef.current += 1;
    refreshRunIdRef.current += 1;
    runtimeRefreshActiveRef.current = false;
    setRefresh(emptyRuntimeRefresh());
    setReport(null);
    setError(null);
  }, []);

  const dismiss = useCallback(() => {
    if (report) {
      const attentionKey = attentionKeyForReport(report);
      if (attentionKey) dismissedAttentionRef.current = attentionKey;
    }
    close();
  }, [close, report]);

  const beginConfigAction = useCallback(() => {
    const revision = ++reportRevisionRef.current;
    pendingConfigActionRef.current = revision;
    setPending(true);
    setError(null);
    return revision;
  }, []);

  const finishConfigAction = useCallback((revision: number) => {
    if (pendingConfigActionRef.current !== revision) return;
    pendingConfigActionRef.current = null;
    setPending(false);
  }, []);

  const recheck = useCallback(async () => {
    const revision = beginConfigAction();
    try {
      const next = await codexConfigConsistencyApi.inspect(true);
      if (reportRevisionRef.current !== revision) return;
      if (
        next.state === "external_drift" ||
        next.runtimeActivation?.state === "restart_required"
      ) {
        setReport(next);
      } else {
        close();
      }
    } catch (cause) {
      if (reportRevisionRef.current !== revision) return;
      setError(
        extractErrorMessage(cause) ||
          i18n.t("codexRuntimeUi.configCheckFailed", {
            defaultValue: "Codex configuration check failed",
          }),
      );
    } finally {
      finishConfigAction(revision);
    }
  }, [beginConfigAction, close, finishConfigAction]);

  const resolve = useCallback(
    async (action: CodexConfigConsistencyAction) => {
      if (!report) return;
      if (action === "later") {
        // Dismiss first. Persisting the acknowledgement is best effort: a
        // missing runtime fingerprint or a transient backend failure must not
        // trap the user in a modal that has no recovery path.
        const currentReport = report;
        const attentionKey = attentionKeyForReport(currentReport);
        if (attentionKey) dismissedAttentionRef.current = attentionKey;
        close();
        if (!currentReport.actualFingerprint) return;
        const revision = beginConfigAction();
        try {
          await codexConfigConsistencyApi.resolve(currentReport, action);
        } catch (cause) {
          console.debug("[CodexConsistency] defer failed", cause);
        } finally {
          finishConfigAction(revision);
        }
        return;
      }
      if (!report.actualFingerprint) return;
      const revision = beginConfigAction();
      try {
        const next = await codexConfigConsistencyApi.resolve(report, action);
        if (reportRevisionRef.current !== revision) return;
        if (
          next.state === "external_drift" ||
          next.runtimeActivation?.state === "restart_required"
        ) {
          setReport(next);
        } else {
          close();
        }
      } catch (cause) {
        if (reportRevisionRef.current !== revision) return;
        const message = extractErrorMessage(cause);
        if (message.endsWith("codex_config_consistency_stale_fingerprint")) {
          await recheck();
          return;
        }
        setError(
          message ||
            i18n.t("codexRuntimeUi.configFailed", {
              defaultValue: "Codex configuration processing failed",
            }),
        );
      } finally {
        finishConfigAction(revision);
      }
    },
    [beginConfigAction, close, finishConfigAction, recheck, report],
  );

  const inspectRuntimeRefresh = useCallback(async () => {
    const runId = ++refreshRunIdRef.current;
    runtimeRefreshActiveRef.current = true;
    setRefresh({
      phase: "inspecting",
      preflight: null,
      progress: null,
      result: null,
      error: null,
      logs: [],
      lastProgressAt: null,
      stageStartedAt: null,
    });
    try {
      const preflight = await codexConfigConsistencyApi.inspectRuntimeRefresh();
      if (refreshRunIdRef.current !== runId) return;
      if (!preflight.supported || !preflight.canRefresh) {
        setRefresh({
          phase: "failed",
          preflight,
          progress: null,
          result: null,
          error: preflight.supported
            ? i18n.t("codexRuntimeUi.launcherMissing", {
                defaultValue: "No usable Codex Desktop launcher was found",
              })
            : i18n.t("codexRuntimeUi.unsupported", {
                defaultValue:
                  "Automatic Codex status refresh is not supported on this platform",
              }),
          logs: [],
          lastProgressAt: null,
          stageStartedAt: null,
        });
        return;
      }
      setRefresh({
        phase: "confirm",
        preflight,
        progress: null,
        result: null,
        error: null,
        logs: [],
        lastProgressAt: null,
        stageStartedAt: null,
      });
    } catch (cause) {
      if (refreshRunIdRef.current !== runId) return;
      setRefresh({
        phase: "failed",
        preflight: null,
        progress: null,
        result: null,
        error:
          extractErrorMessage(cause) ||
          i18n.t("codexRuntimeUi.runtimeCheckFailed", {
            defaultValue: "Codex runtime status check failed",
          }),
        logs: [],
        lastProgressAt: null,
        stageStartedAt: null,
      });
    }
  }, []);

  const openStatusPanel = useCallback(async () => {
    const runId = ++refreshRunIdRef.current;
    runtimeRefreshActiveRef.current = true;
    setRefresh({
      phase: "inspecting",
      preflight: null,
      progress: null,
      result: null,
      error: null,
      logs: [],
      lastProgressAt: null,
      stageStartedAt: null,
    });
    setError(null);
    try {
      const [nextReport, preflight] = await Promise.all([
        codexConfigConsistencyApi.inspect(true),
        codexConfigConsistencyApi.inspectRuntimeRefresh(),
      ]);
      if (refreshRunIdRef.current !== runId) return;
      setReport(nextReport);
      setRefresh({
        phase: "status",
        preflight,
        progress: null,
        result: null,
        error: null,
        logs: [],
        lastProgressAt: null,
        stageStartedAt: null,
      });
    } catch {
      if (refreshRunIdRef.current !== runId) return;
      setRefresh({
        phase: "status_failed",
        preflight: null,
        progress: null,
        result: null,
        // Unexpected backend errors can include raw configuration snippets.
        error: i18n.t("codexRuntimeUi.statusCheckFailed", {
          defaultValue: "Codex status check failed",
        }),
        logs: [],
        lastProgressAt: null,
        stageStartedAt: null,
      });
    }
  }, []);

  const confirmRuntimeRefresh = useCallback(async () => {
    const preflight = refresh.preflight;
    if (!preflight || refresh.phase !== "confirm") return;
    const runId = refreshRunIdRef.current + 1;
    refreshRunIdRef.current = runId;
    const startedAt = Date.now();
    refreshStartedAtRef.current = startedAt;
    lastProgressAtRef.current = startedAt;
    runtimeRefreshActiveRef.current = true;
    setRefresh((current) => ({
      ...current,
      phase: "refreshing",
      progress: null,
      result: null,
      error: null,
      logs: [],
      lastProgressAt: startedAt,
      stageStartedAt: null,
    }));
    try {
      const result = await codexConfigConsistencyApi.refreshRuntimeState(
        preflight.snapshotToken,
      );
      if (refreshRunIdRef.current !== runId) return;
      setRefresh((current) => ({
        ...current,
        phase: "completed",
        progress: { stage: "completed" },
        result,
        error: null,
      }));
    } catch (cause) {
      if (refreshRunIdRef.current !== runId) return;
      setRefresh((current) => ({
        ...current,
        phase: "failed",
        error:
          extractErrorMessage(cause) ||
          i18n.t("codexRuntimeUi.refreshFailed", {
            defaultValue: "Codex status refresh failed",
          }),
      }));
    }
  }, [refresh.phase, refresh.preflight]);

  const cancelRuntimeRefresh = useCallback(() => {
    const completed = refresh.phase === "completed";
    refreshRunIdRef.current += 1;
    runtimeRefreshActiveRef.current = false;
    setRefresh(emptyRuntimeRefresh());
    if (completed) close();
  }, [close, refresh.phase]);

  const retryRendererCompatibility = useCallback(async () => {
    if (!refresh.result) return;
    const runId = ++refreshRunIdRef.current;
    setRefresh((current) => ({
      ...current,
      rendererRetryPending: true,
    }));
    try {
      const retry = await proxyApi.unlockCodexModelPicker();
      if (refreshRunIdRef.current !== runId) return;
      const ready = Boolean(
        retry.injected &&
        retry.allProviderHistoryPatched &&
        retry.historyRefreshRequested,
      );
      setRefresh((current) => ({
        ...current,
        rendererRetryPending: false,
        result: current.result
          ? {
              ...current.result,
              outcome: ready ? "completed" : "completed_with_warnings",
              rendererCompatibilityStatus: ready ? "ready" : "warning",
              rendererCompatibilityMessage: ready ? null : retry.message,
            }
          : null,
      }));
    } catch (cause) {
      if (refreshRunIdRef.current !== runId) return;
      setRefresh((current) => ({
        ...current,
        rendererRetryPending: false,
        result: current.result
          ? {
              ...current.result,
              outcome: "completed_with_warnings",
              rendererCompatibilityStatus: "warning",
              rendererCompatibilityMessage:
                extractErrorMessage(cause) ||
                i18n.t("codexRuntimeUi.historyRetryFailed", {
                  defaultValue:
                    "Codex history-query compatibility retry failed",
                }),
            }
          : null,
      }));
    }
  }, [refresh.result]);

  return {
    report,
    pending,
    error,
    refresh,
    close,
    dismiss,
    resolve,
    recheck,
    openStatusPanel,
    inspectRuntimeRefresh,
    confirmRuntimeRefresh,
    retryRendererCompatibility,
    cancelRuntimeRefresh,
  };
}
