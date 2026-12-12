import { useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { FileCode2, RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  agentsTemplateApi,
  type AgentsTemplateScan,
  type AgentsTemplateStatus,
} from "@/lib/api/agentsTemplate";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";

const statusKey = ["agents-template-status"] as const;

function formatBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "0 B";
  const units = ["B", "KB", "MB"];
  const index = Math.min(
    units.length - 1,
    Math.floor(Math.log(value) / Math.log(1024)),
  );
  return `${(value / 1024 ** index).toFixed(1)} ${units[index]}`;
}

function StatusRow({
  label,
  value,
  good,
}: {
  label: string;
  value: string;
  good?: boolean;
}) {
  return (
    <div className="flex min-w-0 items-center justify-between gap-3 rounded-md bg-muted/60 px-3 py-2">
      <span className="min-w-0 truncate text-xs text-muted-foreground">
        {label}
      </span>
      <Badge variant={good ? "default" : "outline"} className="shrink-0">
        {value}
      </Badge>
    </div>
  );
}

export function AgentsTemplateCard() {
  const { t } = useTranslation();
  const headingId = useId();
  const client = useQueryClient();
  const [targetDir, setTargetDir] = useState("G:\\repos\\dev-project-starter");
  const [scanRoot, setScanRoot] = useState("G:\\repos");
  const [preview, setPreview] = useState<string | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [scanResult, setScanResult] = useState<AgentsTemplateScan | null>(null);

  const status = useQuery({
    queryKey: statusKey,
    queryFn: ({ signal }) => {
      signal.throwIfAborted();
      return agentsTemplateApi.getStatus();
    },
    networkMode: "always",
    retry: false,
    refetchOnWindowFocus: false,
  });

  const previewMutation = useMutation({
    mutationFn: agentsTemplateApi.preview,
    networkMode: "always",
    retry: false,
    onSuccess: (text) => {
      setPreview(text);
      setMessage(null);
    },
  });

  const writeMutation = useMutation({
    mutationFn: (overwrite: boolean) =>
      agentsTemplateApi.write(targetDir, preview ?? "", overwrite),
    networkMode: "always",
    retry: false,
    onSuccess: (path) => {
      setMessage(t("cockpitDashboard.agentsTemplate.written", { path }));
      void client.invalidateQueries({ queryKey: statusKey });
    },
  });

  const scanMutation = useMutation({
    mutationFn: agentsTemplateApi.scan,
    networkMode: "always",
    retry: false,
    onSuccess: (result) => {
      setScanResult(result);
      setMessage(null);
    },
  });

  const createMissingMutation = useMutation({
    mutationFn: agentsTemplateApi.createMissing,
    networkMode: "always",
    retry: false,
    onSuccess: (result) => {
      setMessage(
        t("cockpitDashboard.agentsTemplate.created", {
          count: result.created.length,
        }),
      );
      void client.invalidateQueries({ queryKey: statusKey });
      scanMutation.mutate(scanRoot.trim());
    },
  });

  const data: AgentsTemplateStatus | undefined = status.data;
  const error =
    previewMutation.error ??
    writeMutation.error ??
    scanMutation.error ??
    createMissingMutation.error ??
    status.error;
  const errorMessage = error instanceof Error ? error.message : null;
  const busy =
    previewMutation.isPending ||
    writeMutation.isPending ||
    scanMutation.isPending ||
    createMissingMutation.isPending;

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
            <FileCode2
              aria-hidden="true"
              className="size-4 shrink-0 text-primary"
            />
            {t("cockpitDashboard.agentsTemplate.title")}
          </h4>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.agentsTemplate.description")}
          </p>
        </div>
        <Button
          type="button"
          size="icon"
          variant="ghost"
          disabled={status.isFetching}
          aria-label={t("cockpitDashboard.agentsTemplate.refresh")}
          onClick={() => void status.refetch()}
        >
          <RefreshCw
            aria-hidden="true"
            className={`size-4 ${status.isFetching ? "animate-spin" : ""}`}
          />
        </Button>
      </div>

      <div className="grid gap-2 sm:grid-cols-2">
        <StatusRow
          label={t("cockpitDashboard.agentsTemplate.skill")}
          value={
            data?.skillInstalled
              ? t("cockpitDashboard.agentsTemplate.installed")
              : t("cockpitDashboard.agentsTemplate.missing")
          }
          good={data?.skillInstalled}
        />
        <StatusRow
          label={t("cockpitDashboard.agentsTemplate.globalSection")}
          value={
            data?.globalSectionPresent
              ? t("cockpitDashboard.agentsTemplate.active")
              : t("cockpitDashboard.agentsTemplate.missing")
          }
          good={data?.globalSectionPresent}
        />
        <StatusRow
          label={t("cockpitDashboard.agentsTemplate.templateSize")}
          value={formatBytes(data?.templateBytes ?? 0)}
        />
        <StatusRow
          label={t("cockpitDashboard.agentsTemplate.docCap")}
          value={data?.docMaxBytes ? formatBytes(data.docMaxBytes) : "32 KB"}
        />
      </div>

      <div className="space-y-2 rounded-md border border-border/70 p-3">
        <div className="space-y-1">
          <label
            className="block text-xs font-medium"
            htmlFor="agents-template-scan-root"
          >
            {t("cockpitDashboard.agentsTemplate.scanRoot")}
          </label>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.agentsTemplate.scanHint")}
          </p>
        </div>
        <div className="flex flex-wrap gap-2">
          <Input
            id="agents-template-scan-root"
            value={scanRoot}
            onChange={(event) => setScanRoot(event.target.value)}
            className="min-w-0 flex-1"
          />
          <Button
            type="button"
            size="sm"
            disabled={busy || !scanRoot.trim()}
            onClick={() => scanMutation.mutate(scanRoot.trim())}
          >
            {t("cockpitDashboard.agentsTemplate.scan")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={
              busy || !scanResult || scanResult.missingAgentsCount === 0
            }
            onClick={() => createMissingMutation.mutate(scanRoot.trim())}
          >
            {t("cockpitDashboard.agentsTemplate.createMissing")}
          </Button>
        </div>
        {scanResult ? (
          <div className="space-y-2" role="status">
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.agentsTemplate.scanSummary", {
                repositories: scanResult.repositoryCount,
                missing: scanResult.missingAgentsCount,
              })}
            </p>
            <div className="max-h-36 space-y-1 overflow-auto">
              {scanResult.targets.map((target) => (
                <button
                  key={target.path}
                  type="button"
                  className="flex w-full items-center justify-between gap-2 rounded-md bg-muted/50 px-2 py-1 text-left text-xs hover:bg-muted"
                  onClick={() => setTargetDir(target.path)}
                >
                  <span className="min-w-0 truncate">{target.name}</span>
                  <Badge
                    variant={target.hasAgents ? "default" : "outline"}
                    className="shrink-0"
                  >
                    {target.hasAgents
                      ? t("cockpitDashboard.agentsTemplate.present")
                      : target.looksLikeRepository
                        ? t("cockpitDashboard.agentsTemplate.missing")
                        : t("cockpitDashboard.agentsTemplate.folder")}
                  </Badge>
                </button>
              ))}
            </div>
          </div>
        ) : null}
      </div>

      <div className="space-y-2">
        <label
          className="block text-xs font-medium"
          htmlFor="agents-template-target"
        >
          {t("cockpitDashboard.agentsTemplate.target")}
        </label>
        <div className="flex flex-wrap gap-2">
          <Input
            id="agents-template-target"
            value={targetDir}
            onChange={(event) => setTargetDir(event.target.value)}
            className="min-w-0 flex-1"
          />
          <Button
            type="button"
            size="sm"
            disabled={busy || !targetDir.trim()}
            onClick={() => {
              setMessage(null);
              previewMutation.mutate(targetDir.trim());
            }}
          >
            {t("cockpitDashboard.agentsTemplate.preview")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={busy || !preview}
            onClick={() => writeMutation.mutate(false)}
          >
            {t("cockpitDashboard.agentsTemplate.write")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={busy || !preview}
            onClick={() => writeMutation.mutate(true)}
          >
            {t("cockpitDashboard.agentsTemplate.overwrite")}
          </Button>
        </div>
      </div>

      {preview ? (
        <pre className="max-h-64 overflow-auto rounded-md border bg-muted/40 p-3 text-xs leading-relaxed whitespace-pre-wrap">
          {preview}
        </pre>
      ) : (
        <p className="text-xs text-muted-foreground">
          {t("cockpitDashboard.agentsTemplate.previewHint")}
        </p>
      )}
      {message ? (
        <p
          className="text-xs text-emerald-600 dark:text-emerald-400"
          role="status"
        >
          {message}
        </p>
      ) : null}
      {errorMessage ? (
        <p className="text-xs text-destructive" role="alert">
          {errorMessage}
        </p>
      ) : null}
    </section>
  );
}
