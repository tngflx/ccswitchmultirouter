import { useEffect, useState } from "react";
import { ChevronDown, RadioTower } from "lucide-react";
import { useTranslation } from "react-i18next";
import { RequestHealthPanel } from "@/components/settings/RequestHealthPanel";
import { Button } from "@/components/ui/button";
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from "@/components/ui/collapsible";
import { useRequestHealthDiagnostics } from "@/hooks/useRequestHealthDiagnostics";
import { StreamRetryActivityPanel } from "@/components/codex/StreamRetryActivityPanel";
import {
  CodexGuidelineSignalsCard,
  CodexSubAgentActivityCard,
  useCodexAgentActivity,
} from "./CodexAgentActivityCards";
import { CodexCompatibilityCard } from "./CodexCompatibilityCard";
import { CodexStorageHygieneCard } from "./CodexStorageHygieneCard";
import { AgentsTemplateCard } from "./AgentsTemplateCard";

export type CockpitDashboardSection = "retryActivity" | "watchdog";

export function CockpitDashboardPage({
  initialSection,
  onOpenRecoverySettings,
}: {
  initialSection?: CockpitDashboardSection;
  onOpenRecoverySettings?: () => void;
}) {
  const { t } = useTranslation();
  const { snapshot, isRefreshing, error, refresh } =
    useRequestHealthDiagnostics(true);
  const agentActivity = useCodexAgentActivity();
  const refreshAgentActivity = () => {
    void agentActivity.refetch({ cancelRefetch: false });
  };
  const [retryActivityOpen, setRetryActivityOpen] = useState(
    initialSection === "retryActivity",
  );
  const [watchdogRefreshVersion, setWatchdogRefreshVersion] = useState(0);
  const [watchdogLoading, setWatchdogLoading] = useState(false);

  useEffect(() => {
    setRetryActivityOpen(initialSection === "retryActivity");
  }, [initialSection]);

  return (
    <RequestHealthPanel
      mode="status"
      snapshot={snapshot}
      isRefreshing={isRefreshing}
      loadError={error}
      watchdogLoading={watchdogLoading}
      codexAgentActivityLoading={agentActivity.isFetching}
      codexCompatibility={<CodexCompatibilityCard />}
      codexStorageHygiene={
        <CodexStorageHygieneCard
          activity={agentActivity}
          onRefreshCleanup={refreshAgentActivity}
        />
      }
      codexAgentActivity={
        <CodexSubAgentActivityCard activity={agentActivity} />
      }
      codexGuidelineSignals={
        <CodexGuidelineSignalsCard activity={agentActivity} />
      }
      agentsTemplate={<AgentsTemplateCard />}
      onRefresh={() => {
        void refresh();
        refreshAgentActivity();
        setWatchdogRefreshVersion((version) => version + 1);
      }}
      watchdog={{
        refreshVersion: watchdogRefreshVersion,
        focusOnMount: initialSection === "watchdog",
        onOpenSettings: onOpenRecoverySettings,
        onLoadingChange: setWatchdogLoading,
      }}
      retryActivity={
        <Collapsible
          open={retryActivityOpen}
          onOpenChange={setRetryActivityOpen}
          className="space-y-3"
        >
          <CollapsibleTrigger asChild>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="group gap-2"
            >
              <RadioTower className="h-4 w-4" aria-hidden="true" />
              {t("streamRetry.activity.tabDescription")}
              <ChevronDown
                aria-hidden="true"
                className="h-4 w-4 transition-transform group-data-[state=open]:rotate-180"
              />
            </Button>
          </CollapsibleTrigger>
          <CollapsibleContent>
            <StreamRetryActivityPanel />
          </CollapsibleContent>
        </Collapsible>
      }
    />
  );
}
