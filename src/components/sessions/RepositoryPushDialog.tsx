import { useCallback, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { GitBranch, Loader2 } from "lucide-react";
import {
  repositoryPushApi,
  type RepositoryPushPreview,
  type RepositoryPushRepository,
} from "@/lib/api/repositoryPush";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { extractErrorMessage } from "@/utils/errorUtils";

interface RepositoryPushDialogProps {
  disabled?: boolean;
}

const isPushable = (repository: RepositoryPushRepository) =>
  repository.status === "ready" || repository.status === "ahead";

const statusTextKey = (status: string) => {
  switch (status) {
    case "ready":
      return "ready";
    case "clean":
      return "noChanges";
    case "ahead":
      return "ready";
    case "pushed":
      return "pushed";
    case "committed":
      return "committed";
    case "detachedHead":
    case "notGitRepository":
    case "missingProject":
    case "projectPathIsNotDirectory":
    case "projectPathUnreadable":
    case "inspectionFailed":
    case "missingOrigin":
    case "invalidOrigin":
    case "unsafePushConfiguration":
    case "stageFailed":
    case "commitFailed":
    case "pushFailed":
    case "remoteDiverged":
      return "error";
    default:
      return status;
  }
};

function RepositoryRow({
  repository,
}: {
  repository: RepositoryPushRepository;
}) {
  const { t } = useTranslation();
  const statusKey = statusTextKey(repository.status);

  return (
    <li className="space-y-2 rounded-md border bg-muted/20 p-3">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="truncate font-medium" title={repository.path}>
            {repository.path}
          </div>
          <div className="mt-1 text-xs text-muted-foreground">
            {repository.branch
              ? t("sessionManager.repositoryPush.branch", {
                  branch: repository.branch,
                })
              : t("sessionManager.repositoryPush.branchUnknown")}
            {repository.remote ? ` · ${repository.remote}` : ""}
          </div>
        </div>
        <span className="shrink-0 rounded-full border px-2 py-0.5 text-xs text-muted-foreground">
          {t(`sessionManager.repositoryPush.status.${statusKey}`, {
            defaultValue: repository.status,
          })}
        </span>
      </div>
      <div className="text-xs text-muted-foreground">
        {t("sessionManager.repositoryPush.changedFiles", {
          count: repository.changedFiles,
        })}
      </div>
      {repository.commitMessage ? (
        <pre className="max-h-32 overflow-auto whitespace-pre-wrap rounded bg-background p-2 font-mono text-xs leading-relaxed">
          {repository.commitMessage}
        </pre>
      ) : null}
      {repository.error ? (
        <p className="text-xs text-destructive">{repository.error}</p>
      ) : null}
    </li>
  );
}

export function RepositoryPushDialog({ disabled }: RepositoryPushDialogProps) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [preview, setPreview] = useState<RepositoryPushPreview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const loadPreview = useCallback(async () => {
    setBusy(true);
    setError(null);
    setPreview(null);
    try {
      setPreview(await repositoryPushApi.preview());
    } catch (failure) {
      setError(
        extractErrorMessage(failure) ||
          t("sessionManager.repositoryPush.previewFailed"),
      );
    } finally {
      setBusy(false);
    }
  }, [t]);

  const handleOpenChange = (nextOpen: boolean) => {
    if (!nextOpen) {
      if (!busy) setOpen(false);
      return;
    }
    setOpen(true);
    void loadPreview();
  };

  const execute = async () => {
    if (
      !preview ||
      preview.repositories.every((repository) => !isPushable(repository))
    ) {
      return;
    }
    setBusy(true);
    setError(null);
    try {
      const result = await repositoryPushApi.execute();
      setPreview(result);
      toast.success(
        t("sessionManager.repositoryPush.completed", {
          pushed: result.pushed,
          committed: result.committed,
        }),
      );
    } catch (failure) {
      setError(
        extractErrorMessage(failure) ||
          t("sessionManager.repositoryPush.executeFailed"),
      );
    } finally {
      setBusy(false);
    }
  };

  const pushableRepositories = preview?.repositories.filter(isPushable) ?? [];

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <Button
        type="button"
        variant="outline"
        size="sm"
        className="h-7 gap-1.5 px-2 text-xs"
        disabled={disabled || busy}
        onClick={() => handleOpenChange(true)}
        aria-label={t("sessionManager.repositoryPush.button")}
      >
        <GitBranch className="size-3.5" />
        <span>{t("sessionManager.repositoryPush.button")}</span>
      </Button>
      <DialogContent
        className="w-[calc(100%-2rem)] max-w-2xl overflow-hidden rounded-lg"
        onEscapeKeyDown={(event) => {
          if (busy) event.preventDefault();
        }}
      >
        <DialogHeader>
          <DialogTitle>{t("sessionManager.repositoryPush.title")}</DialogTitle>
          <DialogDescription>
            {t("sessionManager.repositoryPush.description")}
          </DialogDescription>
        </DialogHeader>

        <div className="min-h-0 space-y-3 overflow-y-auto px-6 py-4">
          {busy && !preview ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Loader2 className="size-4 animate-spin" />
              {t("sessionManager.repositoryPush.loading")}
            </div>
          ) : null}
          {error ? (
            <p
              role="alert"
              className="rounded-md bg-destructive/10 p-3 text-sm text-destructive"
            >
              {error}
            </p>
          ) : null}
          {preview ? (
            <>
              <div className="flex flex-wrap gap-2 text-sm text-muted-foreground">
                <span>
                  {t("sessionManager.repositoryPush.repositoryCount", {
                    count: preview.totalRepositories,
                  })}
                </span>
                <span>·</span>
                <span>
                  {t("sessionManager.repositoryPush.fileCount", {
                    count: preview.totalChangedFiles,
                  })}
                </span>
              </div>
              {preview.repositories.length > 0 ? (
                <ul className="space-y-2">
                  {preview.repositories.map((repository) => (
                    <RepositoryRow
                      key={repository.path}
                      repository={repository}
                    />
                  ))}
                </ul>
              ) : (
                <p className="rounded-md border border-dashed p-4 text-sm text-muted-foreground">
                  {t("sessionManager.repositoryPush.noRepositories")}
                </p>
              )}
            </>
          ) : null}
        </div>

        <DialogFooter>
          <Button
            type="button"
            variant="outline"
            onClick={() => setOpen(false)}
            disabled={busy}
          >
            {t("common.cancel")}
          </Button>
          <Button
            type="button"
            onClick={() => void execute()}
            disabled={busy || pushableRepositories.length === 0}
          >
            {busy ? <Loader2 className="mr-2 size-4 animate-spin" /> : null}
            {busy
              ? t("sessionManager.repositoryPush.pushing")
              : t("sessionManager.repositoryPush.push")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
