import { useEffect, useState } from "react";
import { RequestHealthPanel } from "@/components/settings/RequestHealthPanel";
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
  const { snapshot, isRefreshing, error, refresh } =
    useRequestHealthDiagnostics(true);
  const agentActivity = useCodexAgentActivity();
  const refreshAgentActivity = () => {
    void agentActivity.refetch({ cancelRefetch: false });
  };
  const [watchdogRefreshVersion, setWatchdogRefreshVersion] = useState(0);
  const [watchdogLoading, setWatchdogLoading] = useState(false);

  useEffect(() => {
    if (initialSection !== "retryActivity") return;
    const section = document.querySelector(
      '[data-cockpit-section="retryActivity"]',
    );
    let ancestor = section?.parentElement;
    while (ancestor) {
      if (ancestor instanceof HTMLDetailsElement) ancestor.open = true;
      ancestor = ancestor.parentElement;
    }
    section?.scrollIntoView({ block: "start" });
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
      codexAgentActivity={(overview, drilldowns) => (
        <CodexSubAgentActivityCard activity={agentActivity} overview={overview}>
          {drilldowns}
        </CodexSubAgentActivityCard>
      )}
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
        <div data-cockpit-section="retryActivity" className="space-y-3">
          <StreamRetryActivityPanel />
        </div>
      }
    />
  );
}
