import { useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { HardDrive, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { Switch } from "@/components/ui/switch";
import {
  codexStorageHygieneApi,
  type CodexStorageHygieneStatus,
} from "@/lib/api/codexStorageHygiene";
import { copyText } from "@/lib/clipboard";
import type { CodexAgentActivityQuery } from "./CodexAgentActivityCards";

const statusKey = ["codex-storage-hygiene-status"] as const;

function formatBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.min(
    units.length - 1,
    Math.floor(Math.log(value) / Math.log(1024)),
  );
  return `${(value / 1024 ** index).toFixed(index >= 3 ? 2 : 1)} ${units[index]}`;
}

function Metric({
  label,
  value,
  emphasis,
}: {
  label: string;
  value: string;
  emphasis?: boolean;
}) {
  return (
    <div className="min-w-0 rounded-md bg-muted/60 px-3 py-2">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd
        className={`mt-0.5 text-sm font-semibold ${
          emphasis ? "text-emerald-600 dark:text-emerald-400" : ""
        }`}
      >
        {value}
      </dd>
    </div>
  );
}

function ManagedCleanup({ activity }: { activity: CodexAgentActivityQuery }) {
  const { t, i18n } = useTranslation();
  const [copyFeedback, setCopyFeedback] = useState<"copied" | "failed" | null>(
    null,
  );
  const { data } = activity;
  const scratch = activity.isError ? undefined : data?.scratch;
  const hasReceipts =
    scratch &&
    (scratch.started > 0 ||
      scratch.removed > 0 ||
      scratch.alreadyAbsent > 0 ||
      scratch.failed > 0 ||
      scratch.unconfirmed > 0);
  const currentScratchBytes =
    scratch?.currentRemovedBytes ?? scratch?.savedBytes ?? 0;
  const previousScratchBytes =
    scratch?.previousRemovedBytes ?? scratch?.previousSavedBytes ?? 0;
  const command = activity.isError ? null : data?.scratchCommand;
  const format = new Intl.NumberFormat(
    i18n?.resolvedLanguage || i18n?.language,
  );

  return (
    <div className="space-y-2 border-t border-border pt-3">
      <h5 className="text-sm font-semibold">
        {t("cockpitDashboard.storageHygiene.managedCleanup")}
      </h5>
      <p className="text-xs text-muted-foreground">
        {t("cockpitDashboard.storageHygiene.managedCleanupDescription")}
      </p>
      {data && scratch ? (
        <>
          {hasReceipts ? (
            <>
              <p className="text-xs text-muted-foreground">
                {t("cockpitDashboard.agentActivity.window", {
                  hours: data.windowHours,
                })}
              </p>
              <dl className="grid grid-cols-2 gap-2 sm:grid-cols-3">
                <Metric
                  label={t("cockpitDashboard.storageHygiene.cleanupStarted")}
                  value={format.format(scratch.started)}
                />
                <Metric
                  label={t("cockpitDashboard.storageHygiene.cleanupRemoved")}
                  value={format.format(scratch.removed)}
                  emphasis
                />
                <Metric
                  label={t(
                    "cockpitDashboard.storageHygiene.cleanupAlreadyAbsent",
                  )}
                  value={format.format(scratch.alreadyAbsent)}
                />
                <Metric
                  label={t("cockpitDashboard.storageHygiene.cleanupFailed")}
                  value={format.format(scratch.failed)}
                />
                <Metric
                  label={t(
                    "cockpitDashboard.storageHygiene.cleanupUnconfirmed",
                  )}
                  value={format.format(scratch.unconfirmed)}
                />
                <Metric
                  label={t("cockpitDashboard.storageHygiene.cleanupBytes")}
                  value={formatBytes(currentScratchBytes)}
                  emphasis
                />
              </dl>
            </>
          ) : (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.storageHygiene.cleanupNoEvidence", {
                hours: data.windowHours,
              })}
            </p>
          )}
          {previousScratchBytes > 0 ||
          scratch.previousRemoved > 0 ||
          hasReceipts ? (
            <dl className="grid grid-cols-2 gap-2 sm:grid-cols-3">
              <Metric
                label={t("cockpitDashboard.storageHygiene.previousRemoved", {
                  hours: data.windowHours,
                })}
                value={format.format(scratch.previousRemoved)}
              />
              <Metric
                label={t(
                  "cockpitDashboard.storageHygiene.previousCleanupBytes",
                  {
                    hours: data.windowHours,
                  },
                )}
                value={formatBytes(previousScratchBytes)}
                emphasis
              />
            </dl>
          ) : null}
          {scratch.retainedRemoved !== undefined ? (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.storageHygiene.retainedCleanup", {
                runs: format.format(scratch.retainedRemoved),
                bytes: formatBytes(scratch.retainedRemovedBytes ?? 0),
              })}
            </p>
          ) : null}
        </>
      ) : (
        <p className="text-xs text-muted-foreground">
          {t(
            activity.isPending
              ? "cockpitDashboard.storageHygiene.cleanupLoading"
              : "cockpitDashboard.storageHygiene.cleanupUnavailable",
          )}
        </p>
      )}
      {command ? (
        <div className="space-y-2">
          <p className="text-xs font-medium">
            {t("cockpitDashboard.storageHygiene.scratchCommand")}
          </p>
          <code className="block whitespace-pre-wrap break-all rounded-md bg-muted/60 p-2 text-xs">
            {command}
          </code>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => {
                void copyText(command).then(
                  () => setCopyFeedback("copied"),
                  () => setCopyFeedback("failed"),
                );
              }}
            >
              {t("cockpitDashboard.storageHygiene.copyCommand")}
            </Button>
            {copyFeedback ? (
              <span role="status" className="text-xs text-muted-foreground">
                {t(
                  copyFeedback === "copied"
                    ? "cockpitDashboard.storageHygiene.commandCopied"
                    : "cockpitDashboard.storageHygiene.commandCopyFailed",
                )}
              </span>
            ) : null}
          </div>
        </div>
      ) : null}
    </div>
  );
}

export function CodexStorageHygieneCard({
  activity,
  onRefreshCleanup,
}: {
  activity: CodexAgentActivityQuery;
  onRefreshCleanup: () => void;
}) {
  const { t } = useTranslation();
  const headingId = useId();
  const client = useQueryClient();
  const status = useQuery({
    queryKey: statusKey,
    queryFn: ({ signal }) => {
      signal.throwIfAborted();
      return codexStorageHygieneApi.getStatus();
    },
    networkMode: "always",
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: 60_000,
  });
  const mutation = useMutation({
    mutationFn: codexStorageHygieneApi.setEnabled,
    networkMode: "always",
    retry: false,
    onSuccess: (result) => client.setQueryData(statusKey, result),
  });
  const data: CodexStorageHygieneStatus | undefined = status.data;
  const hygieneEnabled = Boolean(data?.enabled || data?.policyApplied);
  const busy = mutation.isPending || status.isFetching;
  const errorMessage =
    mutation.error instanceof Error
      ? mutation.error.message
      : status.error instanceof Error
        ? status.error.message
        : null;

  return (
    <section
      aria-labelledby={headingId}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0 space-y-1">
          <h4
            id={headingId}
            className="flex items-center gap-2 text-sm font-semibold"
          >
            <HardDrive
              aria-hidden="true"
              className="size-4 shrink-0 text-primary"
            />
            {t("cockpitDashboard.storageHygiene.title")}
          </h4>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.storageHygiene.description")}
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Switch
            checked={hygieneEnabled}
            disabled={busy}
            aria-label={t("cockpitDashboard.storageHygiene.toggle")}
            onCheckedChange={(checked) => mutation.mutate(checked)}
          />
          <Button
            type="button"
            size="icon"
            variant="ghost"
            disabled={busy || activity.isFetching}
            aria-label={t("cockpitDashboard.storageHygiene.refresh")}
            onClick={() => {
              void status.refetch();
              onRefreshCleanup();
            }}
          >
            <RefreshCw
              aria-hidden="true"
              className={`size-4 ${status.isFetching || activity.isFetching ? "animate-spin" : ""}`}
            />
          </Button>
        </div>
      </div>

      <dl className="grid grid-cols-2 gap-2 sm:grid-cols-3">
        <Metric
          label={t("cockpitDashboard.storageHygiene.saved")}
          value={formatBytes(data?.savedBytes ?? 0)}
          emphasis
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.growth")}
          value={formatBytes(data?.growthBytes ?? 0)}
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.total")}
          value={formatBytes(data?.totalBytes ?? 0)}
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.sessions")}
          value={formatBytes(data?.sessionsBytes ?? 0)}
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.archived")}
          value={formatBytes(data?.archivedBytes ?? 0)}
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.visualizations")}
          value={formatBytes(data?.visualizationsBytes ?? 0)}
        />
        <Metric
          label={t("cockpitDashboard.storageHygiene.caches")}
          value={formatBytes(data?.cachesBytes ?? 0)}
        />
      </dl>

      <p className="text-xs text-muted-foreground">
        {t("cockpitDashboard.storageHygiene.threads", {
          threads: data?.agentThreads ?? "—",
        })}
        {" · "}
        {t(
          data?.policyApplied
            ? "cockpitDashboard.storageHygiene.policyOn"
            : "cockpitDashboard.storageHygiene.policyOff",
        )}
      </p>
      {errorMessage ? (
        <p className="text-xs text-destructive" role="alert">
          {errorMessage}
        </p>
      ) : null}
      <p className="text-xs text-muted-foreground">
        {t("cockpitDashboard.storageHygiene.baselineNote", {
          historic: formatBytes(94 * 1024 ** 3),
        })}
      </p>
      <ManagedCleanup activity={activity} />
    </section>
  );
}
