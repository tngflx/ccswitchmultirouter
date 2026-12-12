import { useId } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FileCheck2, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  codexCompatibilityApi,
  type CodexCompatibilityResult,
  type CodexCompatibilitySchema,
} from "@/lib/api/codexCompatibility";
import { cn } from "@/lib/utils";

const statusKey = ["codex-compatibility-status"] as const;
const statusFilter = { queryKey: statusKey, exact: true } as const;
const knownReasons = new Set([
  "invalid_toml",
  "retired_storage_key",
  "invalid_provider",
  "reserved_provider_override",
  "unsupported_wire_api",
  "invalid_catalog_pointer",
  "catalog_missing",
  "catalog_invalid",
  "invalid_reasoning_levels",
  "catalog_revision_mismatch",
  "config_changed_during_check",
  "local_read_unavailable",
  "external_catalog",
  "probe_timeout",
  "config_rejected",
  "probe_unavailable",
]);

type RowStatus =
  CodexCompatibilityResult["status"] | CodexCompatibilitySchema["status"];

function CompatibilityRow({
  label,
  status,
  reason,
  detail,
}: {
  label: string;
  status: RowStatus;
  reason?: string | null;
  detail?: string;
}) {
  const { t } = useTranslation();
  const needsAttention = status === "changed" || status === "warning";

  return (
    <div className="flex min-w-0 items-start justify-between gap-3 rounded-md bg-muted/60 px-3 py-2">
      <dt className="min-w-0 space-y-1 text-sm font-medium">
        <span className="block">{label}</span>
        {detail && (
          <span className="block break-words text-xs font-normal text-muted-foreground">
            {detail}
          </span>
        )}
        {reason && (
          <span className="block text-xs font-normal text-muted-foreground">
            {knownReasons.has(reason)
              ? t(`codexCompatibility.reason.${reason}`)
              : t("codexCompatibility.reason.unknown")}
          </span>
        )}
      </dt>
      <dd>
        <Badge
          variant={status === "failed" ? "destructive" : "outline"}
          className={cn(
            "whitespace-nowrap",
            needsAttention &&
              "border-amber-500/50 text-amber-700 dark:text-amber-400",
            (status === "unavailable" || status === "not_configured") &&
              "text-muted-foreground",
          )}
        >
          {t(`codexCompatibility.status.${status}`)}
        </Badge>
      </dd>
    </div>
  );
}

export function CodexCompatibilityCard() {
  const { t, i18n } = useTranslation();
  const headingId = useId();
  const client = useQueryClient();
  const status = useQuery({
    queryKey: statusKey,
    queryFn: ({ signal }) => {
      signal.throwIfAborted();
      return codexCompatibilityApi.getStatus();
    },
    networkMode: "always",
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    refetchInterval: 30_000,
  });
  const check = useMutation({
    mutationFn: codexCompatibilityApi.check,
    networkMode: "always",
    retry: false,
    onSuccess: async (result) => {
      await client.cancelQueries(statusFilter);
      client.setQueryData(statusKey, result);
    },
  });

  const report = status.data;
  const checking = check.isPending || report?.checking === true;
  const checkedAt = report?.checkedAt;
  const timestamp = checkedAt ? Date.parse(checkedAt) : Number.NaN;
  const formatTime = Number.isFinite(timestamp)
    ? new Intl.DateTimeFormat(i18n?.resolvedLanguage || i18n?.language, {
        dateStyle: "medium",
        timeStyle: "short",
      }).format(timestamp)
    : null;
  const unknownVersion = t("codexCompatibility.unknownVersion");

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
            <FileCheck2
              aria-hidden="true"
              className="size-4 shrink-0 text-primary"
            />
            {t("codexCompatibility.title")}
          </h4>
          <p className="text-xs text-muted-foreground">
            {t("codexCompatibility.description")}
          </p>
        </div>
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={checking}
          className="gap-1.5"
          onClick={() => check.mutate()}
        >
          <RefreshCw
            aria-hidden="true"
            className={cn("size-3.5", checking && "animate-spin")}
          />
          {t("codexCompatibility.checkNow")}
        </Button>
      </div>

      <div role="status" className="space-y-1 text-xs text-muted-foreground">
        {formatTime ? (
          <p>{t("codexCompatibility.lastChecked", { time: formatTime })}</p>
        ) : status.isPending || checking ? null : (
          <p>{t("codexCompatibility.noCheck")}</p>
        )}
        {(checking || status.isPending) && (
          <p>{t("codexCompatibility.checking")}</p>
        )}
      </div>
      {(status.isError || check.isError) && (
        <p role="alert" className="text-sm text-destructive">
          {t(
            checkedAt
              ? "codexCompatibility.refreshFailed"
              : "codexCompatibility.readFailed",
          )}
        </p>
      )}

      {checkedAt && report && (
        <dl className="grid grid-cols-1 gap-2 lg:grid-cols-2">
          <CompatibilityRow
            label={t("codexCompatibility.localConfig")}
            status={report.local?.config.status ?? "unavailable"}
            reason={report.local?.config.reason}
          />
          <CompatibilityRow
            label={t("codexCompatibility.localCatalog")}
            status={report.local?.catalog.status ?? "unavailable"}
            reason={report.local?.catalog.reason}
          />
          {report.runtimes.map(({ kind, version, status, reason }) => (
            <CompatibilityRow
              key={kind}
              label={t(`codexCompatibility.runtime.${kind}`)}
              detail={version ?? unknownVersion}
              status={status}
              reason={reason}
            />
          ))}
          {report.schemas.map(
            ({ channel, reviewedVersion, version, status }) => (
              <CompatibilityRow
                key={channel}
                label={t(`codexCompatibility.schema.${channel}`)}
                detail={t("codexCompatibility.schemaVersions", {
                  latest: version ?? unknownVersion,
                  reviewed: reviewedVersion,
                })}
                status={status}
              />
            ),
          )}
        </dl>
      )}
    </section>
  );
}
