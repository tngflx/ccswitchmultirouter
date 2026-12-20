import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, Save } from "lucide-react";
import {
  CODEX_SUBAGENT_CONCURRENCY_LIMIT,
  CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED,
  codexSubagentConcurrencyApi,
} from "@/lib/api/codexSubagentConcurrency";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";

export function CodexSubagentConcurrencyCard() {
  const { t } = useTranslation();
  const [value, setValue] = useState(
    String(CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED),
  );
  const [effective, setEffective] = useState<number | null>(null);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saved, setSaved] = useState(false);

  useEffect(() => {
    let active = true;
    codexSubagentConcurrencyApi
      .get()
      .then((result) => {
        if (!active) return;
        setEffective(result.effective);
        setValue(String(result.effective));
      })
      .catch((reason: unknown) => {
        if (active) setError(String(reason));
      })
      .finally(() => active && setLoading(false));
    return () => {
      active = false;
    };
  }, []);

  const save = async () => {
    const parsed = Number(value);
    if (
      !Number.isInteger(parsed) ||
      parsed < 1 ||
      parsed > CODEX_SUBAGENT_CONCURRENCY_LIMIT
    ) {
      setError(t("codexSubagentConcurrency.invalid"));
      return;
    }
    setSaving(true);
    setError(null);
    setSaved(false);
    try {
      const result = await codexSubagentConcurrencyApi.set(parsed);
      setEffective(result.effective);
      setValue(String(result.effective));
      setSaved(true);
    } catch (reason) {
      setError(String(reason));
    } finally {
      setSaving(false);
    }
  };

  return (
    <section
      className="rounded-lg border p-3"
      aria-label={t("codexSubagentConcurrency.title")}
    >
      <div className="flex items-center justify-between gap-3">
        <div>
          <h3 className="text-sm font-semibold">
            {t("codexSubagentConcurrency.title")}
          </h3>
          <p className="text-xs text-muted-foreground">
            {t("codexSubagentConcurrency.description")}
          </p>
          <p
            className="text-xs text-muted-foreground"
            data-subagent-recommended-concurrency={
              CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED
            }
          >
            {t("codexSubagentConcurrency.recommended", {
              value: CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED,
            })}
          </p>
        </div>
        <span className="text-xs text-muted-foreground">
          {loading
            ? t("codexSubagentConcurrency.loading")
            : t("codexSubagentConcurrency.effective", {
                value: effective ?? CODEX_SUBAGENT_CONCURRENCY_RECOMMENDED,
              })}
        </span>
      </div>
      <div className="mt-3 flex items-center gap-2">
        <Input
          aria-label={t("codexSubagentConcurrency.input")}
          type="number"
          min={1}
          max={CODEX_SUBAGENT_CONCURRENCY_LIMIT}
          value={value}
          onChange={(event) => setValue(event.target.value)}
          className="w-24"
        />
        <span className="text-xs text-muted-foreground">
          {t("codexSubagentConcurrency.cap")}
        </span>
        <Button
          type="button"
          size="sm"
          onClick={save}
          disabled={saving || loading}
        >
          <Save className="mr-1 h-3.5 w-3.5" />
          {t("codexSubagentConcurrency.save")}
        </Button>
      </div>
      {saved && (
        <p className="mt-2 text-xs text-green-600">
          {t("codexSubagentConcurrency.saved")}
        </p>
      )}
      {error && (
        <p
          role="alert"
          className="mt-2 flex items-center gap-1 text-xs text-destructive"
        >
          <AlertTriangle className="h-3.5 w-3.5" /> {error}
        </p>
      )}
    </section>
  );
}
