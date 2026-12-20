import { useCallback, useEffect, useMemo, useState, useRef } from "react";
import { useTranslation } from "react-i18next";
import { motion, AnimatePresence } from "framer-motion";
import { toast } from "sonner";
import { invoke } from "@tauri-apps/api/core";
import { useQueryClient } from "@tanstack/react-query";
import {
  Activity,
  Plus,
  Settings,
  ArrowLeft,
  Minus,
  Maximize2,
  Minimize2,
  X,
  Book,
  Brain,
  Wrench,
  History,
  BarChart2,
  Bot,
  Download,
  FolderArchive,
  Search,
  FolderOpen,
  KeyRound,
  Shield,
  ShieldCheck,
  Cpu,
  LayoutDashboard,
  Network,
  Power,
  Route as RouteIcon,
  Loader2,
  RefreshCw,
} from "lucide-react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { Provider, VisibleApps } from "@/types";
import type { EnvConflict } from "@/types/env";
import {
  currentProviderQueryOptions,
  proxyKeys,
  useCodexEditorProvidersQuery,
  useCurrentProviderQuery,
  useProvidersQuery,
  useSettingsQuery,
} from "@/lib/query";
import { isCodexProtocolSetMember } from "@/lib/codexProviderKind";
import {
  piApi,
  providersApi,
  proxyApi,
  settingsApi,
  type AppId,
  type ProviderSwitchEvent,
  type RecoveryOutcome,
} from "@/lib/api";
import { checkAllEnvConflicts, checkEnvConflicts } from "@/lib/api/env";
import { useProviderActions } from "@/hooks/useProviderActions";
import {
  reconcileCodexProjectionCaches,
  refreshCodexProviderSelectionAfterSwitch,
  refreshCodexProviderWriteViews,
  watchCodexProjectionProvider,
} from "@/lib/query/orchestration";
import { usageKeys } from "@/lib/query/usage";
import type { ProfileAppliedEvent } from "@/lib/api/profiles";
import { refreshProfileAppliedEvent } from "@/lib/query/profiles";
import { openclawKeys, useOpenClawHealth } from "@/hooks/useOpenClaw";
import { hermesKeys, useOpenHermesWebUI } from "@/hooks/useHermes";
import { hermesApi } from "@/lib/api/hermes";
import { useProxyStatus } from "@/hooks/useProxyStatus";
import { useUsageCacheBridge } from "@/hooks/useUsageCacheBridge";
import { useUsageEventBridge } from "@/hooks/useUsageEventBridge";
import { useStreamRetryActivityBridge } from "@/hooks/useStreamRetryActivity";
import { useTauriEvent } from "@/hooks/useTauriEvent";
import { useLastValidValue } from "@/hooks/useLastValidValue";
import { useCodexLocalRoutingNotice } from "@/hooks/useCodexLocalRoutingNotice";
import { useAdaptiveUiZoom } from "@/hooks/useAdaptiveUiZoom";
import { useScanUnmanagedSkills } from "@/hooks/useSkills";
import { extractErrorMessage } from "@/utils/errorUtils";
import { isTextEditableTarget } from "@/utils/domUtils";
import { deepClone } from "@/utils/deepClone";
import { cn } from "@/lib/utils";
import {
  APP_IDS,
  DEFAULT_VISIBLE_APPS,
  isProxyAppId,
} from "@/config/appConfig";
import { enableCodexMultiRouterPlan } from "@/lib/codexMultiRouterEnable";
import { loadPresetCatalog } from "@/lib/presetCatalog";
import {
  isWindows,
  isLinux,
  DRAG_REGION_ATTR,
  DRAG_REGION_STYLE,
} from "@/lib/platform";
import { AppSwitcher } from "@/components/AppSwitcher";
import { ProfileSwitcher } from "@/components/profiles/ProfileSwitcher";
import { ProviderList } from "@/components/providers/ProviderList";
import { AddProviderDialog } from "@/components/providers/AddProviderDialog";
import { EditProviderDialog } from "@/components/providers/EditProviderDialog";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import { SettingsPage } from "@/components/settings/SettingsPage";
import { LanguageSwitcher } from "@/components/settings/LanguageSwitcher";
import {
  normalizeSettingsTab,
  OPEN_SETTINGS_TAB_EVENT,
  openSettingsTab,
  type SettingsTab,
} from "@/lib/settingsNavigation";
import { UpdateBadge } from "@/components/UpdateBadge";
import { CCSWITCHMULTI_REPOSITORY_URL } from "@/config/productLinks";
import { EnvWarningBanner } from "@/components/env/EnvWarningBanner";
import { ProxyToggle } from "@/components/proxy/ProxyToggle";
import { RoutingActivationBrand } from "@/components/proxy/RoutingActivationBrand";
import { ClaudeDesktopRouteToggle } from "@/components/proxy/ClaudeDesktopRouteToggle";
import { FailoverToggle } from "@/components/proxy/FailoverToggle";
import {
  CodexSessionRecoveryButton,
  StreamRetryHeaderToggle,
} from "@/components/proxy/StreamRetryHeaderToggle";
import UsageScriptModal from "@/components/UsageScriptModal";
import UnifiedMcpPanel from "@/components/mcp/UnifiedMcpPanel";
import PromptPanel, {
  type PromptPanelHandle,
  type PromptPrimaryAction,
} from "@/components/prompts/PromptPanel";
import {
  SkillsPage,
  getSkillsPageHeaderActions,
  type SkillsPageSource,
} from "@/components/skills/SkillsPage";
import UnifiedSkillsPanel, {
  type SkillsCheckUpdatesState,
} from "@/components/skills/UnifiedSkillsPanel";
import { DeepLinkImportDialog } from "@/components/DeepLinkImportDialog";
import { FirstRunNoticeDialog } from "@/components/FirstRunNoticeDialog";
import { AgentsPanel } from "@/components/agents/AgentsPanel";
import { OrchestrationSummaryCard } from "@/components/agents/OrchestrationSummaryCard";
import { UniversalProviderPanel } from "@/components/universal";
import { McpIcon } from "@/components/BrandIcons";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { SessionManagerPage } from "@/components/sessions/SessionManagerPage";
import {
  useDisableCurrentOmo,
  useDisableCurrentOmoSlim,
} from "@/lib/query/omo";
import { invalidatePiProviderCaches } from "@/lib/query/pi";
import WorkspaceFilesPanel from "@/components/workspace/WorkspaceFilesPanel";
import EnvPanel from "@/components/openclaw/EnvPanel";
import ToolsPanel from "@/components/openclaw/ToolsPanel";
import AgentsDefaultsPanel from "@/components/openclaw/AgentsDefaultsPanel";
import OpenClawHealthBanner from "@/components/openclaw/OpenClawHealthBanner";
import HermesMemoryPanel from "@/components/hermes/HermesMemoryPanel";
import { OpenAICompatibleApiPage } from "@/components/openai/OpenAICompatibleApiPage";
import {
  CodexRouterWorkspacePage,
  isRoutingPlan,
  type WorkspaceTab,
} from "@/components/codex/CodexRouterWorkspacePage";
import {
  CockpitDashboardPage,
  type CockpitDashboardSection,
} from "@/components/cockpit/CockpitDashboardPage";
import { CodexShutdownPage } from "@/components/codex/CodexShutdownPage";
import { CodexUsagePage } from "@/components/codex/CodexUsagePage";
import { CodexMultiRouterWizard } from "@/components/codex/CodexMultiRouterWizard";
import { CodexConfigConsistencyDialog } from "@/components/codex/CodexConfigConsistencyDialog";
import { useCodexConfigConsistency } from "@/hooks/useCodexConfigConsistency";

type View =
  | "providers"
  | "settings"
  | "prompts"
  | "skills"
  | "skillsDiscovery"
  | "mcp"
  | "agents"
  | "universal"
  | "sessions"
  | "workspace"
  | "openclawEnv"
  | "openclawTools"
  | "openclawAgents"
  | "hermesMemory"
  | "codexRouter"
  | "cockpitDashboard"
  | "codexShutdown"
  | "codexUsage"
  | "openaiApi";

interface SyncStatusUpdatedPayload {
  source?: string;
  status?: string;
  error?: string;
}

const DEFAULT_DRAG_BAR_HEIGHT = isWindows() || isLinux() ? 0 : 28; // px
const HEADER_HEIGHT = 64; // px
const CODEX_RECOVERY_ROW_HEIGHT = 72; // px
const WIZARD_CHILD_PANEL_Z_INDEX_CLASS = "z-[140]";

const STORAGE_KEY = "cc-switch-last-app";
const getInitialApp = (): AppId => {
  const saved = localStorage.getItem(STORAGE_KEY) as AppId | null;
  if (saved && APP_IDS.includes(saved)) {
    return saved;
  }
  return "claude";
};

const VIEW_STORAGE_KEY = "cc-switch-last-view";
const VALID_VIEWS: View[] = [
  "providers",
  "settings",
  "prompts",
  "skills",
  "skillsDiscovery",
  "mcp",
  "agents",
  "universal",
  "sessions",
  "workspace",
  "openclawEnv",
  "openclawTools",
  "openclawAgents",
  "hermesMemory",
  "codexRouter",
  "cockpitDashboard",
  "codexShutdown",
  "codexUsage",
  "openaiApi",
];

export const getInitialView = (
  storage: Pick<Storage, "getItem"> = localStorage,
): View => {
  const saved = storage.getItem(VIEW_STORAGE_KEY);
  return VALID_VIEWS.find((view) => view === saved) ?? "cockpitDashboard";
};

function App() {
  useAdaptiveUiZoom();
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  useEffect(() => watchCodexProjectionProvider(queryClient), [queryClient]);
  const shownRecoveryOutcomeIds = useRef(new Set<string>());
  const [pendingRecoveryOutcomeIds, setPendingRecoveryOutcomeIds] = useState(
    () => new Set<string>(),
  );
  const [recoveryOutcomesLoaded, setRecoveryOutcomesLoaded] = useState(false);
  const codexConfigConsistency = useCodexConfigConsistency();

  const acknowledgeRecoveryOutcome = (outcome: RecoveryOutcome) => {
    void settingsApi
      .acknowledgeRecoveryOutcomes(outcome.generation, [outcome.id])
      .catch((error) => {
        console.debug("[App] Failed to acknowledge recovery outcome", error);
      });
  };

  const completeRecoveryOutcome = (outcome: RecoveryOutcome) => {
    setPendingRecoveryOutcomeIds((current) => {
      if (!current.has(outcome.id)) return current;
      const next = new Set(current);
      next.delete(outcome.id);
      return next;
    });
    acknowledgeRecoveryOutcome(outcome);
  };

  const showRecoveryOutcome = (outcome: RecoveryOutcome) => {
    if (
      outcome.severity === "info" ||
      shownRecoveryOutcomeIds.current.has(outcome.id)
    ) {
      return;
    }
    shownRecoveryOutcomeIds.current.add(outcome.id);
    setPendingRecoveryOutcomeIds((current) => {
      if (current.has(outcome.id)) return current;
      return new Set(current).add(outcome.id);
    });
    const title = t(`notifications.recovery.kind.${outcome.kind}`, {
      defaultValue: t("notifications.recovery.unknown"),
    });
    const nextStep = outcome.nextStep
      ? t(`notifications.recovery.nextStep.${outcome.nextStep}`, {
          defaultValue: t(
            "notifications.recovery.nextStep.reviewRecoveryResults",
          ),
        })
      : undefined;
    const description = [
      outcome.appType
        ? t("notifications.recovery.app", { app: outcome.appType })
        : undefined,
      nextStep,
    ]
      .filter(Boolean)
      .join(" ");
    const forceRestorePort = async () => {
      if (!outcome.appType) {
        toast.error(
          t("notifications.recovery.forceRestoreFailed", {
            error: t("common.unknown"),
          }),
        );
        return;
      }
      try {
        await proxyApi.forceReleaseProxyPortAndRestoreTakeover(outcome.appType);
        completeRecoveryOutcome(outcome);
        await Promise.all([
          queryClient.invalidateQueries({ queryKey: proxyKeys.status }),
          queryClient.invalidateQueries({
            queryKey: proxyKeys.takeoverStatus,
          }),
        ]);
        toast.success(t("notifications.recovery.forceRestoreSucceeded"));
      } catch (cause) {
        toast.error(
          t("notifications.recovery.forceRestoreFailed", {
            error: extractErrorMessage(cause),
          }),
        );
      }
    };
    const canForceRestorePort = outcome.kind === "portOwnedByUnknownOwner";
    const options = {
      id: `recovery-${outcome.id}`,
      description,
      duration: Infinity,
      closeButton: true,
      action: {
        label: canForceRestorePort
          ? t("notifications.recovery.forceRestoreTakeover")
          : t("notifications.recovery.openLogs"),
        onClick: () => {
          if (canForceRestorePort) {
            void forceRestorePort();
          } else {
            completeRecoveryOutcome(outcome);
            void settingsApi.openLogDir();
          }
        },
      },
      onDismiss: () => completeRecoveryOutcome(outcome),
    };
    if (outcome.severity === "error") {
      toast.error(title, options);
    } else {
      toast.warning(title, options);
    }
  };

  useTauriEvent<RecoveryOutcome>(
    "recovery-outcome-recorded",
    showRecoveryOutcome,
  );

  // 端口释放后接管已自动恢复：收起之前那条「端口被占用 / 启动接管失败」提示。
  useTauriEvent<{ appType?: string; ids?: string[] }>(
    "recovery-outcome-resolved",
    (payload) => {
      const ids = payload?.ids ?? [];
      if (ids.length === 0) return;
      setPendingRecoveryOutcomeIds((current) => {
        const next = new Set(current);
        for (const id of ids) {
          next.delete(id);
        }
        return next;
      });
      for (const id of ids) {
        toast.dismiss(`recovery-${id}`);
      }
    },
  );

  useEffect(() => {
    void settingsApi
      .getPendingRecoveryOutcomes()
      .then((outcomes) => outcomes.forEach(showRecoveryOutcome))
      .catch((error) => {
        console.debug("[App] Failed to read recovery outcomes", error);
      })
      .finally(() => setRecoveryOutcomesLoaded(true));
  }, [t]);

  const [activeApp, setActiveApp] = useState<AppId>(getInitialApp);
  const sharedFeatureApp: AppId =
    activeApp === "claude-desktop" ? "claude" : activeApp;
  const [currentView, setCurrentView] = useState<View>(getInitialView);
  const [initialCockpitSection, setInitialCockpitSection] =
    useState<CockpitDashboardSection>();
  const isMainPage =
    currentView === "cockpitDashboard" ||
    currentView === "providers" ||
    currentView === "codexShutdown";
  const [skillsDiscoverySource, setSkillsDiscoverySource] =
    useState<SkillsPageSource>("repos");
  const [settingsDefaultTab, setSettingsDefaultTab] =
    useState<SettingsTab>("general");
  const [settingsNavigationRevision, setSettingsNavigationRevision] =
    useState(0);
  const [codexRouterWorkspaceTarget, setCodexRouterWorkspaceTarget] = useState<{
    providerId?: string | null;
    tab: WorkspaceTab;
  }>({ tab: "status" });
  const [isAddOpen, setIsAddOpen] = useState(false);
  const [
    isCodexMultiRouterEntryChoiceOpen,
    setIsCodexMultiRouterEntryChoiceOpen,
  ] = useState(false);
  const [isOrchestrationProfilesOpen, setIsOrchestrationProfilesOpen] =
    useState(false);
  const [isCodexMultiRouterWizardOpen, setIsCodexMultiRouterWizardOpen] =
    useState(false);
  const [newlyCreatedCodexProviderIds, setNewlyCreatedCodexProviderIds] =
    useState<string[]>([]);
  const wizardProviderAddRef = useRef<{
    existingIds: Set<string>;
    savedIds: Set<string>;
  } | null>(null);
  const [openCodexHistoryRepair, setOpenCodexHistoryRepair] = useState(false);
  const [codexMultiRouterWizardMode, setCodexMultiRouterWizardMode] = useState<
    "create" | "edit"
  >("create");
  const [codexMultiRouterWizardPlanId, setCodexMultiRouterWizardPlanId] =
    useState<string>();
  const [isWindowMaximized, setIsWindowMaximized] = useState(false);
  const [mcpManagementBusy, setMcpManagementBusy] = useState(false);
  const [skillsManagementBusy, setSkillsManagementBusy] = useState(false);
  const [skillsNavigationBusy, setSkillsNavigationBusy] = useState(false);
  const [promptManagementBusy, setPromptManagementBusy] = useState(false);
  const [promptNavigationBusy, setPromptNavigationBusy] = useState(false);
  const [skillsCheckUpdatesState, setSkillsCheckUpdatesState] =
    useState<SkillsCheckUpdatesState>({
      isChecking: false,
      hasSkills: false,
    });

  useEffect(() => {
    localStorage.setItem(VIEW_STORAGE_KEY, currentView);
  }, [currentView]);

  // 启动时预加载本地预设表（WebDAV 同步的模型能力目录），供上下文推断同步查询。
  // 失败静默：调用方回退内置硬编码预设。
  useEffect(() => {
    void loadPresetCatalog();
  }, []);

  // Codex 专属工具页只在 Codex 应用语境下保留，避免切到其他应用后还停留在 Codex 工具。
  useEffect(() => {
    if (currentView === "mcp" && sharedFeatureApp === "pi") {
      setCurrentView("providers");
      return;
    }
    if (
      activeApp !== "codex" &&
      (currentView === "codexRouter" || currentView === "codexUsage")
    ) {
      setCurrentView("providers");
    }
  }, [activeApp, currentView]);

  const { data: settingsData, isFetched: settingsFetched } = useSettingsQuery();
  const useAppWindowControls =
    isLinux() && (settingsData?.useAppWindowControls ?? false);
  const dragBarHeight = useAppWindowControls ? 32 : DEFAULT_DRAG_BAR_HEIGHT;
  const showCodexRecoveryRibbon =
    activeApp === "codex" && currentView === "providers";
  const headerHeight =
    HEADER_HEIGHT + (showCodexRecoveryRibbon ? CODEX_RECOVERY_ROW_HEIGHT : 0);
  const contentTopOffset = dragBarHeight + headerHeight;
  const visibleApps: VisibleApps = {
    ...DEFAULT_VISIBLE_APPS,
    ...settingsData?.visibleApps,
  };

  const getFirstVisibleApp = (): AppId => {
    if (visibleApps.claude) return "claude";
    if (visibleApps["claude-desktop"]) return "claude-desktop";
    if (visibleApps.codex) return "codex";
    if (visibleApps.gemini) return "gemini";
    if (visibleApps.grokbuild) return "grokbuild";
    if (visibleApps.opencode) return "opencode";
    if (visibleApps.openclaw) return "openclaw";
    if (visibleApps.hermes) return "hermes";
    if (visibleApps.pi) return "pi";
    return "claude"; // fallback
  };

  useEffect(() => {
    if (!visibleApps[activeApp]) {
      setActiveApp(getFirstVisibleApp());
    }
  }, [visibleApps, activeApp]);

  // Fallback from sessions view when switching to an app without session support
  useEffect(() => {
    if (
      currentView === "sessions" &&
      sharedFeatureApp !== "claude" &&
      sharedFeatureApp !== "codex" &&
      sharedFeatureApp !== "grokbuild" &&
      sharedFeatureApp !== "opencode" &&
      sharedFeatureApp !== "openclaw" &&
      sharedFeatureApp !== "gemini" &&
      sharedFeatureApp !== "hermes" &&
      sharedFeatureApp !== "pi"
    ) {
      setCurrentView("providers");
    }
  }, [sharedFeatureApp, currentView]);

  const [editingProvider, setEditingProvider] = useState<Provider | null>(null);
  const [usageProvider, setUsageProvider] = useState<Provider | null>(null);
  const [confirmAction, setConfirmAction] = useState<{
    provider: Provider;
    action: "remove" | "delete";
  } | null>(null);
  const [envConflicts, setEnvConflicts] = useState<EnvConflict[]>([]);
  const [showEnvBanner, setShowEnvBanner] = useState(false);

  const effectiveEditingProvider = useLastValidValue(editingProvider);
  const effectiveUsageProvider = useLastValidValue(usageProvider);

  useUsageCacheBridge();
  useUsageEventBridge();
  useStreamRetryActivityBridge();

  const promptPanelRef = useRef<PromptPanelHandle>(null);
  const [promptPrimaryAction, setPromptPrimaryAction] =
    useState<PromptPrimaryAction>("prompt");
  const mcpPanelRef = useRef<any>(null);
  const skillsPageRef = useRef<any>(null);
  const unifiedSkillsPanelRef = useRef<any>(null);
  // 订阅未管理 Skill 的共享缓存（实际扫描由 UnifiedSkillsPanel 进入页面时触发）。
  // 这里 enabled 默认 false，仅用于「导入」按钮的绿点提示，不主动发起扫描。
  const { data: unmanagedSkills } = useScanUnmanagedSkills();
  const hasUnmanagedSkills = (unmanagedSkills?.length ?? 0) > 0;
  const addActionButtonClass =
    "bg-orange-500 hover:bg-orange-600 dark:bg-orange-500 dark:hover:bg-orange-600 text-white shadow-lg shadow-orange-500/30 dark:shadow-orange-500/40 rounded-full w-8 h-8";

  const {
    isRunning: isProxyRunning,
    takeoverStatus,
    status: proxyStatus,
  } = useProxyStatus();
  const proxyAppId = isProxyAppId(activeApp) ? activeApp : null;
  const currentAppUsesProxy =
    proxyAppId !== null || activeApp === "claude-desktop";
  const isCurrentAppTakeoverActive = proxyAppId
    ? takeoverStatus?.[proxyAppId] || false
    : false;
  const activeProviderId = useMemo(() => {
    if (!proxyAppId) return undefined;
    const target = proxyStatus?.active_targets?.find(
      (t) => t.app_type === proxyAppId,
    );
    return target?.provider_id;
  }, [proxyStatus?.active_targets, proxyAppId]);
  const codexActiveProviderId = useMemo(() => {
    const target = proxyStatus?.active_targets?.find(
      (t) => t.app_type === "codex",
    );
    return target?.provider_id;
  }, [proxyStatus?.active_targets]);
  const codexLocalRoutingNotice = useCodexLocalRoutingNotice(
    Boolean(isProxyRunning && takeoverStatus?.codex),
  );
  const hasCodexConfigConsistencyAttention =
    codexConfigConsistency.report?.state === "external_drift" ||
    codexConfigConsistency.report?.runtimeActivation?.state ===
      "restart_required";
  const hasFirstRunAttention =
    settingsData != null && settingsData.firstRunNoticeConfirmed !== true;
  const activeStartupAttention =
    !recoveryOutcomesLoaded || !settingsFetched
      ? null
      : pendingRecoveryOutcomeIds.size > 0
        ? "recovery"
        : hasCodexConfigConsistencyAttention
          ? "codex-config-consistency"
          : hasFirstRunAttention
            ? "first-run"
            : codexLocalRoutingNotice.isOpen
              ? "codex-local-routing"
              : null;

  const {
    data,
    error: providersQueryError,
    isLoading,
    refetch,
  } = useProvidersQuery(activeApp, {
    isProxyRunning: currentAppUsesProxy && isProxyRunning,
  });
  const {
    data: currentProviderId,
    error: currentProviderError,
    refetch: refetchCurrentProvider,
  } = useCurrentProviderQuery(activeApp, {
    isProxyRunning: currentAppUsesProxy && isProxyRunning,
  });
  const refetchProviderReads = useCallback(
    () => Promise.all([refetch(), refetchCurrentProvider()]),
    [refetch, refetchCurrentProvider],
  );
  const providers = useMemo(() => data?.providers ?? {}, [data]);
  const providerReadError = providersQueryError ?? currentProviderError;
  const providerLoadError = providerReadError
    ? extractErrorMessage(providerReadError)
    : null;
  const providerLoadErrorMessage = providerLoadError
    ? t("provider.loadFailed", {
        defaultValue:
          "Provider data could not be loaded. Existing data is preserved; retry to reconnect.",
      }) + ` (${providerLoadError})`
    : null;
  const needsCodexEditorInventory = useMemo(
    () =>
      activeApp === "codex" &&
      Object.values(providers).some(isCodexProtocolSetMember),
    [activeApp, providers],
  );
  const editorInventory = useCodexEditorProvidersQuery(
    needsCodexEditorInventory &&
      (currentView === "codexRouter" ||
        isCodexMultiRouterEntryChoiceOpen ||
        isCodexMultiRouterWizardOpen),
  );
  const codexEditorLoading =
    activeApp === "codex" &&
    ((!data && !providersQueryError) ||
      (needsCodexEditorInventory && editorInventory.isPending));
  const codexEditorError =
    needsCodexEditorInventory && editorInventory.isError
      ? t("codexProviderUi.editorUnsafe", {
          defaultValue:
            "Protocol adaptation could not be safely restored. Check the model source configuration and retry.",
        })
      : !data
        ? providerLoadErrorMessage
        : null;
  const retryCodexEditorRead = () =>
    void (needsCodexEditorInventory ? editorInventory.refetch() : refetch());
  const codexWizardProviders = useMemo(
    () =>
      activeApp === "codex"
        ? needsCodexEditorInventory
          ? Object.values(editorInventory.data ?? {})
          : Object.values(providers)
        : [],
    [activeApp, providers, needsCodexEditorInventory, editorInventory.data],
  );
  const codexRoutingPlans = useMemo(
    () => codexWizardProviders.filter(isRoutingPlan),
    [codexWizardProviders],
  );
  const isOpenClawView =
    activeApp === "openclaw" &&
    (currentView === "providers" ||
      currentView === "workspace" ||
      currentView === "sessions" ||
      currentView === "openclawEnv" ||
      currentView === "openclawTools" ||
      currentView === "openclawAgents");
  const { data: openclawHealthWarnings = [] } =
    useOpenClawHealth(isOpenClawView);
  const hasSkillsSupport = sharedFeatureApp !== "openclaw";
  const hasMcpSupport = sharedFeatureApp !== "pi";
  const hasSessionSupport =
    sharedFeatureApp === "claude" ||
    sharedFeatureApp === "codex" ||
    sharedFeatureApp === "grokbuild" ||
    sharedFeatureApp === "opencode" ||
    sharedFeatureApp === "openclaw" ||
    sharedFeatureApp === "gemini" ||
    sharedFeatureApp === "hermes" ||
    sharedFeatureApp === "pi";

  const {
    addProvider,
    updateProvider,
    switchProvider,
    deleteProvider,
    saveUsageScript,
    setAsDefaultModel,
    isLoading: providerActionLoading,
  } = useProviderActions(
    activeApp,
    currentAppUsesProxy && isProxyRunning,
    isProxyRunning && isCurrentAppTakeoverActive,
  );

  const disableOmoMutation = useDisableCurrentOmo();
  const handleDisableOmo = () => {
    disableOmoMutation.mutate(undefined, {
      onSuccess: () => {
        toast.success(t("omo.disabled", { defaultValue: "OMO disabled" }));
      },
      onError: (error: Error) => {
        toast.error(
          t("omo.disableFailed", {
            defaultValue: "Failed to disable OMO: {{error}}",
            error: extractErrorMessage(error),
          }),
        );
      },
    });
  };

  const disableOmoSlimMutation = useDisableCurrentOmoSlim();
  const handleDisableOmoSlim = () => {
    disableOmoSlimMutation.mutate(undefined, {
      onSuccess: () => {
        toast.success(t("omo.disabled", { defaultValue: "OMO disabled" }));
      },
      onError: (error: Error) => {
        toast.error(
          t("omo.disableFailed", {
            defaultValue: "Failed to disable OMO: {{error}}",
            error: extractErrorMessage(error),
          }),
        );
      },
    });
  };

  useTauriEvent<ProviderSwitchEvent>("provider-switched", (event) => {
    if (event.appType === "pi") {
      void invalidatePiProviderCaches(queryClient).catch(() => undefined);
    } else if (event.appType === "codex") {
      void refreshCodexProviderSelectionAfterSwitch(
        queryClient,
        event.providerId,
      ).catch(() => undefined);
    } else if (event.appType === activeApp) {
      void refetchProviderReads().catch(() => undefined);
    }
  });

  useTauriEvent("universal-provider-synced", async () => {
    await queryClient.invalidateQueries({ queryKey: ["providers"] });
    await reconcileCodexProjectionCaches(queryClient);
    try {
      await providersApi.updateTrayMenu();
    } catch (error) {
      console.error("[App] Failed to update tray menu", error);
    }
  });

  useTauriEvent<ProfileAppliedEvent>("profile-applied", (event) =>
    refreshProfileAppliedEvent(queryClient, event),
  );

  useTauriEvent<SyncStatusUpdatedPayload | null | undefined>(
    "webdav-sync-status-updated",
    async (payload) => {
      const statusPayload = payload ?? {};
      await queryClient.invalidateQueries({ queryKey: ["settings"] });
      if (statusPayload.source !== "auto" || statusPayload.status !== "error") {
        return;
      }
      toast.error(
        t("settings.webdavSync.autoSyncFailedToast", {
          error: statusPayload.error || t("common.unknown"),
        }),
      );
    },
  );

  useTauriEvent<SyncStatusUpdatedPayload | null | undefined>(
    "s3-sync-status-updated",
    async (payload) => {
      const statusPayload = payload ?? {};
      await queryClient.invalidateQueries({ queryKey: ["settings"] });
      if (statusPayload.source !== "auto" || statusPayload.status !== "error") {
        return;
      }
      toast.error(
        t("settings.s3Sync.autoSyncFailedToast", {
          error: statusPayload.error || t("common.unknown"),
        }),
      );
    },
  );

  useEffect(() => {
    let active = true;
    void settingsApi
      .detectCodexPluginRegistration()
      .then((plugins) => {
        if (!active || plugins.length === 0) return;
        const plugin = plugins[0];
        toast.warning(
          `Codex plugin ${plugin.name}@${plugin.version} is not registered in your personal marketplace.`,
          {
            duration: Infinity,
            closeButton: true,
            action: {
              label: "Fix registration",
              onClick: () => {
                void settingsApi
                  .repairCodexPluginRegistration(plugin.id)
                  .then(() => {
                    toast.success(
                      `Codex plugin ${plugin.name} registration fixed.`,
                      {
                        closeButton: true,
                      },
                    );
                  })
                  .catch((error) => {
                    toast.error(
                      `Failed to fix Codex plugin ${plugin.name} registration: ${extractErrorMessage(error)}`,
                      { closeButton: true },
                    );
                  });
              },
            },
          },
        );
      })
      .catch((error) => {
        console.debug(
          "[App] Failed to inspect Codex plugin registration",
          error,
        );
      });

    return () => {
      active = false;
    };
  }, []);

  useTauriEvent<{ appType: string; providerName: string }>(
    "proxy-official-warning",
    (payload) => {
      toast.warning(
        t("notifications.proxyOfficialWarning", {
          name: payload.providerName,
          defaultValue: `The current provider ${payload.providerName} is official. Switch to a third-party provider before enabling proxy takeover.`,
        }),
        { duration: 8000 },
      );
    },
  );

  useEffect(() => {
    let active = true;
    let unlistenResize: (() => void) | undefined;

    const setupWindowStateSync = async () => {
      try {
        const currentWindow = getCurrentWindow();
        const syncWindowMaximizedState = async () => {
          if (!active) return;
          const maximized = await currentWindow.isMaximized();
          if (active) {
            setIsWindowMaximized(maximized);
          }
        };

        await syncWindowMaximizedState();
        if (!active) return;
        const off = await currentWindow.onResized(() => {
          void syncWindowMaximizedState();
        });
        if (active) {
          unlistenResize = off;
        } else {
          off();
        }
      } catch (error) {
        console.error("[App] Failed to sync window maximized state", error);
      }
    };

    void setupWindowStateSync();
    return () => {
      active = false;
      unlistenResize?.();
    };
  }, []);

  useEffect(() => {
    // settingsData 未加载时跳过，避免用 fallback false 覆盖 Rust 侧已设好的装饰状态
    if (!settingsData) return;

    const syncWindowDecorations = async () => {
      try {
        await getCurrentWindow().setDecorations(!useAppWindowControls);
      } catch (error) {
        console.error("[App] Failed to update window decorations", error);
      }
    };

    void syncWindowDecorations();
  }, [useAppWindowControls, settingsData]);

  useEffect(() => {
    const checkEnvOnStartup = async () => {
      try {
        const allConflicts = await checkAllEnvConflicts();
        const flatConflicts = Object.values(allConflicts).flat();

        if (flatConflicts.length > 0) {
          setEnvConflicts(flatConflicts);
          const dismissed = sessionStorage.getItem("env_banner_dismissed");
          if (!dismissed) {
            setShowEnvBanner(true);
          }
        }
      } catch (error) {
        console.error(
          "[App] Failed to check environment conflicts on startup:",
          error,
        );
      }
    };

    checkEnvOnStartup();
  }, []);

  useEffect(() => {
    const checkMigration = async () => {
      try {
        const migrated = await invoke<boolean>("get_migration_result");
        if (migrated) {
          toast.success(
            t("migration.success", {
              defaultValue: "Configuration migrated successfully",
            }),
            { closeButton: true },
          );
        }
      } catch (error) {
        console.error("[App] Failed to check migration result:", error);
      }
    };

    checkMigration();
  }, [t]);

  useEffect(() => {
    const checkSkillsMigration = async () => {
      try {
        const result = await invoke<{ count: number; error?: string } | null>(
          "get_skills_migration_result",
        );
        if (result?.error) {
          toast.error(t("migration.skillsFailed"), {
            description: t("migration.skillsFailedDescription"),
            closeButton: true,
          });
          console.error("[App] Skills SSOT migration failed:", result.error);
          return;
        }
        if (result && result.count > 0) {
          toast.success(t("migration.skillsSuccess", { count: result.count }), {
            closeButton: true,
          });
          await queryClient.invalidateQueries({ queryKey: ["skills"] });
        }
      } catch (error) {
        console.error("[App] Failed to check skills migration result:", error);
      }
    };

    checkSkillsMigration();
  }, [t, queryClient]);

  useEffect(() => {
    const checkEnvOnSwitch = async () => {
      try {
        const conflicts = await checkEnvConflicts(activeApp);

        if (conflicts.length > 0) {
          setEnvConflicts((prev) => {
            const existingKeys = new Set(
              prev.map((c) => `${c.varName}:${c.sourcePath}`),
            );
            const newConflicts = conflicts.filter(
              (c) => !existingKeys.has(`${c.varName}:${c.sourcePath}`),
            );
            return [...prev, ...newConflicts];
          });
          const dismissed = sessionStorage.getItem("env_banner_dismissed");
          if (!dismissed) {
            setShowEnvBanner(true);
          }
        }
      } catch (error) {
        console.error(
          "[App] Failed to check environment conflicts on app switch:",
          error,
        );
      }
    };

    checkEnvOnSwitch();
  }, [activeApp]);

  const currentViewRef = useRef(currentView);
  const navigationRevisionRef = useRef(0);
  const managementBusy =
    mcpManagementBusy || skillsNavigationBusy || promptNavigationBusy;
  const managementBusyRef = useRef(false);
  managementBusyRef.current = managementBusy;

  useEffect(() => {
    currentViewRef.current = currentView;
  }, [currentView]);

  useEffect(() => {
    navigationRevisionRef.current += 1;
  }, [activeApp, currentView]);

  useEffect(() => {
    const handleOpenSettingsTab = (event: Event) => {
      const tab = (event as CustomEvent<{ tab?: string }>).detail?.tab;
      setEditingProvider(null);
      setSettingsDefaultTab(normalizeSettingsTab(tab));
      setSettingsNavigationRevision((revision) => revision + 1);
      setCurrentView("settings");
    };
    window.addEventListener(OPEN_SETTINGS_TAB_EVENT, handleOpenSettingsTab);
    return () =>
      window.removeEventListener(
        OPEN_SETTINGS_TAB_EVENT,
        handleOpenSettingsTab,
      );
  }, []);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "," && (event.metaKey || event.ctrlKey)) {
        if (managementBusyRef.current) {
          event.preventDefault();
          return;
        }
        event.preventDefault();
        setCurrentView("settings");
        return;
      }

      if (event.key !== "Escape" || event.defaultPrevented) return;

      if (document.body.style.overflow === "hidden") return;

      const view = currentViewRef.current;
      if (view === "providers") return;
      if (managementBusyRef.current) return;

      if (isTextEditableTarget(event.target)) return;

      event.preventDefault();
      setCurrentView(view === "skillsDiscovery" ? "skills" : "providers");
    };

    window.addEventListener("keydown", handleKeyDown);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
    };
  }, []);

  const [launchDashboardOpen, setLaunchDashboardOpen] = useState(false);
  const openHermesWebUI = useOpenHermesWebUI(() =>
    setLaunchDashboardOpen(true),
  );

  const handleOpenWebsite = async (url: string) => {
    try {
      await settingsApi.openExternal(url);
    } catch (error) {
      const detail =
        extractErrorMessage(error) ||
        t("notifications.openLinkFailed", {
          defaultValue: "Failed to open link",
        });
      toast.error(detail);
    }
  };

  const handleEditProvider = async ({
    provider,
    originalId,
    teDescriptor,
  }: {
    provider: Provider;
    originalId?: string;
    teDescriptor?: import("@/lib/api/providers").TeStaticProviderDescriptor;
  }) => {
    await updateProvider(provider, originalId, teDescriptor);
    setEditingProvider(null);
  };

  /**
   * 删除当前 Codex MultiRouter 前先切到一个普通 Codex provider。
   *
   * 后端会保护当前 provider 不能被删除；MultiRouter 又经常正是当前 provider。
   * 这里在用户确认删除后做一次最小 fallback 切换，释放 current provider 绑定，
   * 再复用原有 delete_provider 路径，避免绕过后端保护。
   */
  const switchAwayFromCurrentCodexRouterBeforeDelete = async (
    provider: Provider,
  ): Promise<"ready" | "switched" | "blocked"> => {
    if (activeApp !== "codex" || !isRoutingPlan(provider)) return "ready";
    let currentId = currentProviderId;
    if (currentId === undefined || currentProviderError) {
      currentId = await queryClient.fetchQuery({
        ...currentProviderQueryOptions(activeApp),
        staleTime: 0,
      });
    }
    if (currentId === undefined) return "blocked";
    if (provider.id !== currentId) return "ready";

    const fallbackProvider = Object.values(providers)
      .filter((candidate) => candidate.id !== provider.id)
      .filter((candidate) => !isRoutingPlan(candidate))
      .sort((a, b) => {
        const officialA = a.category === "official" ? 0 : 1;
        const officialB = b.category === "official" ? 0 : 1;
        return officialA - officialB || a.name.localeCompare(b.name);
      })[0];

    if (!fallbackProvider) {
      throw new Error(
        "Keep at least one regular Codex provider as a fallback before deleting the current MultiRouter.",
      );
    }

    await providersApi.switch(fallbackProvider.id, "codex");
    await queryClient.invalidateQueries({ queryKey: ["proxyStatus"] });
    toast.info(
      `Switched to ${fallbackProvider.name}; deleting the current MultiRouter.`,
      { closeButton: true },
    );
    return "switched";
  };

  const handleConfirmAction = async () => {
    if (!confirmAction) return;
    const { provider, action } = confirmAction;

    if (action === "remove") {
      // Remove from live config only (for additive mode apps like OpenCode/OpenClaw)
      // Does NOT delete from database - provider remains in the list
      try {
        await providersApi.removeFromLiveConfig(provider.id, activeApp);
      } catch (error) {
        if (activeApp === "pi") {
          void invalidatePiProviderCaches(queryClient).catch(() => undefined);
        }
        toast.error(t("notifications.removeFromConfigFailed"), {
          description: extractErrorMessage(error) || t("common.unknown"),
          closeButton: true,
        });
        return;
      }
      if (activeApp === "pi") {
        await invalidatePiProviderCaches(queryClient);
      }
      // Invalidate queries to refresh the isInConfig state
      if (activeApp === "opencode") {
        await queryClient.invalidateQueries({
          queryKey: ["opencodeLiveProviderIds"],
        });
      } else if (activeApp === "openclaw") {
        await queryClient.invalidateQueries({
          queryKey: openclawKeys.liveProviderIds,
        });
        await queryClient.invalidateQueries({
          queryKey: openclawKeys.health,
        });
      } else if (activeApp === "hermes") {
        await queryClient.invalidateQueries({
          queryKey: hermesKeys.liveProviderIds,
        });
      }
      toast.success(
        activeApp === "pi"
          ? t("pi.provider.removed", { defaultValue: "Removed from Pi" })
          : t("notifications.removeFromConfigSuccess", {
              defaultValue: "Removed from configuration",
            }),
        { closeButton: true },
      );
    } else {
      let fallback;
      try {
        fallback = await switchAwayFromCurrentCodexRouterBeforeDelete(provider);
      } catch (error) {
        toast.error(extractErrorMessage(error));
        return;
      }
      if (fallback === "blocked") return;

      try {
        await deleteProvider(provider.id);
      } catch {
        if (fallback === "switched") {
          // A successful delete refreshes both inventory and current selection.
          // On failure, read them back because the fallback switch committed.
          await refreshCodexProviderWriteViews(queryClient);
        }
        return;
      }
    }
    setConfirmAction(null);
  };

  const generateUniqueProviderCopyKey = (
    originalKey: string,
    existingKeys: string[],
  ): string => {
    const baseKey = `${originalKey}-copy`;

    if (!existingKeys.includes(baseKey)) {
      return baseKey;
    }

    let counter = 2;
    while (existingKeys.includes(`${baseKey}-${counter}`)) {
      counter++;
    }
    return `${baseKey}-${counter}`;
  };

  const handleDuplicateProvider = async (provider: Provider) => {
    const newSortIndex =
      provider.sortIndex !== undefined ? provider.sortIndex + 1 : undefined;

    const duplicatedProvider: Omit<Provider, "id" | "createdAt"> & {
      providerKey?: string;
      addToLive?: boolean;
    } = {
      name: `${provider.name} copy`,
      settingsConfig: deepClone(provider.settingsConfig),
      websiteUrl: provider.websiteUrl,
      category: provider.category,
      sortIndex: newSortIndex, // 复制原 sortIndex + 1
      meta: provider.meta ? deepClone(provider.meta) : undefined,
      icon: provider.icon,
      iconColor: provider.iconColor,
    };

    if (
      activeApp === "opencode" ||
      activeApp === "openclaw" ||
      activeApp === "hermes" ||
      activeApp === "pi"
    ) {
      let liveProviderIds: string[] = [];
      try {
        liveProviderIds =
          activeApp === "opencode"
            ? await queryClient.ensureQueryData({
                queryKey: ["opencodeLiveProviderIds"],
                queryFn: () => providersApi.getOpenCodeLiveProviderIds(),
              })
            : activeApp === "openclaw"
              ? await queryClient.ensureQueryData({
                  queryKey: openclawKeys.liveProviderIds,
                  queryFn: () => providersApi.getOpenClawLiveProviderIds(),
                })
              : activeApp === "hermes"
                ? await queryClient.ensureQueryData({
                    queryKey: hermesKeys.liveProviderIds,
                    queryFn: () => providersApi.getHermesLiveProviderIds(),
                  })
                : (
                    await queryClient.ensureQueryData({
                      queryKey: ["pi", "currentState"],
                      queryFn: () => piApi.getCurrentState(),
                    })
                  ).enabledProviderIds;
      } catch (error) {
        console.error(
          "[App] Failed to load live provider IDs for duplication",
          error,
        );
        const errorMessage = extractErrorMessage(error);
        toast.error(
          t("provider.duplicateLiveIdsLoadFailed", {
            defaultValue:
              "Failed to read the provider identifier from configuration. Fix the configuration and try again.",
          }) + (errorMessage ? `: ${errorMessage}` : ""),
        );
        return;
      }
      const existingKeys = Array.from(
        new Set([...Object.keys(providers), ...liveProviderIds]),
      );
      duplicatedProvider.providerKey = generateUniqueProviderCopyKey(
        provider.id,
        existingKeys,
      );
      duplicatedProvider.addToLive = false;
    }

    if (provider.sortIndex !== undefined) {
      const updates = Object.values(providers)
        .filter(
          (p) =>
            p.sortIndex !== undefined &&
            p.sortIndex >= newSortIndex! &&
            p.id !== provider.id,
        )
        .map((p) => ({
          id: p.id,
          sortIndex: p.sortIndex! + 1,
        }));

      if (updates.length > 0) {
        try {
          await providersApi.updateSortOrder(updates, activeApp);
        } catch (error) {
          console.error("[App] Failed to update sort order", error);
          toast.error(
            t("provider.sortUpdateFailed", {
              defaultValue: "Failed to update ordering",
            }),
          );
          return; // Do not continue adding when ordering update fails.
        }
      }
    }

    await addProvider(duplicatedProvider);
  };

  const handleOpenTerminal = async (provider: Provider) => {
    try {
      const selectedDir = await settingsApi.pickDirectory();
      if (!selectedDir) {
        return;
      }

      await providersApi.openTerminal(provider.id, activeApp, {
        cwd: selectedDir,
      });
      toast.success(
        t("provider.terminalOpened", {
          defaultValue: "Terminal opened",
        }),
      );
    } catch (error) {
      console.error("[App] Failed to open terminal", error);
      const errorMessage = extractErrorMessage(error);
      toast.error(
        t("provider.terminalOpenFailed", {
          defaultValue: "Failed to open terminal",
        }) + (errorMessage ? `: ${errorMessage}` : ""),
      );
    }
  };

  // MultiRouter provider 只能在专用工作台里编辑，避免落入通用 Provider 表单后走到旧 route 编辑器。
  const openCodexRouterWorkspace = (
    provider?: Provider | null,
    tab: WorkspaceTab = "routes",
  ) => {
    setActiveApp("codex");
    setCodexRouterWorkspaceTarget({
      providerId: provider?.id ?? null,
      tab,
    });
    setEditingProvider(null);
    setCurrentView("codexRouter");
  };

  // 从首页 CTA 进入入口选择面板；用户可以随时退出，也可以选择引导或直接进入工作台。
  const handleStartCodexMultiRouterWizard = () => {
    setActiveApp("codex");
    setCurrentView("providers");
    setIsCodexMultiRouterEntryChoiceOpen(true);
    void queryClient
      .invalidateQueries({ queryKey: ["providers", "codex"] })
      .catch((error) => {
        console.error("[App] Failed to refresh Codex providers", error);
      });
  };

  const handleCreateCodexMultiRouter = () => {
    if (codexEditorLoading) return;
    if (codexEditorError) {
      toast.error(codexEditorError);
      return;
    }
    setActiveApp("codex");
    setCodexMultiRouterWizardMode("create");
    setCodexMultiRouterWizardPlanId(undefined);
    setNewlyCreatedCodexProviderIds([]);
    setIsCodexMultiRouterEntryChoiceOpen(false);
    setIsCodexMultiRouterWizardOpen(true);
  };

  const handleEditCodexMultiRouter = (provider: Provider) => {
    if (codexEditorLoading) return;
    if (codexEditorError) {
      toast.error(codexEditorError);
      return;
    }
    setActiveApp("codex");
    setCodexMultiRouterWizardMode("edit");
    setCodexMultiRouterWizardPlanId(provider.id);
    setNewlyCreatedCodexProviderIds([]);
    setIsCodexMultiRouterEntryChoiceOpen(false);
    setIsCodexMultiRouterWizardOpen(true);
  };

  // 用户选择跳过引导时直接进入 MultiRouter 状态页；没有已保存方案时打开工作台空状态。
  const handleOpenCodexMultiRouterWorkspaceDirectly = () => {
    const existingPlan = Object.values(providers).find((provider) =>
      isRoutingPlan(provider),
    );
    setIsCodexMultiRouterEntryChoiceOpen(false);
    openCodexRouterWorkspace(existingPlan ?? null, "status");
  };

  const handleOpenOrchestrationProfiles = () => {
    setIsCodexMultiRouterEntryChoiceOpen(false);
    setActiveApp("codex");
    setIsOrchestrationProfilesOpen(true);
  };

  // 目标 Provider 的 switch 路径会在同一个后端切换锁内启动代理并完成接管；
  // 这里不能先接管当前 Provider，否则会短暂写入错误的模型目录与 managed roles。
  const handleEnableCodexMultiRouterPlan = async (provider: Provider) => {
    const navigationRevision = navigationRevisionRef.current;
    setActiveApp("codex");
    await enableCodexMultiRouterPlan(provider, switchProvider);
    if (navigationRevisionRef.current !== navigationRevision) {
      return;
    }
    openCodexRouterWorkspace(provider, "status");
    void queryClient
      .invalidateQueries({ queryKey: usageKeys.all })
      .catch((error) => {
        console.error("[App] Failed to refresh Codex MultiRouter usage", error);
      });
  };

  // Provider 列表也是启用入口。schema v1 必须先进入带 preview/token/revision
  // 的编辑向导，不能绕过显式迁移直接 switch；schema v2 才允许原子启用。
  const handleSwitchProviderFromList = (provider: Provider) => {
    if (activeApp === "codex" && isRoutingPlan(provider)) {
      const routing = provider.settingsConfig?.codexRouting as
        { schemaVersion?: number } | undefined;
      if (routing?.schemaVersion !== 2) {
        handleEditCodexMultiRouter(provider);
        return;
      }
      return handleEnableCodexMultiRouterPlan(provider);
    }
    return switchProvider(provider);
  };

  const notifyWindowControlError = (error: unknown) => {
    toast.error(
      t("notifications.windowControlFailed", {
        defaultValue: "Window control failed: {{error}}",
        error: extractErrorMessage(error),
      }),
    );
  };

  const handleWindowMinimize = async () => {
    try {
      await getCurrentWindow().minimize();
    } catch (error) {
      console.error("[App] Failed to minimize window", error);
      notifyWindowControlError(error);
    }
  };

  const handleWindowToggleMaximize = async () => {
    try {
      const currentWindow = getCurrentWindow();
      await currentWindow.toggleMaximize();
      setIsWindowMaximized(await currentWindow.isMaximized());
    } catch (error) {
      console.error("[App] Failed to toggle maximize", error);
      notifyWindowControlError(error);
    }
  };

  const handleWindowClose = async () => {
    try {
      await getCurrentWindow().close();
    } catch (error) {
      console.error("[App] Failed to close window", error);
      notifyWindowControlError(error);
    }
  };

  const handleOpenSkillsDiscovery = () => {
    setSkillsDiscoverySource("repos");
    setCurrentView("skillsDiscovery");
  };

  const openCockpitDashboard = (section?: CockpitDashboardSection) => {
    setInitialCockpitSection(section);
    setCurrentView("cockpitDashboard");
  };

  const renderContent = () => {
    const content = (() => {
      switch (currentView) {
        case "settings":
          return (
            <SettingsPage
              open={true}
              onOpenChange={() => setCurrentView("providers")}
              onOpenCockpitDashboard={openCockpitDashboard}
              defaultTab={settingsDefaultTab}
              navigationRevision={settingsNavigationRevision}
            />
          );
        case "prompts":
          return (
            <PromptPanel
              ref={promptPanelRef}
              open={true}
              onOpenChange={() => setCurrentView("providers")}
              appId={sharedFeatureApp}
              onInteractionBlockedChange={setPromptManagementBusy}
              onNavigationBlockedChange={setPromptNavigationBusy}
              onPrimaryActionChange={setPromptPrimaryAction}
            />
          );
        case "hermesMemory":
          return <HermesMemoryPanel />;
        case "openaiApi":
          return <OpenAICompatibleApiPage />;
        case "cockpitDashboard":
          return (
            <div className="h-full overflow-y-auto px-6 py-4">
              <CockpitDashboardPage
                initialSection={initialCockpitSection}
                onOpenRecoverySettings={() => openSettingsTab("connections")}
              />
            </div>
          );
        case "codexRouter": {
          if (codexEditorLoading || codexEditorError) {
            const providerStatus = codexEditorLoading ? (
              <div role="status" className="flex items-center gap-2">
                <Loader2 aria-hidden="true" className="size-4 animate-spin" />
                {t("common.loading")}
              </div>
            ) : (
              <div role="alert" className="flex flex-wrap items-center gap-3">
                <span className="min-w-0 break-words">{codexEditorError}</span>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={retryCodexEditorRead}
                >
                  {t("common.retry", { defaultValue: "Retry" })}
                </Button>
              </div>
            );
            return (
              <div className="h-full space-y-4 overflow-y-auto px-6 py-4">
                {providerStatus}
                {codexRouterWorkspaceTarget.tab === "status" && (
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => openCockpitDashboard()}
                    className="gap-2"
                  >
                    <Activity className="size-4" aria-hidden="true" />
                    {t("cockpitDashboard.title")}
                  </Button>
                )}
              </div>
            );
          }
          return (
            <CodexRouterWorkspacePage
              providers={codexWizardProviders}
              providerLoadError={providerLoadErrorMessage}
              onRetryProviderLoad={() => void refetchProviderReads()}
              proxyStatus={proxyStatus}
              isProxyRunning={isProxyRunning}
              isCodexTakeoverActive={Boolean(takeoverStatus?.codex)}
              activeProviderId={codexActiveProviderId}
              initialProviderId={codexRouterWorkspaceTarget.providerId}
              initialTab={codexRouterWorkspaceTarget.tab}
              onOpenCockpitDashboard={() => openCockpitDashboard()}
              onEditProvider={(provider) => {
                if (isRoutingPlan(provider)) {
                  openCodexRouterWorkspace(provider, "routes");
                  return;
                }
                setEditingProvider(provider);
              }}
              onCreateProvider={() => {
                setActiveApp("codex");
                setIsAddOpen(true);
              }}
              onDeletePlan={(provider) =>
                setConfirmAction({ provider, action: "delete" })
              }
            />
          );
        }
        case "codexUsage":
          return <CodexUsagePage />;
        case "codexShutdown":
          return <CodexShutdownPage />;
        case "skills":
          return (
            <UnifiedSkillsPanel
              ref={unifiedSkillsPanelRef}
              onOpenDiscovery={handleOpenSkillsDiscovery}
              onInteractionBlockedChange={setSkillsManagementBusy}
              onNavigationBlockedChange={setSkillsNavigationBusy}
              onCheckUpdatesStateChange={setSkillsCheckUpdatesState}
              currentApp={
                sharedFeatureApp === "openclaw" ? "claude" : sharedFeatureApp
              }
            />
          );
        case "skillsDiscovery":
          return (
            <SkillsPage
              ref={skillsPageRef}
              initialApp={
                sharedFeatureApp === "openclaw" ? "claude" : sharedFeatureApp
              }
              onSourceChange={setSkillsDiscoverySource}
            />
          );
        case "mcp":
          return (
            <UnifiedMcpPanel
              ref={mcpPanelRef}
              onOpenChange={() => setCurrentView("providers")}
              onInteractionBlockedChange={setMcpManagementBusy}
            />
          );
        case "agents":
          return (
            <AgentsPanel onOpenChange={() => setCurrentView("providers")} />
          );
        case "universal":
          return (
            <div className="px-6 pt-4">
              <UniversalProviderPanel />
            </div>
          );

        case "sessions":
          return (
            <SessionManagerPage
              key={sharedFeatureApp}
              appId={sharedFeatureApp}
              initialCodexHistoryRepair={
                sharedFeatureApp === "codex" && openCodexHistoryRepair
              }
              onInitialCodexHistoryRepairConsumed={() =>
                setOpenCodexHistoryRepair(false)
              }
            />
          );
        case "workspace":
          return <WorkspaceFilesPanel />;
        case "openclawEnv":
          return <EnvPanel />;
        case "openclawTools":
          return <ToolsPanel />;
        case "openclawAgents":
          return <AgentsDefaultsPanel />;
        default:
          return (
            <div className="flex min-h-0 flex-1 flex-col px-6">
              <div className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden px-1 pb-4">
                <AnimatePresence mode="wait">
                  <motion.div
                    key={activeApp}
                    initial={{ opacity: 0 }}
                    animate={{ opacity: 1 }}
                    exit={{ opacity: 0 }}
                    transition={{ duration: 0.15 }}
                    className="space-y-4"
                  >
                    {providerLoadErrorMessage && (
                      <div
                        role="alert"
                        className="flex items-center justify-between gap-3 rounded-lg border border-amber-300 bg-amber-50 px-4 py-3 text-sm text-amber-900 dark:border-amber-700/60 dark:bg-amber-950/30 dark:text-amber-100"
                      >
                        <span>{providerLoadErrorMessage}</span>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          className="shrink-0 gap-2"
                          onClick={() => void refetchProviderReads()}
                          title={t("common.retry", { defaultValue: "Retry" })}
                        >
                          <RefreshCw className="h-4 w-4" />
                          {t("common.retry", { defaultValue: "Retry" })}
                        </Button>
                      </div>
                    )}
                    {activeApp === "codex" && (
                      <OrchestrationSummaryCard
                        onOpen={handleOpenOrchestrationProfiles}
                      />
                    )}
                    <ProviderList
                      providers={providers}
                      currentProviderId={currentProviderId ?? ""}
                      appId={activeApp}
                      isLoading={isLoading || providerActionLoading}
                      isProxyRunning={currentAppUsesProxy && isProxyRunning}
                      isProxyTakeover={
                        isProxyRunning && isCurrentAppTakeoverActive
                      }
                      activeProviderId={activeProviderId}
                      onSwitch={handleSwitchProviderFromList}
                      onEdit={(provider) => {
                        if (activeApp === "codex" && isRoutingPlan(provider)) {
                          openCodexRouterWorkspace(provider, "routes");
                          return;
                        }
                        setEditingProvider(provider);
                      }}
                      onDelete={(provider) =>
                        setConfirmAction({ provider, action: "delete" })
                      }
                      onRemoveFromConfig={
                        activeApp === "opencode" ||
                        activeApp === "openclaw" ||
                        activeApp === "hermes" ||
                        activeApp === "pi"
                          ? (provider) =>
                              setConfirmAction({ provider, action: "remove" })
                          : undefined
                      }
                      onDisableOmo={
                        activeApp === "opencode" ? handleDisableOmo : undefined
                      }
                      onDisableOmoSlim={
                        activeApp === "opencode"
                          ? handleDisableOmoSlim
                          : undefined
                      }
                      onDuplicate={handleDuplicateProvider}
                      onConfigureUsage={setUsageProvider}
                      onOpenWebsite={handleOpenWebsite}
                      onOpenTerminal={
                        activeApp === "claude" ? handleOpenTerminal : undefined
                      }
                      onCreate={() => setIsAddOpen(true)}
                      onStartCodexMultiRouterWizard={
                        activeApp === "codex"
                          ? handleStartCodexMultiRouterWizard
                          : undefined
                      }
                      onSetAsDefault={
                        activeApp === "openclaw"
                          ? setAsDefaultModel
                          : activeApp === "hermes"
                            ? switchProvider
                            : undefined
                      }
                    />
                  </motion.div>
                </AnimatePresence>
              </div>
            </div>
          );
      }
    })();

    return (
      <AnimatePresence mode="wait">
        <motion.div
          key={currentView}
          className={cn(
            "flex-1 min-h-0",
            currentView === "providers" && "flex flex-col",
          )}
          initial={{ opacity: 0 }}
          animate={{ opacity: 1 }}
          exit={{ opacity: 0 }}
          transition={{ duration: 0.2 }}
        >
          {content}
        </motion.div>
      </AnimatePresence>
    );
  };

  return (
    <div
      className="flex flex-col h-screen overflow-hidden bg-background text-foreground selection:bg-primary/30 pb-4"
      style={{ overflowX: "hidden", paddingTop: contentTopOffset }}
    >
      {(dragBarHeight > 0 || useAppWindowControls) && (
        <div
          className="fixed top-0 left-0 right-0 z-[70] flex items-center justify-end px-2"
          data-tauri-drag-region
          style={{ WebkitAppRegion: "drag", height: dragBarHeight } as any}
        >
          {useAppWindowControls && (
            <div
              className="flex items-center gap-1"
              style={{ WebkitAppRegion: "no-drag" } as any}
            >
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowMinimize()}
                title={t("header.windowMinimize")}
                className="h-7 w-7"
              >
                <Minus className="w-4 h-4" />
              </Button>
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowToggleMaximize()}
                title={
                  isWindowMaximized
                    ? t("header.windowRestore")
                    : t("header.windowMaximize")
                }
                className="h-7 w-7"
              >
                {isWindowMaximized ? (
                  <Minimize2 className="w-4 h-4" />
                ) : (
                  <Maximize2 className="w-4 h-4" />
                )}
              </Button>
              <Button
                variant="ghost"
                size="icon"
                onClick={() => void handleWindowClose()}
                title={t("header.windowClose")}
                className="h-7 w-7 hover:bg-red-500/15 hover:text-red-500"
              >
                <X className="w-4 h-4" />
              </Button>
            </div>
          )}
        </div>
      )}
      {showEnvBanner && envConflicts.length > 0 && (
        <EnvWarningBanner
          conflicts={envConflicts}
          onDismiss={() => {
            setShowEnvBanner(false);
            sessionStorage.setItem("env_banner_dismissed", "true");
          }}
          onDeleted={async () => {
            try {
              const allConflicts = await checkAllEnvConflicts();
              const flatConflicts = Object.values(allConflicts).flat();
              setEnvConflicts(flatConflicts);
              if (flatConflicts.length === 0) {
                setShowEnvBanner(false);
              }
            } catch (error) {
              console.error(
                "[App] Failed to re-check conflicts after deletion:",
                error,
              );
            }
          }}
        />
      )}

      <header
        className="fixed z-50 w-full transition-all duration-300 bg-background/80 backdrop-blur-md"
        {...DRAG_REGION_ATTR}
        style={
          {
            ...DRAG_REGION_STYLE,
            top: dragBarHeight,
            height: headerHeight,
          } as any
        }
      >
        <div
          className="flex shrink-0 items-center justify-between gap-2 px-6"
          role="toolbar"
          aria-label={t("common.applicationToolbar", {
            defaultValue: "Application toolbar",
          })}
          {...DRAG_REGION_ATTR}
          style={{ ...DRAG_REGION_STYLE, height: HEADER_HEIGHT } as any}
        >
          <div
            className="flex items-center gap-1"
            role="group"
            aria-label={t("common.navigation", {
              defaultValue: "Navigation",
            })}
            style={{ WebkitAppRegion: "no-drag" } as any}
          >
            {currentView !== "providers" ? (
              <div className="flex items-center gap-2">
                {!isMainPage && (
                  <Button
                    variant="outline"
                    size="icon"
                    disabled={managementBusy}
                    onClick={() =>
                      setCurrentView(
                        currentView === "skillsDiscovery"
                          ? "skills"
                          : "providers",
                      )
                    }
                    className={cn(
                      "mr-2 rounded-lg",
                      managementBusy && "disabled:opacity-100",
                    )}
                  >
                    <ArrowLeft className="w-4 h-4" />
                  </Button>
                )}
                <h1 className="text-lg font-semibold">
                  {currentView === "settings" && t("settings.title")}
                  {currentView === "prompts" &&
                    t("prompts.title", {
                      appName: t(`apps.${sharedFeatureApp}`),
                    })}
                  {currentView === "skills" && t("skills.title")}
                  {currentView === "skillsDiscovery" && t("skills.title")}
                  {currentView === "mcp" && t("mcp.unifiedPanel.title")}
                  {currentView === "agents" && t("agents.title")}
                  {currentView === "universal" &&
                    t("universalProvider.title", {
                      defaultValue: "Universal provider",
                    })}
                  {currentView === "sessions" && t("sessionManager.title")}
                  {currentView === "workspace" && t("workspace.title")}
                  {currentView === "openclawEnv" && t("openclaw.env.title")}
                  {currentView === "openclawTools" && t("openclaw.tools.title")}
                  {currentView === "openclawAgents" &&
                    t("openclaw.agents.title")}
                  {currentView === "hermesMemory" && t("hermes.memory.title")}
                  {currentView === "codexRouter" && "Codex multi-model routing"}
                  {currentView === "cockpitDashboard" &&
                    t("cockpitDashboard.title")}
                  {currentView === "codexShutdown" && t("codexShutdown.title")}
                  {currentView === "codexUsage" &&
                    "Codex usage and reset credits"}
                  {currentView === "openaiApi" && "Third-party Agent API"}
                </h1>
              </div>
            ) : (
              <div className="flex items-center gap-2">
                <RoutingActivationBrand
                  active={isProxyRunning && isCurrentAppTakeoverActive}
                  contextKey={activeApp}
                  ready={
                    proxyStatus !== undefined && takeoverStatus !== undefined
                  }
                  href={CCSWITCHMULTI_REPOSITORY_URL}
                  label="CCSwitchMulti"
                />
                <Button
                  variant="ghost"
                  size="icon"
                  onClick={() => {
                    setSettingsDefaultTab("general");
                    setCurrentView("settings");
                  }}
                  title={t("common.settings")}
                  className="hover:bg-black/5 dark:hover:bg-white/5"
                >
                  <Settings className="w-4 h-4" />
                </Button>
                <UpdateBadge
                  onClick={() => {
                    setSettingsDefaultTab("about");
                    setCurrentView("settings");
                  }}
                />
                {isCurrentAppTakeoverActive && (
                  <Button
                    variant="ghost"
                    size="icon"
                    onClick={() => {
                      setSettingsDefaultTab("usage");
                      setCurrentView("settings");
                    }}
                    title={t("usage.title", {
                      defaultValue: "Usage statistics",
                    })}
                    className="hover:bg-black/5 dark:hover:bg-white/5"
                  >
                    <BarChart2 className="w-4 h-4" />
                  </Button>
                )}
              </div>
            )}
          </div>

          <div
            className="flex flex-1 min-w-0 items-center justify-end gap-1.5"
            role="group"
            aria-label={t("common.workspaceControls", {
              defaultValue: "Workspace controls",
            })}
          >
            {currentView === "providers" &&
              (activeApp === "claude-desktop" || proxyAppId) && (
                <div
                  className="flex shrink-0 items-center gap-1.5"
                  role="group"
                  aria-label={t("common.routingControls", {
                    defaultValue: "Routing controls",
                  })}
                  style={{ WebkitAppRegion: "no-drag" } as any}
                >
                  {activeApp === "claude-desktop" ? (
                    <ClaudeDesktopRouteToggle />
                  ) : proxyAppId ? (
                    <>
                      {settingsData?.enableLocalProxy && (
                        <ProxyToggle activeApp={proxyAppId} />
                      )}
                      {settingsData?.enableFailoverToggle && (
                        <FailoverToggle activeApp={proxyAppId} />
                      )}
                      <StreamRetryHeaderToggle
                        onOpenActivity={
                          activeApp === "codex"
                            ? () => openCockpitDashboard("retryActivity")
                            : undefined
                        }
                      />
                    </>
                  ) : null}
                </div>
              )}
            {currentView === "providers" &&
              (settingsData?.showProfileSwitcher ?? true) && (
                <div
                  className="flex shrink-0 items-center"
                  role="group"
                  aria-label={t("common.profile", {
                    defaultValue: "Profile",
                  })}
                  style={{ WebkitAppRegion: "no-drag" } as any}
                >
                  <ProfileSwitcher activeApp={activeApp} />
                </div>
              )}
            <div
              className="flex min-w-0 flex-1 items-center justify-end overflow-hidden py-4"
              role="group"
              aria-label={t("common.applications", {
                defaultValue: "Applications",
              })}
            >
              {currentView === "providers" && (
                <AppSwitcher
                  activeApp={activeApp}
                  onSwitch={setActiveApp}
                  visibleApps={visibleApps}
                />
              )}
            </div>
            <div
              className="flex shrink-0 items-center py-4 pr-2"
              role="group"
              aria-label={t("common.actions", {
                defaultValue: "Actions",
              })}
            >
              <div
                className="flex shrink-0 items-center gap-1.5"
                style={{ WebkitAppRegion: "no-drag" } as any}
              >
                <LanguageSwitcher />
                {currentView === "prompts" && promptPrimaryAction && (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={promptManagementBusy}
                    onClick={() => promptPanelRef.current?.openAdd()}
                    className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                  >
                    <Plus className="w-4 h-4 mr-2" />
                    {t(
                      promptPrimaryAction === "template"
                        ? "pi.prompts.newTemplate"
                        : "prompts.add",
                    )}
                  </Button>
                )}
                {currentView === "mcp" && (
                  <>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={mcpManagementBusy}
                      onClick={() => mcpPanelRef.current?.openImport()}
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Download className="w-4 h-4 mr-2" />
                      {t("mcp.importExisting")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={mcpManagementBusy}
                      onClick={() => mcpPanelRef.current?.openAdd()}
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Plus className="w-4 h-4 mr-2" />
                      {t("mcp.addMcp")}
                    </Button>
                  </>
                )}
                {currentView === "skills" && (
                  <>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={
                        skillsManagementBusy ||
                        skillsCheckUpdatesState.isChecking ||
                        !skillsCheckUpdatesState.hasSkills
                      }
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.checkUpdates()
                      }
                      className={cn(
                        "hover:bg-black/5 dark:hover:bg-white/5",
                        skillsManagementBusy && "disabled:opacity-100",
                      )}
                    >
                      {skillsCheckUpdatesState.isChecking ? (
                        <Loader2 className="w-4 h-4 mr-2 animate-spin" />
                      ) : (
                        <RefreshCw className="w-4 h-4 mr-2" />
                      )}
                      {skillsCheckUpdatesState.isChecking
                        ? t("skills.checkingUpdates")
                        : t("skills.checkUpdates")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openRestoreFromBackup()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <History className="w-4 h-4 mr-2" />
                      {t("skills.restoreFromBackup.button")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openInstallFromZip()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <FolderArchive className="w-4 h-4 mr-2" />
                      {t("skills.installFromZip.button")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openImport()
                      }
                      className="relative hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                      title={
                        hasUnmanagedSkills
                          ? t("skills.unmanagedAvailable")
                          : undefined
                      }
                    >
                      <Download className="w-4 h-4 mr-2" />
                      {t("skills.import")}
                      {hasUnmanagedSkills && (
                        <span
                          className="absolute top-1 right-1 h-2 w-2 rounded-full bg-green-500"
                          aria-hidden="true"
                        />
                      )}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={skillsManagementBusy}
                      onClick={() =>
                        unifiedSkillsPanelRef.current?.openDiscovery()
                      }
                      className="hover:bg-black/5 disabled:opacity-100 dark:hover:bg-white/5"
                    >
                      <Search className="w-4 h-4 mr-2" />
                      {t("skills.discover")}
                    </Button>
                  </>
                )}
                {currentView === "skillsDiscovery" && (
                  <>
                    {getSkillsPageHeaderActions(skillsDiscoverySource).map(
                      ({ key, labelKey, Icon, execute }) => (
                        <Button
                          key={key}
                          variant="ghost"
                          size="sm"
                          onClick={() => execute(skillsPageRef.current)}
                          className="hover:bg-black/5 dark:hover:bg-white/5"
                        >
                          <Icon className="w-4 h-4 mr-2" />
                          {t(labelKey)}
                        </Button>
                      ),
                    )}
                  </>
                )}
                {currentView === "providers" && (
                  <>
                    <div className="flex items-center gap-1 p-1 bg-muted rounded-xl">
                      <AnimatePresence mode="wait">
                        <motion.div
                          key={
                            activeApp === "openclaw"
                              ? "openclaw"
                              : activeApp === "hermes"
                                ? "hermes"
                                : activeApp === "grokbuild"
                                  ? "grokbuild"
                                  : "default"
                          }
                          className="flex items-center gap-1"
                          initial={{ opacity: 0 }}
                          animate={{ opacity: 1 }}
                          exit={{ opacity: 0 }}
                          transition={{ duration: 0.15 }}
                        >
                          {activeApp === "hermes" ? (
                            <>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("skills")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("skills.manage")}
                              >
                                <Wrench className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("hermesMemory")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("hermes.memory.title")}
                              >
                                <Brain className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => void openHermesWebUI()}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("hermes.webui.open")}
                              >
                                <LayoutDashboard className="w-4 h-4" />
                              </Button>
                              {hasMcpSupport && (
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  onClick={() => setCurrentView("mcp")}
                                  className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                  title={t("mcp.title")}
                                >
                                  <McpIcon size={16} />
                                </Button>
                              )}
                            </>
                          ) : activeApp === "openclaw" ? (
                            <>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("workspace")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("workspace.manage")}
                              >
                                <FolderOpen className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawEnv")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.env.title")}
                              >
                                <KeyRound className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawTools")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.tools.title")}
                              >
                                <Shield className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openclawAgents")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("openclaw.agents.title")}
                              >
                                <Cpu className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("sessions")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("sessionManager.title")}
                              >
                                <History className="w-4 h-4" />
                              </Button>
                            </>
                          ) : (
                            <>
                              {activeApp === "codex" && (
                                <>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() =>
                                      openCodexRouterWorkspace(null, "status")
                                    }
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title="Codex multi-model routing"
                                  >
                                    <RouteIcon className="w-4 h-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={handleOpenOrchestrationProfiles}
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title="Orchestration profiles"
                                  >
                                    <Bot className="w-4 h-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() => setCurrentView("codexUsage")}
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title="Codex usage and reset credits"
                                  >
                                    <BarChart2 className="w-4 h-4" />
                                  </Button>
                                  <Button
                                    variant="ghost"
                                    size="sm"
                                    onClick={() =>
                                      void codexConfigConsistency.openStatusPanel()
                                    }
                                    className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                    title={t(
                                      "codexConfigConsistency.statusTitle",
                                    )}
                                  >
                                    <RefreshCw className="w-4 h-4" />
                                  </Button>
                                </>
                              )}
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("openaiApi")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title="Third-party Agent API"
                              >
                                <Network className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("skills")}
                                className={cn(
                                  "text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5",
                                  "transition-all duration-200 ease-in-out overflow-hidden",
                                  hasSkillsSupport
                                    ? "opacity-100 w-8 scale-100 px-2"
                                    : "opacity-0 w-0 scale-75 pointer-events-none px-0 -ml-1",
                                )}
                                title={t("skills.manage")}
                              >
                                <Wrench className="flex-shrink-0 w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("prompts")}
                                className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                title={t("prompts.manage")}
                              >
                                <Book className="w-4 h-4" />
                              </Button>
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => setCurrentView("sessions")}
                                className={cn(
                                  "text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5",
                                  "transition-all duration-200 ease-in-out overflow-hidden",
                                  hasSessionSupport
                                    ? "opacity-100 w-8 scale-100 px-2"
                                    : "opacity-0 w-0 scale-75 pointer-events-none px-0 -ml-1",
                                )}
                                title={t("sessionManager.title")}
                              >
                                <History className="flex-shrink-0 w-4 h-4" />
                              </Button>
                              {hasMcpSupport && (
                                <Button
                                  variant="ghost"
                                  size="sm"
                                  onClick={() => setCurrentView("mcp")}
                                  className="text-muted-foreground hover:text-foreground hover:bg-black/5 dark:hover:bg-white/5 w-8 px-2"
                                  title={t("mcp.title")}
                                >
                                  <McpIcon size={16} />
                                </Button>
                              )}
                            </>
                          )}
                        </motion.div>
                      </AnimatePresence>
                    </div>

                    <Button
                      onClick={() => setIsAddOpen(true)}
                      size="icon"
                      className={`ml-2 ${addActionButtonClass}`}
                    >
                      <Plus className="w-5 h-5" />
                    </Button>
                  </>
                )}
              </div>
            </div>
          </div>
        </div>
        <div
          data-testid="codex-usage-limit-resume-row"
          hidden={!showCodexRecoveryRibbon}
          className={cn(
            "shrink-0 items-center gap-4 border-t border-border/60 bg-muted/20 px-6",
            showCodexRecoveryRibbon && "flex",
          )}
          role="region"
          aria-label={t("streamRetry.usageLimitResume.title")}
          {...DRAG_REGION_ATTR}
          style={
            {
              ...DRAG_REGION_STYLE,
              height: CODEX_RECOVERY_ROW_HEIGHT,
            } as any
          }
        >
          <div
            className="hidden min-w-0 shrink-0 items-center gap-2 sm:flex"
            style={{ WebkitAppRegion: "no-drag" } as any}
          >
            <div
              className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-primary/10 text-primary"
              aria-hidden="true"
            >
              <ShieldCheck className="h-4 w-4" />
            </div>
            <span className="text-sm font-medium text-foreground">
              {t("streamRetry.usageLimitResume.title")}
            </span>
          </div>
          <div
            className="flex h-full min-w-0 flex-1 items-center"
            style={{ WebkitAppRegion: "no-drag" } as any}
          >
            <CodexSessionRecoveryButton
              className="w-full"
              visible={showCodexRecoveryRibbon}
            />
          </div>
        </div>
      </header>

      <main className="flex-1 min-h-0 flex flex-col overflow-y-auto animate-fade-in">
        {isOpenClawView && openclawHealthWarnings.length > 0 && (
          <OpenClawHealthBanner warnings={openclawHealthWarnings} />
        )}
        {renderContent()}
      </main>
      {isMainPage && (
        <nav
          aria-label={t("cockpitDashboard.mainPages")}
          className="flex shrink-0 items-center justify-center gap-2 border-t border-border bg-background px-4 pt-3"
        >
          <Button
            type="button"
            size="sm"
            variant={currentView === "cockpitDashboard" ? "secondary" : "ghost"}
            aria-current={
              currentView === "cockpitDashboard" ? "page" : undefined
            }
            onClick={() => openCockpitDashboard()}
            className="gap-2"
          >
            <Activity className="size-4" aria-hidden="true" />
            {t("cockpitDashboard.title")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant={currentView === "providers" ? "secondary" : "ghost"}
            aria-current={currentView === "providers" ? "page" : undefined}
            onClick={() => setCurrentView("providers")}
          >
            {t("cockpitDashboard.providers")}
          </Button>
          <Button
            type="button"
            size="sm"
            variant={currentView === "codexShutdown" ? "secondary" : "ghost"}
            aria-current={currentView === "codexShutdown" ? "page" : undefined}
            onClick={() => setCurrentView("codexShutdown")}
            className="gap-2"
          >
            <Power className="size-4" aria-hidden="true" />
            {t("codexShutdown.title")}
          </Button>
        </nav>
      )}

      <AddProviderDialog
        open={isAddOpen}
        onOpenChange={(nextOpen) => {
          setIsAddOpen(nextOpen);
          if (nextOpen) return;
          const wizardAdd = wizardProviderAddRef.current;
          wizardProviderAddRef.current = null;
          if (isCodexMultiRouterWizardOpen && wizardAdd?.savedIds.size) {
            setNewlyCreatedCodexProviderIds([...wizardAdd.savedIds]);
          }
        }}
        onCodexProviderSaved={(providerId) => {
          const wizardAdd = wizardProviderAddRef.current;
          if (wizardAdd && !wizardAdd.existingIds.has(providerId)) {
            wizardAdd.savedIds.add(providerId);
          }
        }}
        appId={activeApp}
        panelZIndexClassName={
          isCodexMultiRouterWizardOpen
            ? WIZARD_CHILD_PANEL_Z_INDEX_CLASS
            : undefined
        }
        onSubmit={addProvider}
      />

      <Dialog
        open={isCodexMultiRouterEntryChoiceOpen}
        onOpenChange={setIsCodexMultiRouterEntryChoiceOpen}
      >
        <DialogContent className="max-w-lg overflow-hidden" zIndex="alert">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <RouteIcon className="h-5 w-5 text-primary" />
              Configure multi-model routing
            </DialogTitle>
            <DialogDescription className="leading-6">
              First choose whether to create a separate plan or edit an existing
              one. Opening this dialog reloads provider data so an old wizard
              draft is not reused.
            </DialogDescription>
          </DialogHeader>

          <div className="grid min-h-0 gap-3 overflow-y-auto px-6 py-4">
            <button
              type="button"
              onClick={handleCreateCodexMultiRouter}
              disabled={codexEditorLoading}
              className="rounded-xl border border-blue-500/25 bg-gradient-to-r from-blue-500/10 via-background to-cyan-500/10 p-4 text-left shadow-sm transition-colors hover:border-blue-500/45 hover:from-blue-500/15"
            >
              <div className="flex items-center gap-2 font-medium">
                <Plus className="h-4 w-4 text-blue-500" />
                Create new configuration
              </div>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">
                Start from a blank plan and choose model sources. Existing
                MultiRouters are not overwritten.
              </p>
            </button>

            <div className="rounded-xl border border-violet-500/25 bg-gradient-to-r from-violet-500/10 via-background to-fuchsia-500/10 p-4 shadow-sm">
              <div className="flex items-center gap-2 font-medium">
                <Wrench className="h-4 w-4 text-violet-500" />
                Edit existing configuration
              </div>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">
                Choose a specific plan before entering the wizard; its name and
                ID remain visible at the top.
              </p>
              <div className="mt-3 max-h-40 space-y-2 overflow-y-auto pr-1">
                {codexEditorLoading ? (
                  <div role="status">{t("common.loading")}</div>
                ) : codexEditorError ? (
                  <div role="alert" className="flex items-center gap-3">
                    {codexEditorError}
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={retryCodexEditorRead}
                    >
                      {t("common.retry", { defaultValue: "Retry" })}
                    </Button>
                  </div>
                ) : codexRoutingPlans.length > 0 ? (
                  codexRoutingPlans.map((plan) => (
                    <button
                      key={plan.id}
                      type="button"
                      onClick={() => handleEditCodexMultiRouter(plan)}
                      className="flex w-full items-center justify-between gap-3 rounded-lg border border-border/60 bg-background/65 px-3 py-2 text-left transition hover:border-violet-500/40 hover:bg-violet-500/10"
                    >
                      <span className="min-w-0">
                        <span className="block truncate text-sm font-medium">
                          {plan.name}
                        </span>
                        <span className="block truncate text-xs text-muted-foreground">
                          {plan.id}
                        </span>
                      </span>
                      <span className="shrink-0 text-xs text-violet-600 dark:text-violet-300">
                        {t("common.edit")}
                      </span>
                    </button>
                  ))
                ) : (
                  <div className="rounded-lg border border-dashed border-border/70 px-3 py-3 text-xs text-muted-foreground">
                    No MultiRouter exists yet. Create a new configuration first.
                  </div>
                )}
              </div>
            </div>

            <button
              type="button"
              onClick={handleOpenOrchestrationProfiles}
              className="rounded-xl border border-emerald-500/25 bg-gradient-to-r from-emerald-500/10 via-background to-cyan-500/10 p-4 text-left shadow-sm transition-colors hover:border-emerald-500/45 hover:from-emerald-500/15"
            >
              <div className="flex items-center gap-2 font-medium">
                <Bot className="h-4 w-4 text-emerald-500" />
                {t("orchestration.manageProfiles")}
              </div>
              <p className="mt-2 text-sm leading-6 text-muted-foreground">
                {t("orchestration.manageProfilesDescription")}
              </p>
            </button>
          </div>

          <DialogFooter>
            <Button
              variant="outline"
              onClick={() => setIsCodexMultiRouterEntryChoiceOpen(false)}
            >
              Not now
            </Button>
            <Button
              variant="outline"
              onClick={handleOpenCodexMultiRouterWorkspaceDirectly}
            >
              <LayoutDashboard className="mr-2 h-4 w-4" />
              Open workspace directly
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog
        open={isOrchestrationProfilesOpen}
        onOpenChange={setIsOrchestrationProfilesOpen}
      >
        <DialogContent
          className="h-[min(94vh,900px)] max-h-[94vh] max-w-7xl overflow-hidden p-0"
          zIndex="alert"
        >
          <DialogTitle className="sr-only">
            {t("orchestration.title", {
              defaultValue: "Multimodel orchestration",
            })}
          </DialogTitle>
          <DialogDescription className="sr-only">
            {t("orchestration.profileEditor", {
              defaultValue: "Profile editor",
            })}
          </DialogDescription>
          <div className="relative flex h-full min-h-0 flex-col">
            <button
              type="button"
              onClick={() => setIsOrchestrationProfilesOpen(false)}
              className="absolute right-4 top-4 z-10 inline-flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-muted hover:text-foreground"
              aria-label="Close orchestration profiles"
              title="Close orchestration profiles"
            >
              <X className="h-4 w-4" />
            </button>
            <AgentsPanel
              onOpenChange={() => setIsOrchestrationProfilesOpen(false)}
            />
          </div>
        </DialogContent>
      </Dialog>

      {
        <CodexMultiRouterWizard
          open={isCodexMultiRouterWizardOpen}
          providers={codexWizardProviders}
          mode={codexMultiRouterWizardMode}
          planId={codexMultiRouterWizardPlanId}
          newlyCreatedProviderIds={newlyCreatedCodexProviderIds}
          onOpenChange={setIsCodexMultiRouterWizardOpen}
          onCreateProvider={() => {
            setActiveApp("codex");
            wizardProviderAddRef.current = {
              existingIds: new Set(
                codexWizardProviders.map((provider) => provider.id),
              ),
              savedIds: new Set(),
            };
            setIsAddOpen(true);
          }}
          onOpenProviderConfig={(provider) => {
            setActiveApp("codex");
            setEditingProvider(provider);
          }}
          onOpenHistoryRepair={() => {
            setIsCodexMultiRouterWizardOpen(false);
            setActiveApp("codex");
            setOpenCodexHistoryRepair(true);
            setCurrentView("sessions");
          }}
          onOpenWorkspace={(provider, tab) =>
            openCodexRouterWorkspace(provider, tab)
          }
          onEnablePlan={handleEnableCodexMultiRouterPlan}
        />
      }

      <EditProviderDialog
        open={Boolean(editingProvider)}
        provider={effectiveEditingProvider}
        onOpenChange={(open) => {
          if (!open) {
            setEditingProvider(null);
          }
        }}
        onSubmit={handleEditProvider}
        appId={activeApp}
        isProxyTakeover={isCurrentAppTakeoverActive}
        panelZIndexClassName={
          isCodexMultiRouterWizardOpen
            ? WIZARD_CHILD_PANEL_Z_INDEX_CLASS
            : undefined
        }
      />

      {effectiveUsageProvider && (
        <UsageScriptModal
          key={effectiveUsageProvider.id}
          provider={effectiveUsageProvider}
          appId={activeApp}
          isOpen={Boolean(usageProvider)}
          onClose={() => setUsageProvider(null)}
          onSave={(script) => {
            if (usageProvider) {
              void saveUsageScript(usageProvider, script);
            }
          }}
        />
      )}

      <ConfirmDialog
        isOpen={Boolean(confirmAction)}
        title={
          confirmAction?.action === "remove"
            ? t("confirm.removeProvider")
            : t("confirm.deleteProvider")
        }
        message={
          confirmAction
            ? confirmAction.action === "remove"
              ? t("confirm.removeProviderMessage", {
                  name: confirmAction.provider.name,
                })
              : t("confirm.deleteProviderMessage", {
                  name: confirmAction.provider.name,
                })
            : ""
        }
        onConfirm={() => void handleConfirmAction()}
        onCancel={() => setConfirmAction(null)}
      />

      <ConfirmDialog
        isOpen={launchDashboardOpen}
        title={t("hermes.webui.launchConfirmTitle")}
        message={t("hermes.webui.launchConfirmMessage")}
        confirmText={t("hermes.webui.launchConfirmAction")}
        variant="info"
        onConfirm={() => {
          setLaunchDashboardOpen(false);
          void (async () => {
            try {
              await hermesApi.launchDashboard();
              toast.success(t("hermes.webui.launching"));
            } catch (error) {
              toast.error(t("hermes.webui.launchFailed"), {
                description: extractErrorMessage(error) || undefined,
              });
            }
          })();
        }}
        onCancel={() => setLaunchDashboardOpen(false)}
      />

      <Dialog
        open={activeStartupAttention === "codex-local-routing"}
        onOpenChange={(open) => {
          if (!open) {
            codexLocalRoutingNotice.dismiss();
          }
        }}
      >
        <DialogContent className="max-w-md" zIndex="alert">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2">
              <Shield className="h-5 w-5 text-amber-500" />
              Codex local routing is enabled
            </DialogTitle>
            <DialogDescription className="leading-6">
              Local routing is active; ccsm handles all Codex traffic, so keep
              this app running while using Codex.
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button onClick={codexLocalRoutingNotice.dismiss}>Got it</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <DeepLinkImportDialog />
      <FirstRunNoticeDialog enabled={activeStartupAttention === "first-run"} />
      <CodexConfigConsistencyDialog
        report={
          activeStartupAttention === "codex-config-consistency" ||
          codexConfigConsistency.refresh.phase !== "idle"
            ? codexConfigConsistency.report
            : null
        }
        pending={codexConfigConsistency.pending}
        error={codexConfigConsistency.error}
        onApply={() => void codexConfigConsistency.resolve("apply_ccsm")}
        onKeep={() => void codexConfigConsistency.resolve("keep_codex")}
        onLater={() => void codexConfigConsistency.resolve("later")}
        onClose={codexConfigConsistency.dismiss}
        onRetry={() => void codexConfigConsistency.recheck()}
        refresh={codexConfigConsistency.refresh}
        onInspectRefresh={() =>
          void (codexConfigConsistency.refresh.phase === "status_failed"
            ? codexConfigConsistency.openStatusPanel()
            : codexConfigConsistency.inspectRuntimeRefresh())
        }
        onConfirmRefresh={() =>
          void codexConfigConsistency.confirmRuntimeRefresh()
        }
        onCancelRefresh={codexConfigConsistency.cancelRuntimeRefresh}
        onRetryRendererCompatibility={() =>
          void codexConfigConsistency.retryRendererCompatibility()
        }
      />
    </div>
  );
}

export default App;
