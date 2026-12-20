import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  fireEvent,
  getDefaultNormalizer,
  render,
  screen,
  waitFor,
  within,
  type RenderResult,
} from "@testing-library/react";
import userEvent, { type UserEvent } from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  providersApi,
  type CodexMultiRouterModelCatalog,
} from "@/lib/api/providers";
import { codexSubagentV2Api } from "@/lib/api/codexSubagentV2";
import {
  buildCodexModelReferenceIndex,
  resolveCodexRouteModelReference,
} from "@/lib/codexConfigSanitizer";
import type { Provider } from "@/types";
import { createDefaultCodexSubagentV2Config } from "@/types/codexSubagentV2";
import type {
  CodexSubagentProfilePreview,
  CodexSubagentReasoningCapability,
  CodexSubagentV2Profile,
} from "@/types/codexSubagentV2";
import { readCodexModelCatalog } from "@/utils/codexSpawnAgentCandidates";
import { CodexMultiRouterWizard } from "./CodexMultiRouterWizard";
import { CodexSubagentProfileEditor } from "./CodexSubagentProfileEditor";
import {
  buildModelCatalogForRoutes,
  CodexRouterWorkspacePage,
  projectCodexModelCatalog,
  readCodexRouting,
} from "./CodexRouterWorkspacePage";

const deepseekReasoningCapability: CodexSubagentReasoningCapability = {
  supportKind: "effort_levels" as const,
  source: "builtin",
  confidence: "confirmed" as const,
  codexSelectableEfforts: ["none", "low", "medium", "high", "xhigh", "max"],
  providerAcceptedEfforts: ["low", "high", "max"],
  providerDefaultEffort: "high" as const,
  disableAllowed: true,
  effortMap: {
    low: "low" as const,
    medium: "high" as const,
    high: "high" as const,
    xhigh: "high" as const,
    max: "max" as const,
  },
};

const unknownReasoningCapability: CodexSubagentReasoningCapability = {
  supportKind: "unknown",
  source: null,
  confidence: "unverified",
  codexSelectableEfforts: [],
  providerAcceptedEfforts: [],
  providerDefaultEffort: null,
  disableAllowed: false,
  effortMap: {},
};

const previewFixture = {
  providerKind: "third_party" as const,
  requestedRoleName: "repository-scout",
  effectiveRoleName: "repository-scout-2",
  editableDescription: "Read the repository and collect evidence.",
  description: "Read the repository and collect evidence.",
  editableDeveloperInstructions: "Do not modify source files.",
  developerInstructions: "Do not modify source files.",
  nicknameCandidates: ["Scout", "Reader"],
  model: "deepseek-v4-flash",
  modelProvider: "codex_model_router_v2",
  modelReasoningEffort: "medium" as const,
  reasoningPolicy: "fixed" as const,
  reasoningCapability: deepseekReasoningCapability,
  modelContextWindow: 128000,
  tomlPreview:
    '[agents.repository-scout-2]\nmodel = "deepseek-v4-flash"\nmodel_provider = "codex_model_router_v2"\nmodel_reasoning_effort = "medium"',
  warnings: ["Role name was collision-resolved."],
} satisfies CodexSubagentProfilePreview;

const proPreviewFixture = {
  providerKind: "third_party" as const,
  requestedRoleName: "deep-reviewer",
  effectiveRoleName: "deep-reviewer",
  editableDescription: "Trace cross-module failures and review risky changes.",
  description: "Trace cross-module failures and review risky changes.",
  editableDeveloperInstructions:
    "Investigate root causes before editing files.",
  developerInstructions: "Investigate root causes before editing files.",
  nicknameCandidates: ["Reviewer", "Debugger"],
  model: "deepseek-v4-pro",
  modelProvider: "codex_model_router_v2" as const,
  modelReasoningEffort: "high" as const,
  reasoningPolicy: "fixed" as const,
  reasoningCapability: deepseekReasoningCapability,
  modelContextWindow: 256000,
  tomlPreview:
    '[agents.deep-reviewer]\nmodel = "deepseek-v4-pro"\nmodel_provider = "codex_model_router_v2"\nmodel_reasoning_effort = "high"',
  warnings: ["Pro profile warning."],
} satisfies CodexSubagentProfilePreview;

const qwenPreviewFixture = {
  providerKind: "third_party" as const,
  requestedRoleName: "qwen3-6",
  effectiveRoleName: "qwen3-6",
  editableDescription: "Catalog draft awaiting explicit enablement.",
  description: "Catalog draft awaiting explicit enablement.",
  editableDeveloperInstructions:
    "Remain disabled until the user reviews this draft.",
  developerInstructions: "Remain disabled until the user reviews this draft.",
  nicknameCandidates: ["Qwen"],
  model: "qwen3.6",
  modelProvider: "codex_model_router_v2" as const,
  modelReasoningEffort: "medium" as const,
  reasoningPolicy: "fixed" as const,
  reasoningCapability: deepseekReasoningCapability,
  modelContextWindow: 262144,
  tomlPreview:
    '[agents.qwen3-6]\nmodel = "qwen3.6"\nmodel_provider = "codex_model_router_v2"\nmodel_reasoning_effort = "medium"',
  warnings: ["Catalog profile remains disabled by default."],
} satisfies CodexSubagentProfilePreview;

const backendDraftPreviewFixture = {
  providerKind: "third_party" as const,
  requestedRoleName: "qwen-draft",
  effectiveRoleName: "qwen-draft",
  editableDescription: "Backend-created catalog draft.",
  description: "Backend-created catalog draft.",
  editableDeveloperInstructions: "Keep this backend-created profile disabled.",
  developerInstructions: "Keep this backend-created profile disabled.",
  nicknameCandidates: ["Qwen Draft"],
  model: "QWEN-ＤＲＡＦＴ",
  modelProvider: "codex_model_router_v2" as const,
  modelReasoningEffort: "medium" as const,
  reasoningPolicy: "fixed" as const,
  reasoningCapability: deepseekReasoningCapability,
  modelContextWindow: 131072,
  tomlPreview:
    '[agents.qwen-draft]\nmodel = "QWEN-ＤＲＡＦＴ"\nmodel_provider = "codex_model_router_v2"\nmodel_reasoning_effort = "medium"',
  warnings: ["Backend-created profile remains disabled by default."],
} satisfies CodexSubagentProfilePreview;

const officialDraftPreviewFixture = {
  providerKind: "official" as const,
  requestedRoleName: "official-integrator",
  effectiveRoleName: "official-integrator",
  editableDescription: "Backend-created official catalog draft.",
  description: "Backend-created official catalog draft.",
  editableDeveloperInstructions:
    "Keep the official draft disabled until reviewed.",
  developerInstructions: "Keep the official draft disabled until reviewed.",
  nicknameCandidates: ["Integrator"],
  model: "gpt-5.6-sol",
  modelProvider: "codex_model_router_v2" as const,
  modelReasoningEffort: "high" as const,
  reasoningPolicy: "fixed" as const,
  reasoningCapability: deepseekReasoningCapability,
  modelContextWindow: 262144,
  tomlPreview:
    '[agents.official-integrator]\nmodel = "gpt-5.6-sol"\nmodel_provider = "codex_model_router_v2"\nmodel_reasoning_effort = "high"',
  warnings: ["Official catalog profile remains disabled by default."],
} satisfies CodexSubagentProfilePreview;

const previewFixturesByModel: Record<string, CodexSubagentProfilePreview> = {
  "deepseek-v4-flash": previewFixture,
  "deepseek-v4-pro": proPreviewFixture,
  "qwen3.6": qwenPreviewFixture,
  "QWEN-ＤＲＡＦＴ": backendDraftPreviewFixture,
  "gpt-5.6-sol": officialDraftPreviewFixture,
};

const statusFixture = {
  mode: "v2" as const,
  generationSource: "configured_profiles" as const,
  profiles: [
    {
      profileKey: "repository-scout",
      model: "deepseek-v4-flash",
      providerKind: "third_party" as const,
      enabled: true,
      routable: true,
      fieldSources: {
        roleName: "override" as const,
        description: "automatic" as const,
        developerInstructions: "override" as const,
        nicknameCandidates: "automatic" as const,
        modelReasoningEffort: "override" as const,
      },
      requestedRoleName: "repository-scout",
      effectiveRoleName: "repository-scout-2",
      roleFilePath: "C:\\Codex\\agents\\repository-scout-2.toml",
      modelProvider: "codex_model_router_v2" as const,
      modelReasoningEffort: "medium" as const,
      status: "generated" as const,
      warnings: ["Role name was collision-resolved."],
    },
    {
      profileKey: "offline-writer",
      model: "deepseek-v4-pro",
      providerKind: "third_party" as const,
      enabled: true,
      routable: false,
      requestedRoleName: "deep-reviewer",
      effectiveRoleName: "deep-reviewer",
      status: "unroutable" as const,
      nonGenerationReason: "unroutable" as const,
      warnings: ["No enabled route resolves this model."],
    },
  ],
  warnings: ["One profile is unroutable."],
};

const ipcState = vi.hoisted(() => ({
  providers: {} as Record<string, Provider>,
  previewErrors: {} as Record<string, string>,
  instructionPreviewResponses: null as Record<
    string,
    {
      editableDeveloperInstructions?: string;
      developerInstructions: string;
      editableDescription?: string;
      description?: string;
    }
  > | null,
  statusResponse: undefined as unknown,
  reasoningCapabilities: null as Record<
    string,
    CodexSubagentReasoningCapability
  > | null,
  statusError: null as string | null,
  updateGate: null as Promise<void> | null,
  beforeV2Persistence: null as (() => void) | null,
  nextInitializedProvider: null as Provider | null,
  nextProjection: null as null | {
    status: "applied" | "not_required" | "pending_retry";
    warning?: { code: string; message: string };
  },
  nextVerification: null as Record<string, unknown> | null,
  omitWriteVerification: false,
}));

// The only test double is the real frontend process boundary. The dispatcher
// keeps the same provider record that get_providers/update_provider use in the
// application, so save/remount tests cannot pass through a second local schema.
vi.mock("@tauri-apps/api/core", () => ({
  Channel: class<T> {
    onmessage: ((event: T) => void) | null = null;
  },
  invoke: vi.fn(async (command: string, args?: Record<string, unknown>) => {
    const mutationResult = (savedProvider: Provider) => {
      const projection = ipcState.nextProjection ?? { status: "applied" };
      const roleFilesStatus =
        projection.status === "not_required"
          ? "not_required"
          : projection.status === "pending_retry"
            ? "pending_retry"
            : "verified";
      const verification = ipcState.nextVerification ?? {
        databasePersisted: true,
        roleFilesStatus,
        roleFiles:
          projection.status === "applied"
            ? [
                {
                  profileKey: "repository-scout",
                  path: "C:\\Codex\\agents\\repository-scout-2.toml",
                  exists: true,
                  contentMatches: true,
                },
              ]
            : [],
        activation: "restart_codex_and_start_new_session",
      };
      return {
        ...savedProvider,
        projection,
        ...(ipcState.omitWriteVerification ? {} : { verification }),
      };
    };
    switch (command) {
      case "get_providers":
        return JSON.parse(JSON.stringify(ipcState.providers));
      case "get_codex_multirouter_model_catalog":
        return savedRouterCatalog(args?.providerId as string);
      case "preflight_codex_provider_protocol_compatibility": {
        const source = args?.provider as Provider;
        const models = source.settingsConfig.modelCatalog.models.map(
          (model: { model: string }) => model.model,
        );
        return {
          provider: source,
          adaptationPreview: {
            persistence: "single",
            status: "ready",
            effectiveTransport: "open_ai_responses",
            models: [],
          },
          receiptIds: models.map(
            (model: string) => `receipt:${source.id}:${model}`,
          ),
          receiptModels: Object.fromEntries(
            models.map((model: string) => [
              `receipt:${source.id}:${model}`,
              model,
            ]),
          ),
          protocolApplied: false,
          observations: [],
          records: models.map((model: string) => ({
            probeVersion: 1,
            target: {
              provider_id: source.id,
              route_id: null,
              public_model: model,
              upstream_model: model,
              transport: "open_ai_responses",
              endpoint_fingerprint: "endpoint",
              authentication_kind: "bearer",
              credential_fingerprint: "credential",
              request_policy_fingerprint: "policy",
            },
            result: {
              selected_transport: "open_ai_responses",
              readiness: "verified",
              branches: [],
            },
            testedAt: 100,
            expiresAt: 200,
          })),
        };
      }
      case "prepare_codex_provider_set_batch": {
        const request = args?.request as {
          sources: Array<{ provider: Provider; receiptIds: string[] }>;
          router: Provider;
        };
        return {
          digest: `digest:${request.router.id}`,
          sourcePreviews: request.sources.map(({ provider: source }) => ({
            digest: `digest:${source.id}`,
            sourceProviderId: source.id,
            responsesModels: source.settingsConfig.modelCatalog.models.map(
              (model: { model: string }) => model.model,
            ),
            chatModels: [],
            plan: { kind: "single", transport: "open_ai_responses" },
          })),
          routerProviderId: request.router.id,
          requiresSplitConfirmation: false,
          blocked: false,
        };
      }
      case "commit_codex_provider_set_batch": {
        const request = args?.request as {
          sources: Array<{ provider: Provider; receiptIds: string[] }>;
          router: Provider;
          digest: string;
        };
        for (const { provider: source } of request.sources) {
          ipcState.providers[source.id] = JSON.parse(JSON.stringify(source));
        }
        const savedRouter = JSON.parse(
          JSON.stringify(request.router),
        ) as Provider;
        const routing = savedRouter.settingsConfig.codexRouting;
        if (routing.subagentVersion === "v2" && !routing.subagentV2) {
          routing.subagentV2 = {
            schemaVersion: 2,
            selectionPolicy: "balanced",
            profiles: {
              "qwen-draft": {
                model: "QWEN-ＤＲＡＦＴ",
                enabled: false,
                questionnaire: {
                  taskStrengths: ["repository_exploration"],
                  optimization: "balanced",
                  writeScope: "read_only",
                  preference: "eligible",
                },
                reasoning: { policy: "delegated" },
              },
            },
          };
        }
        ipcState.providers[savedRouter.id] = savedRouter;
        return {
          preview: {
            digest: request.digest,
            sourcePreviews: [],
            routerProviderId: savedRouter.id,
            requiresSplitConfirmation: false,
            blocked: false,
          },
          router: JSON.parse(JSON.stringify(savedRouter)),
          projections: [],
          status: "committed",
          projectionErrorCode: null,
        };
      }
      case "update_provider": {
        if (!args || args.app !== "codex") {
          throw new Error(
            'update_provider must receive the source envelope app="codex"',
          );
        }
        if (!Object.prototype.hasOwnProperty.call(args, "originalId")) {
          throw new Error(
            "update_provider must include originalId in the source envelope",
          );
        }
        if (args.originalId !== undefined) {
          throw new Error(
            "update_provider stable-plan save expects originalId to be undefined",
          );
        }
        const savedProvider = args?.provider as Provider;
        if (!savedProvider || typeof savedProvider.id !== "string") {
          throw new Error(
            "update_provider must include a provider with a stable id",
          );
        }
        if (ipcState.updateGate) await ipcState.updateGate;
        ipcState.beforeV2Persistence?.();
        ipcState.providers[savedProvider.id] = JSON.parse(
          JSON.stringify(savedProvider),
        );
        return true;
      }
      case "update_codex_subagent_v2": {
        if (!args || typeof args.providerId !== "string") {
          throw new Error(
            "update_codex_subagent_v2 requires a stable providerId",
          );
        }
        if (!Object.prototype.hasOwnProperty.call(args, "subagentV2")) {
          throw new Error(
            "update_codex_subagent_v2 requires the focused subagentV2 field",
          );
        }
        if (ipcState.updateGate) await ipcState.updateGate;
        ipcState.beforeV2Persistence?.();
        const latest = ipcState.providers[args.providerId];
        if (!latest) throw new Error("provider not found");
        const savedProvider = JSON.parse(JSON.stringify(latest)) as Provider;
        savedProvider.settingsConfig.codexRouting = {
          ...savedProvider.settingsConfig.codexRouting,
          subagentV2: JSON.parse(JSON.stringify(args.subagentV2)),
        };
        ipcState.providers[savedProvider.id] = savedProvider;
        return JSON.parse(JSON.stringify(mutationResult(savedProvider)));
      }
      case "initialize_codex_subagent_v2": {
        if (!args || typeof args.providerId !== "string") {
          throw new Error("initialize_codex_subagent_v2 requires providerId");
        }
        const latest = ipcState.providers[args.providerId];
        if (!latest) throw new Error("provider not found");
        const initialized = ipcState.nextInitializedProvider
          ? (JSON.parse(
              JSON.stringify(ipcState.nextInitializedProvider),
            ) as Provider)
          : (JSON.parse(JSON.stringify(latest)) as Provider);
        initialized.id = args.providerId;
        if (!ipcState.nextInitializedProvider) {
          initialized.settingsConfig.codexRouting.subagentV2 = {
            schemaVersion: 2,
            selectionPolicy: "balanced",
            profiles: {
              "qwen-draft": {
                model: "QWEN-ＤＲＡＦＴ",
                enabled: false,
                questionnaire: {
                  taskStrengths: ["repository_exploration"],
                  optimization: "balanced",
                  writeScope: "read_only",
                  preference: "eligible",
                },
                reasoning: { policy: "delegated" },
              },
            },
          };
        }
        ipcState.providers[initialized.id] = initialized;
        return JSON.parse(JSON.stringify(mutationResult(initialized)));
      }
      case "reconcile_codex_subagent_v2_profiles": {
        if (
          !args ||
          typeof args.providerId !== "string" ||
          ![
            "sync_catalog",
            "remove_all_invalid",
            "recover_all_invalid_from_catalog",
            "prune_unroutable",
          ].includes(String(args.action))
        ) {
          throw new Error(
            "reconcile_codex_subagent_v2_profiles requires a controlled backend action",
          );
        }
        if (typeof args.subagentV2 !== "object" || args.subagentV2 === null) {
          throw new Error(
            "every reconcile action requires the complete current unsaved subagentV2 draft",
          );
        }
        const latest = ipcState.providers[args.providerId];
        if (!latest) throw new Error("provider not found");
        const savedProvider = JSON.parse(JSON.stringify(latest)) as Provider;
        savedProvider.settingsConfig.codexRouting.subagentV2 = JSON.parse(
          JSON.stringify(args.subagentV2),
        );
        const config = savedProvider.settingsConfig.codexRouting.subagentV2;
        if (args.action === "sync_catalog") {
          config.profiles["qwen3.6"] = {
            model: "qwen3.6",
            enabled: false,
            questionnaire: {
              taskStrengths: ["repository_exploration"],
              optimization: "balanced",
              writeScope: "read_only",
              preference: "eligible",
            },
            reasoning: { policy: "delegated" },
          };
        } else if (args.action === "remove_all_invalid") {
          delete config.profiles.RAW_INVALID_PROFILE_KEY_ALPHA;
          delete config.profiles.RAW_INVALID_PROFILE_KEY_BETA;
        } else if (args.action === "recover_all_invalid_from_catalog") {
          const aliasProfile = config.profiles.LEGACY_ALIAS_SENTINEL;
          delete config.profiles.LEGACY_ALIAS_SENTINEL;
          delete config.profiles.RAW_INVALID_PROFILE_KEY_ALPHA;
          delete config.profiles.RAW_INVALID_PROFILE_KEY_BETA;
          if (aliasProfile) {
            config.profiles["deepseek-v4-flash"] = aliasProfile;
          }
          config.profiles["deepseek-v4-pro"] = {
            model: "deepseek-v4-pro",
            enabled: false,
            questionnaire: {
              taskStrengths: ["complex_implementation"],
              optimization: "quality",
              writeScope: "complex_changes",
              preference: "eligible",
            },
            reasoning: { policy: "delegated" },
          };
          config.profiles["qwen3.6"] = {
            model: "qwen3.6",
            enabled: false,
            questionnaire: {
              taskStrengths: ["repository_exploration"],
              optimization: "balanced",
              writeScope: "read_only",
              preference: "eligible",
            },
            reasoning: { policy: "delegated" },
          };
        } else if (args.action === "prune_unroutable") {
          // The explicit "sync with catalog" action removes every unroutable
          // profile (model left the routable catalog), regardless of enabled state.
          delete config.profiles["offline-writer"];
        }
        ipcState.providers[savedProvider.id] = savedProvider;
        return JSON.parse(JSON.stringify(mutationResult(savedProvider)));
      }
      case "add_provider": {
        const savedProvider = args?.provider as Provider;
        ipcState.providers[savedProvider.id] = JSON.parse(
          JSON.stringify(savedProvider),
        );
        return true;
      }
      case "preview_codex_subagent_profile": {
        const model = args?.model;
        if (typeof model !== "string" || !model) {
          throw new Error("preview fixture requires a nonempty model");
        }
        if (ipcState.previewErrors[model]) {
          throw new Error(ipcState.previewErrors[model]);
        }
        const fixture = previewFixturesByModel[model];
        if (!fixture) {
          throw new Error(`No preview fixture registered for model: ${model}`);
        }
        const profile = args?.profile as CodexSubagentV2Profile | undefined;
        const reasoning = profile?.reasoning;
        const instructionPreview =
          ipcState.instructionPreviewResponses?.[
            profile?.questionnaire.writeScope ?? ""
          ];
        const effort =
          reasoning?.policy === "fixed" ? reasoning.effort : undefined;
        const effectiveEffort =
          reasoning?.policy === "disabled"
            ? "none"
            : reasoning?.policy === "model_default"
              ? "high"
              : effort;
        const baseToml = fixture.tomlPreview.replace(
          /\nmodel_reasoning_effort = "[^"]+"$/,
          "",
        );
        const response = {
          ...fixture,
          ...(instructionPreview
            ? {
                editableDeveloperInstructions:
                  instructionPreview.editableDeveloperInstructions,
                editableDescription: instructionPreview.editableDescription,
              }
            : {}),
          ...instructionPreview,
          reasoningPolicy: reasoning?.policy ?? "delegated",
          reasoningCapability: deepseekReasoningCapability,
          ...(effectiveEffort
            ? { modelReasoningEffort: effectiveEffort }
            : { modelReasoningEffort: undefined }),
          tomlPreview: effectiveEffort
            ? `${baseToml}\nmodel_reasoning_effort = "${effectiveEffort}"`
            : baseToml,
        };
        return JSON.parse(JSON.stringify(response));
      }
      case "get_codex_subagent_reasoning_capabilities":
        return (
          ipcState.reasoningCapabilities ?? {
            "deepseek-v4-flash": deepseekReasoningCapability,
            "deepseek-v4-pro": deepseekReasoningCapability,
          }
        );
      case "get_codex_subagent_profile_statuses":
        if (ipcState.statusError) throw new Error(ipcState.statusError);
        return JSON.parse(JSON.stringify(ipcState.statusResponse));
      case "get_global_proxy_config":
        return {
          listenAddress: "127.0.0.1",
          listenPort: 15721,
        };
      case "get_codex_account_pool_policy":
        return { enabled: false, entries: [], desktopAccountId: null };
      case "auth_get_status":
        return {
          provider: "codex_oauth",
          authenticated: false,
          default_account_id: null,
          migration_error: null,
          auth_error: null,
          accounts: [],
        };
      case "get_codex_oauth_models":
        return [];
      case "get_codex_subagent_concurrency":
        return { effective: 2, configured: null, defaulted: true };
      default:
        throw new Error(
          `Unexpected Tauri command in V2 editor test: ${command}`,
        );
    }
  }),
}));

function savedRouterCatalog(providerId: string): CodexMultiRouterModelCatalog {
  const providers = new Map(Object.entries(ipcState.providers));
  const router = providers.get(providerId);
  const routing = readCodexRouting(router ?? null);
  if (!router || !routing?.routes) {
    throw new Error("Router catalog requires a saved routing plan");
  }

  const catalog = projectCodexModelCatalog(router, providers);
  const models = catalog.models.map((model) => ({
    ...model,
    upstreamModel: model.upstreamModel ?? model.upstream_model ?? model.model,
    displayName: model.displayName ?? model.display_name ?? model.model,
    apiFormat: model.apiFormat ?? model.api_format ?? "openai_chat",
    apiFormatSource: model.apiFormat
      ? (model.apiFormatSource ?? "provider")
      : "default",
  }));

  return {
    routerProviderId: router.id,
    modelCatalog: {
      models,
      spawnAgentModels: catalog.spawnAgentModels ?? [],
      displayNameStyle: catalog.displayNameStyle ?? "provider-model",
    },
    sourceModelOrder: buildModelCatalogForRoutes(
      router,
      routing.routes,
      providers,
      { ignorePersistedModelOrder: true },
    ).models.map(({ model }) => model),
    routes: models.flatMap((model) => {
      const source = providers.get(model.targetProviderId ?? "");
      const route = routing.routes?.find(
        (entry) =>
          entry.enabled !== false && entry.targetProviderId === source?.id,
      );
      if (!source || !route?.id) return [];
      const index = buildCodexModelReferenceIndex(
        readCodexModelCatalog(source).models,
      );
      return [
        {
          routeId: route.id,
          routeLabel: route.label,
          targetProviderId: source.id,
          targetProviderName: source.name,
          visibleModel: model.model,
          canonicalModel:
            resolveCodexRouteModelReference(
              model.model,
              index,
              route.aliases,
            ) ?? model.model,
          upstreamModel: model.upstreamModel,
          apiFormat: model.apiFormat,
          apiFormatSource: model.apiFormatSource,
          authOwner: route.authPolicy?.source ?? "provider_config",
          capabilitySources: {
            contextWindow: "provider_model",
            inputModalities: "provider_model",
            reasoning: "provider_model",
            codexCache: "provider_model",
          },
        },
      ];
    }),
  };
}

function currentV2Route() {
  return {
    id: "flash-route",
    enabled: true,
    targetProviderId: "third-party",
    modelSelection: { mode: "all" as const },
    matchPrefixes: [] as string[],
    aliases: {},
    authPolicy: { source: "provider_config" as const },
  };
}

function plan(withV2 = true): Provider {
  return {
    id: "router",
    name: "Codex MultiRouter",
    category: "custom",
    settingsConfig: {
      codexRouting: {
        schemaVersion: 2,
        enabled: true,
        routes: [currentV2Route()],
        ...(withV2
          ? {
              subagentV2: {
                schemaVersion: 2,
                selectionPolicy: "balanced",
                profiles: {
                  "repository-scout": {
                    model: "deepseek-v4-flash",
                    enabled: true,
                    questionnaire: {
                      taskStrengths: ["repository_exploration"],
                      optimization: "balanced",
                      writeScope: "read_only",
                      preference: "eligible",
                    },
                    reasoning: { policy: "fixed", effort: "medium" },
                    overrides: {
                      roleName: "repository-scout",
                      developerInstructions: "Do not modify source files.",
                    },
                  },
                  "offline-writer": {
                    model: "deepseek-v4-pro",
                    enabled: true,
                    questionnaire: {
                      taskStrengths: ["complex_implementation"],
                      optimization: "quality",
                      writeScope: "complex_changes",
                      preference: "fallback",
                    },
                    reasoning: { policy: "fixed", effort: "high" },
                  },
                },
              },
            }
          : {}),
      },
    },
  };
}

function provider(): Provider {
  return {
    id: "third-party",
    name: "DeepSeek",
    category: "custom",
    settingsConfig: {
      baseUrl: "https://example.invalid/v1",
      // Deliberately no key: the real workspace settles in its controlled
      // "cannot refresh /models" state instead of starting unrelated writes.
      auth: {},
      modelCatalog: {
        models: [
          { model: "deepseek-v4-flash", contextWindow: 128000 },
          { model: "deepseek-v4-pro", contextWindow: 128000 },
        ],
      },
    },
  };
}

function officialProvider(): Provider {
  return {
    id: "codex-official",
    name: "OpenAI Official",
    category: "official",
    settingsConfig: {
      auth: {},
      modelCatalog: {
        models: [{ model: "gpt-5.6-sol", contextWindow: 262144 }],
      },
    },
  };
}

function seedPersistedPlan(withV2 = true) {
  const source = provider();
  const persistedPlan = plan(withV2);
  ipcState.providers = {
    [source.id]: source,
    [persistedPlan.id]: persistedPlan,
  };
}

function preservedValidProfile(): CodexSubagentV2Profile {
  return {
    model: "deepseek-v4-flash",
    enabled: true,
    questionnaire: {
      taskStrengths: ["repository_exploration", "testing"],
      optimization: "quality",
      writeScope: "bounded_changes",
      preference: "fallback",
    },
    reasoning: { policy: "fixed", effort: "xhigh" },
    overrides: {
      roleName: "keep-valid-role",
      description: "KEEP_VALID_DESCRIPTION",
      developerInstructions: "KEEP_VALID_INSTRUCTIONS",
      nicknameCandidates: ["KeepValid", "Stable"],
    },
  };
}

function seedMalformedProfiles() {
  const catalog =
    ipcState.providers["third-party"].settingsConfig.modelCatalog.models;
  catalog.push({
    model: "qwen3.6",
    displayName: "Qwen 3.6",
    contextWindow: 262144,
  });
  const profiles =
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
  profiles["repository-scout"] = preservedValidProfile();
  profiles.RAW_INVALID_PROFILE_KEY_ALPHA = {
    model: "deepseek-v4-pro",
    enabled: true,
  };
  profiles.RAW_INVALID_PROFILE_KEY_BETA = {
    model: "qwen3.6",
    enabled: true,
  };
  delete profiles["offline-writer"];
  ipcState.statusResponse = {
    ...statusFixture,
    profiles: [
      {
        routable: false,
        status: "invalid",
        nonGenerationReason: "invalid",
        warnings: [],
      },
      {
        routable: false,
        status: "invalid",
        nonGenerationReason: "invalid",
        warnings: [],
      },
    ],
  };
}

function createQueryClient() {
  return new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
}

async function mountWorkspaceFromPersistedPlan(): Promise<
  RenderResult & { selectedPlan: Provider }
> {
  const loaded = await providersApi.getAll("codex");
  const selectedPlan = loaded.router;
  const queryClient = createQueryClient();
  const result = render(
    <QueryClientProvider client={queryClient}>
      <CodexRouterWorkspacePage
        providers={Object.values(loaded)}
        activeProviderId={selectedPlan.id}
        initialProviderId={selectedPlan.id}
        initialTab="subagents"
        isProxyRunning={false}
        isCodexTakeoverActive={false}
        onEditProvider={vi.fn()}
        onDeletePlan={vi.fn()}
        onCreateProvider={vi.fn()}
      />
    </QueryClientProvider>,
  );
  await screen.findByRole("tab", { name: "Sub-Agent" });
  if (selectedPlan.settingsConfig.codexRouting.subagentV2) {
    await waitFor(() =>
      expect(
        vi
          .mocked(invoke)
          .mock.calls.some(
            ([command]) => command === "get_codex_subagent_profile_statuses",
          ),
      ).toBe(true),
    );
  } else {
    await screen.findByRole("button", {
      name: "Initialize V2 sub-agent capabilities",
    });
  }
  return { ...result, selectedPlan };
}

async function renderWorkspace(withV2 = true) {
  seedPersistedPlan(withV2);
  return mountWorkspaceFromPersistedPlan();
}

async function mountWorkspaceWithoutPlan(source = provider()) {
  ipcState.providers = { [source.id]: source };
  const loaded = await providersApi.getAll("codex");
  const queryClient = createQueryClient();
  queryClient.setQueryData(["providers", "codex"], {
    currentProviderId: source.id,
    providers: loaded,
  });
  const result = render(
    <QueryClientProvider client={queryClient}>
      <CodexRouterWorkspacePage
        providers={Object.values(loaded)}
        activeProviderId={source.id}
        initialProviderId={source.id}
        initialTab="subagents"
        isProxyRunning={false}
        isCodexTakeoverActive={false}
        onEditProvider={vi.fn()}
        onDeletePlan={vi.fn()}
        onCreateProvider={vi.fn()}
      />
    </QueryClientProvider>,
  );
  await screen.findByRole("tab", { name: "Sub-Agent" });
  await screen.findByText(
    "Create or select a multi-route plan, then configure its sub-agent protocol and model capabilities.",
  );
  return { ...result, source, queryClient };
}

async function mountWizardFromPersistedPlan() {
  const loaded = await providersApi.getAll("codex");
  const wizardProviders = Object.values(loaded).map((candidate) =>
    candidate.settingsConfig.codexRouting
      ? candidate
      : {
          ...candidate,
          settingsConfig: {
            ...candidate.settingsConfig,
            auth: { OPENAI_API_KEY: "sk-test" },
          },
        },
  );
  const queryClient = createQueryClient();
  const result = render(
    <QueryClientProvider client={queryClient}>
      <CodexMultiRouterWizard
        open
        providers={wizardProviders}
        onOpenChange={vi.fn()}
        onCreateProvider={vi.fn()}
        onOpenProviderConfig={vi.fn()}
        onOpenWorkspace={vi.fn()}
        onEnablePlan={vi.fn()}
      />
    </QueryClientProvider>,
  );
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith("auth_get_status", {
      authProvider: "codex_oauth",
    }),
  );
  const user = userEvent.setup();
  await user.click(
    await screen.findByRole("button", { name: "Protocol deep probe" }),
  );
  await user.click(
    screen.getByRole("button", { name: "Start compatibility deep probe" }),
  );
  await user.click(screen.getByRole("button", { name: "Confirm test" }));
  await waitFor(() =>
    expect(invoke).toHaveBeenCalledWith(
      "preflight_codex_provider_protocol_compatibility",
      expect.objectContaining({
        provider: expect.objectContaining({ id: "third-party" }),
      }),
    ),
  );
  await user.click(await screen.findByRole("button", { name: "Close" }));
  await user.click(
    await screen.findByRole("button", { name: "Save and enable" }),
  );
  return { ...result, user };
}

async function renderPersistedWorkspace() {
  seedPersistedPlan(true);
  const result = await mountWorkspaceFromPersistedPlan();
  return { ...result, user: userEvent.setup() };
}

function updateProviderCalls() {
  return vi
    .mocked(invoke)
    .mock.calls.filter(([command]) => command === "update_provider");
}

function v2PersistenceCalls() {
  return vi
    .mocked(invoke)
    .mock.calls.filter(([command]) => command === "update_codex_subagent_v2");
}

function addProviderCalls() {
  return vi
    .mocked(invoke)
    .mock.calls.filter(([command]) => command === "add_provider");
}

function providerSetBatchCommitCalls() {
  return vi
    .mocked(invoke)
    .mock.calls.filter(
      ([command]) => command === "commit_codex_provider_set_batch",
    );
}

function latestSavedPlan() {
  if (v2PersistenceCalls().length > 0) {
    return ipcState.providers.router;
  }
  const batchCall = providerSetBatchCommitCalls().at(-1);
  const batchRouter = (
    batchCall?.[1] as { request?: { router?: Provider } } | undefined
  )?.request?.router;
  if (batchRouter) {
    return ipcState.providers[batchRouter.id] ?? batchRouter;
  }
  const call = updateProviderCalls().at(-1);
  return (call?.[1] as { provider?: Provider } | undefined)?.provider;
}

async function saveV2(user: UserEvent) {
  await user.click(
    await screen.findByRole("button", {
      name: "Save V2 sub-agent configuration",
    }),
  );
}

type FocusedV2Mutation = "initialize" | "reconcile";

async function runFocusedV2Mutation(operation: FocusedV2Mutation) {
  const user = userEvent.setup();
  await renderWorkspace(operation !== "initialize");
  await user.click(
    await screen.findByRole("button", {
      name:
        operation === "initialize"
          ? "Initialize V2 sub-agent capabilities"
          : "Repair missing model profiles",
    }),
  );
}

function appliedVerification(overrides: Record<string, unknown> = {}) {
  return {
    databasePersisted: true,
    roleFilesStatus: "verified",
    roleFiles: [
      {
        profileKey: "repository-scout",
        path: "C:\\Codex\\agents\\repository-scout-2.toml",
        exists: true,
        contentMatches: true,
      },
    ],
    activation: "restart_codex_and_start_new_session",
    ...overrides,
  };
}

function focusedMutationSuccessPattern(operation: FocusedV2Mutation) {
  return operation === "initialize"
    ? /V2 sub-agent capability configuration initialized/
    : /Missing model profiles repaired/;
}

async function chooseOption(
  user: UserEvent,
  control: HTMLElement,
  optionName: string,
) {
  if (control instanceof HTMLSelectElement) {
    await user.selectOptions(control, optionName);
    return;
  }
  await user.click(control);
  await user.click(await screen.findByRole("option", { name: optionName }));
}

async function openProfile(user: UserEvent, model: string) {
  const trigger = await screen.findByRole("button", {
    name: new RegExp(`Configure ${model}`, "i"),
  });
  if (trigger.getAttribute("aria-expanded") !== "true") {
    await user.click(trigger);
  }
  expect(trigger).toHaveAttribute("aria-expanded", "true");
  return screen.getByRole("region", {
    name: `${model} sub-agent configuration`,
  });
}

function flashRegion() {
  return screen.getByRole("region", {
    name: "deepseek-v4-flash sub-agent configuration",
  });
}

async function expectPreservedValidProfileInUi(user: UserEvent) {
  const region = await openAdvancedFields(user);
  expect(
    screen.getByRole("switch", {
      name: "Enable deepseek-v4-flash as a V2 sub-agent",
    }),
  ).toBeChecked();
  expect(within(region).getByLabelText("Optimization target")).toHaveValue(
    "quality",
  );
  expect(
    within(region).getByLabelText("Write scope (instruction guidance)"),
  ).toHaveValue("bounded_changes");
  expect(within(region).getByLabelText("Model preference")).toHaveValue(
    "fallback",
  );
  expect(within(region).getByLabelText("Reasoning policy")).toHaveValue(
    "fixed",
  );
  expect(within(region).getByLabelText("Role name")).toHaveValue(
    "keep-valid-role",
  );
  expect(within(region).getByLabelText("Role description")).toHaveValue(
    "KEEP_VALID_DESCRIPTION",
  );
  expect(within(region).getByLabelText("Developer instructions")).toHaveValue(
    "KEEP_VALID_INSTRUCTIONS",
  );
  expect(within(region).getByLabelText("Nickname candidates")).toHaveValue(
    "KeepValid, Stable",
  );
  expect(within(region).getByLabelText("Model reasoning effort")).toHaveValue(
    "xhigh",
  );
}

async function openAdvancedFields(
  user: UserEvent,
  model = "deepseek-v4-flash",
) {
  const region = await openProfile(user, model);
  const trigger = within(region).getByRole("button", {
    name: "Advanced fields",
  });
  if (trigger.getAttribute("aria-expanded") !== "true") {
    await user.click(trigger);
  }
  return region;
}

async function openGeneratedOutput(
  user: UserEvent,
  model = "deepseek-v4-flash",
) {
  const region = await openProfile(user, model);
  const trigger = within(region).getByRole("button", {
    name: "Generated result and TOML",
  });
  if (trigger.getAttribute("aria-expanded") !== "true") {
    await user.click(trigger);
  }
  return region;
}

function flashBackendRegion() {
  return screen.getByRole("region", {
    name: "repository-scout backend preview status",
  });
}

function proBackendRegion() {
  return screen.getByRole("region", {
    name: "offline-writer backend preview status",
  });
}

function createDeferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

function expectControlValue(
  control: HTMLElement,
  persistedValue: string,
  visibleValue = persistedValue,
) {
  if (control instanceof HTMLSelectElement) {
    expect(control).toHaveValue(persistedValue);
  } else {
    expect(control).toHaveTextContent(visibleValue);
  }
}

async function expectSavedSettingsConfig(expected: Record<string, unknown>) {
  await waitFor(() =>
    expect(latestSavedPlan()?.settingsConfig).toEqual(expected),
  );
}

async function expectSavedSubagentV2(expected: Record<string, unknown>) {
  await waitFor(() =>
    expect(latestSavedPlan()?.settingsConfig?.codexRouting?.subagentV2).toEqual(
      expected,
    ),
  );
}

beforeEach(() => {
  seedPersistedPlan(true);
  ipcState.previewErrors = {};
  ipcState.instructionPreviewResponses = null;
  ipcState.statusResponse = JSON.parse(JSON.stringify(statusFixture));
  ipcState.statusError = null;
  ipcState.reasoningCapabilities = null;
  ipcState.updateGate = null;
  ipcState.beforeV2Persistence = null;
  ipcState.nextInitializedProvider = null;
  ipcState.nextProjection = null;
  ipcState.nextVerification = null;
  ipcState.omitWriteVerification = false;
  vi.mocked(invoke).mockClear();
});

describe.each([
  ["initialize", "初始化"] as const,
  ["reconcile", "目录同步"] as const,
])("Codex Sub-Agent V2 %s mutation verification", (operation, label) => {
  it(`${label}在后端省略 verification 时不得成功`, async () => {
    ipcState.omitWriteVerification = true;

    await runFocusedV2Mutation(operation);

    expect(
      await screen.findByText(
        "Backend did not return Codex Agent file-write verification.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(focusedMutationSuccessPattern(operation)),
    ).toBeNull();
  });

  it(`${label}在 roleFilesStatus=failed 时不得成功`, async () => {
    ipcState.nextVerification = appliedVerification({
      roleFilesStatus: "failed",
      roleFiles: [],
    });

    await runFocusedV2Mutation(operation);

    expect(
      await screen.findByText(
        "Codex Agent file read-back verification failed after writing.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(focusedMutationSuccessPattern(operation)),
    ).toBeNull();
  });

  it(`${label}在 Agent 文件内容不匹配时不得成功`, async () => {
    ipcState.nextVerification = appliedVerification({
      roleFiles: [
        {
          profileKey: "repository-scout",
          path: "C:\\Codex\\agents\\repository-scout-2.toml",
          exists: true,
          contentMatches: false,
        },
      ],
    });

    await runFocusedV2Mutation(operation);

    expect(
      await screen.findByText(
        "Codex Agent file read-back verification failed after writing.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(focusedMutationSuccessPattern(operation)),
    ).toBeNull();
  });

  it(`${label}在 activation 不匹配时不得成功`, async () => {
    ipcState.nextVerification = appliedVerification({
      activation: "already_active",
    });

    await runFocusedV2Mutation(operation);

    expect(
      await screen.findByText(
        "Backend returned inconsistent Codex Agent activation conditions.",
      ),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(focusedMutationSuccessPattern(operation)),
    ).toBeNull();
  });
});

describe("Codex Sub-Agent V2 review round 1 regressions", () => {
  it("preserves explicit V2 data and unknown routing fields through wizard publish", async () => {
    const originalV2 = ipcState.providers.router.settingsConfig.codexRouting
      .subagentV2 as Record<string, unknown>;
    ipcState.providers.router.settingsConfig.codexRouting.futureRouting = {
      mode: "keep-me",
    };

    const wizard = await mountWizardFromPersistedPlan();
    await wizard.user.click(
      screen.getByRole("button", { name: "Save and publish" }),
    );
    await waitFor(() => expect(providerSetBatchCommitCalls()).toHaveLength(1));

    expect(latestSavedPlan()?.settingsConfig.codexRouting).toEqual(
      expect.objectContaining({
        futureRouting: { mode: "keep-me" },
        subagentV2: originalV2,
      }),
    );
  });

  it("keeps V2 preview and status requests out of the guided routing wizard", async () => {
    await mountWizardFromPersistedPlan();

    expect(
      screen.queryByRole("button", { name: /Sub-Agent V2/ }),
    ).not.toBeInTheDocument();
    expect(
      vi
        .mocked(invoke)
        .mock.calls.filter(
          ([command]) => command === "get_codex_subagent_profile_statuses",
        ),
    ).toHaveLength(0);
  });

  it("blocks persistence when authoritative status reports a role collision", async () => {
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        {
          ...statusFixture.profiles[0],
          routable: false,
          status: "collision",
          nonGenerationReason: "collision",
          warnings: ["Normalized role name collision."],
        },
        statusFixture.profiles[1],
      ],
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const saveButton = await screen.findByRole("button", {
      name: "Save V2 sub-agent configuration",
    });
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );

    await user.click(saveButton);
    await waitFor(() => expect(saveButton).toBeEnabled());

    expect(updateProviderCalls()).toHaveLength(0);
    expect(screen.getByRole("alert")).toHaveTextContent(/collision/i);
  });

  it("blocks persistence when an enabled routable profile has unknown reasoning capability", async () => {
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        {
          ...statusFixture.profiles[0],
          reasoningCapability: unknownReasoningCapability,
        },
        statusFixture.profiles[1],
      ],
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );

    await user.click(
      screen.getByRole("button", { name: "Save V2 sub-agent configuration" }),
    );

    await waitFor(() =>
      expect(screen.getByRole("alert")).toHaveTextContent(
        "repository-scout: Reasoning capability is not configured. Declare it in the model catalog before saving.",
      ),
    );
    expect(v2PersistenceCalls()).toHaveLength(0);
    expect(updateProviderCalls()).toHaveLength(0);
  });

  it("allows saving while an enabled retained profile is authoritatively unroutable", async () => {
    ipcState.previewErrors["deepseek-v4-pro"] =
      "No enabled route resolves this model.";
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );

    await saveV2(user);

    await waitFor(() => expect(v2PersistenceCalls()).toHaveLength(1));
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "offline-writer"
      ],
    ).toEqual(
      plan().settingsConfig.codexRouting.subagentV2.profiles["offline-writer"],
    );
  });

  it("renders the backend's redacted invalid DTO and repairs from a generic label", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "deepseek-v4-flash"
    ] = {
      model: "RAW_MODEL_MUST_NOT_RENDER",
      enabled: true,
    };
    delete ipcState.providers.router.settingsConfig.codexRouting.subagentV2
      .profiles["repository-scout"];
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        {
          routable: false,
          status: "invalid",
          nonGenerationReason: "invalid",
          warnings: [],
        },
        statusFixture.profiles[1],
      ],
    };

    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      (await screen.findAllByText("Generation status:invalid")).length,
    ).toBeGreaterThan(0);
    expect(screen.queryByText(/RAW_MODEL_MUST_NOT_RENDER/)).toBeNull();
    const repair = screen.getByRole("button", {
      name: "Repair invalid capability configuration 1",
    });
    await user.click(repair);
    const repaired = await openProfile(user, "deepseek-v4-flash");
    expect(
      within(repaired).getByRole("group", { name: "Task strengths" }),
    ).toBeVisible();
  });

  it("keeps an invalid secret-bearing profile key out of UI, diagnostics, requests, and persistence", async () => {
    const secretProfileKey = "RAW_PROFILE_KEY_SECRET_SENTINEL";
    const profiles =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    profiles[secretProfileKey] = {
      model: "deepseek-v4-flash",
      enabled: true,
    };
    delete profiles["repository-scout"];
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        {
          routable: false,
          status: "invalid",
          nonGenerationReason: "invalid",
          warnings: [],
        },
        statusFixture.profiles[1],
      ],
    };

    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      await screen.findByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).toBeVisible();
    expect(
      screen.getByRole("button", {
        name: "Repair invalid capability configuration 1",
      }),
    ).toBeVisible();
    expect(document.body.textContent).not.toContain(secretProfileKey);
    expect(
      Array.from(document.querySelectorAll("*")).flatMap((element) => [
        element.getAttribute("aria-label"),
        element.getAttribute("aria-description"),
        element.getAttribute("aria-describedby"),
      ]),
    ).not.toContain(secretProfileKey);
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );

    await user.click(
      screen.getByRole("button", { name: "Save V2 sub-agent configuration" }),
    );
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Invalid capability configuration",
    );
    expect(v2PersistenceCalls()).toHaveLength(0);
    expect(
      vi.mocked(invoke).mock.calls.map(([, args]) => JSON.stringify(args)),
    ).not.toContain(secretProfileKey);
  });

  it.each([
    ["string override container", "RAW_OVERRIDE_STRING"],
    ["null override container", null],
    ["array override container", ["RAW_OVERRIDE_ARRAY"]],
    ["non-string roleName", { roleName: { raw: "RAW_ROLE_NAME" } }],
    ["non-string description", { description: ["RAW_DESCRIPTION"] }],
    [
      "non-string developerInstructions",
      { developerInstructions: { raw: "RAW_DEVELOPER_INSTRUCTIONS" } },
    ],
    ["non-array nicknameCandidates", { nicknameCandidates: "RAW_NICKNAME" }],
    [
      "non-string nicknameCandidates entry",
      { nicknameCandidates: [{ raw: "RAW_NICKNAME_ENTRY" }] },
    ],
    [
      "non-string fixed reasoning effort",
      undefined,
      { policy: "fixed", effort: { raw: "RAW_REASONING_EFFORT" } },
    ],
    [
      "unsupported fixed reasoning effort string",
      undefined,
      { policy: "fixed", effort: "RAW_REASONING_EFFORT" },
    ],
  ] as Array<[string, unknown, unknown?]>)(
    "isolates %s without dereferencing or reflecting invalid raw content",
    async (_caseName, overrides, reasoning) => {
      const secretPattern = /RAW_[A-Z_]+/;
      const profiles =
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2
          .profiles;
      profiles["deepseek-v4-flash"] = {
        ...profiles["repository-scout"],
        ...(overrides === undefined ? {} : { overrides }),
        ...(reasoning === undefined ? {} : { reasoning }),
      };
      delete profiles["repository-scout"];
      ipcState.statusResponse = {
        ...statusFixture,
        profiles: [
          {
            routable: false,
            status: "invalid",
            nonGenerationReason: "invalid",
            warnings: [],
          },
          statusFixture.profiles[1],
        ],
      };

      const user = userEvent.setup();
      await mountWorkspaceFromPersistedPlan();

      expect(
        await screen.findByRole("button", {
          name: "Repair invalid capability configuration 1",
        }),
      ).toBeVisible();
      expect(document.body.textContent).not.toMatch(secretPattern);
      expect(
        vi
          .mocked(invoke)
          .mock.calls.filter(
            ([command, args]) =>
              command === "preview_codex_subagent_profile" &&
              (args as Record<string, unknown> | undefined)?.model ===
                "deepseek-v4-flash",
          ),
      ).toHaveLength(0);

      await user.click(
        screen.getByRole("button", {
          name: "Repair invalid capability configuration 1",
        }),
      );
      await openProfile(user, "deepseek-v4-flash");
      expect(
        within(flashRegion()).getByRole("group", { name: "Task strengths" }),
      ).toBeVisible();
      expect(document.body.textContent).not.toMatch(secretPattern);
    },
  );

  it("only previews the open profile and loads another profile on demand", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    const previewModels = () =>
      vi
        .mocked(invoke)
        .mock.calls.filter(
          ([command]) => command === "preview_codex_subagent_profile",
        )
        .map(([, args]) => (args as { model: string }).model);

    await waitFor(() => expect(previewModels()).toEqual(["deepseek-v4-flash"]));
    expect(previewModels()).not.toContain("deepseek-v4-pro");

    await openProfile(user, "deepseek-v4-pro");
    await waitFor(() =>
      expect(previewModels()).toEqual(["deepseek-v4-flash", "deepseek-v4-pro"]),
    );
  });

  it("editing the open profile refreshes only that profile preview", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const previewModels = () =>
      vi
        .mocked(invoke)
        .mock.calls.filter(
          ([command]) => command === "preview_codex_subagent_profile",
        )
        .map(([, args]) => (args as { model: string }).model);

    await waitFor(() => expect(previewModels()).toEqual(["deepseek-v4-flash"]));
    const writer = within(await openProfile(user, "deepseek-v4-pro"));
    await waitFor(() =>
      expect(previewModels()).toEqual(["deepseek-v4-flash", "deepseek-v4-pro"]),
    );
    await chooseOption(
      user,
      writer.getByLabelText("Model preference"),
      "Preferred",
    );
    await waitFor(() =>
      expect(previewModels()).toEqual([
        "deepseek-v4-flash",
        "deepseek-v4-pro",
        "deepseek-v4-pro",
      ]),
    );
    expect(
      previewModels().filter((model) => model === "deepseek-v4-flash"),
    ).toHaveLength(1);
  });

  it("renders preview, authoritative status, and TOML inside each profile region", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    const flash = within(await openGeneratedOutput(user));
    expect(
      await flash.findByText(previewFixture.requestedRoleName),
    ).toBeVisible();
    expect(flash.getByText("repository-scout: generated")).toBeVisible();
    expect(
      flash.getByText(previewFixture.tomlPreview, {
        normalizer: getDefaultNormalizer({
          trim: false,
          collapseWhitespace: false,
        }),
      }),
    ).toBeVisible();
    const pro = within(await openGeneratedOutput(user, "deepseek-v4-pro"));
    expect(
      (await pro.findAllByText(proPreviewFixture.requestedRoleName)).length,
    ).toBeGreaterThan(0);
    expect(pro.getByText("offline-writer: unroutable")).toBeVisible();
    expect(
      pro.getByText(proPreviewFixture.tomlPreview, {
        normalizer: getDefaultNormalizer({
          trim: false,
          collapseWhitespace: false,
        }),
      }),
    ).toBeVisible();
  });

  it("renders input modality provenance and conflict in the profile status", async () => {
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        {
          ...statusFixture.profiles[0],
          inputModality: {
            modalities: ["text"],
            source: "route",
            declarations: [
              { source: "profile_explicit", adopted: false },
              { source: "route", declared: ["text"], adopted: true },
              {
                source: "catalog",
                declared: ["text", "image"],
                adopted: false,
              },
              { source: "name_registry", adopted: false },
            ],
            conflict:
              "输入能力声明冲突：route 声明纯文本，模型目录 声明文本+图像",
          },
        },
        statusFixture.profiles[1],
      ],
    };
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = within(await openGeneratedOutput(user));
    expect(await flash.findByText(/Input capability:Text only/)).toBeVisible();
    expect(flash.getByText("Decision chain")).toBeVisible();
    expect(
      flash.getByText(/Route capability:Text only\(adopted\)/),
    ).toBeVisible();
    expect(flash.getByText(/Model catalog:Text \+ image/)).toBeVisible();
    expect(flash.getByText(/输入能力声明冲突/)).toBeVisible();
  });

  it("disables draft controls while a save transaction is pending", async () => {
    const gate = createDeferred();
    ipcState.updateGate = gate.promise;
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const policy = await screen.findByLabelText(
      "Third-party sub-agent selection policy",
    );
    const flash = within(await openAdvancedFields(user));
    await chooseOption(user, policy, "Official first");

    await user.click(
      screen.getByRole("button", { name: "Save V2 sub-agent configuration" }),
    );
    await waitFor(() => expect(v2PersistenceCalls()).toHaveLength(1));
    expect(policy).toBeDisabled();
    expect(flash.getByLabelText("Role description")).toBeDisabled();

    gate.resolve();
    await waitFor(() =>
      expect(
        screen.getByRole("button", {
          name: "Save V2 sub-agent configuration",
        }),
      ).toBeDisabled(),
    );
  });

  it("merges a concurrent plan metadata refresh instead of rolling it back", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    ipcState.beforeV2Persistence = () => {
      ipcState.providers.router.settingsConfig.concurrentMetadata = {
        source: "live-refresh",
      };
      ipcState.providers.router.settingsConfig.codexRouting.catalogAliases = {
        flash: "deepseek-v4-flash-live",
      };
    };
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );

    await saveV2(user);

    await waitFor(() => expect(v2PersistenceCalls()).toHaveLength(1));
    expect(updateProviderCalls()).toHaveLength(0);
    expect(latestSavedPlan()?.settingsConfig.concurrentMetadata).toEqual({
      source: "live-refresh",
    });
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.selectionPolicy,
    ).toBe("official_first");
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.catalogAliases,
    ).toEqual({ flash: "deepseek-v4-flash-live" });
  });

  it("shows preview absence explicitly without inventing a medium effort", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "repository-scout"
    ].reasoning = { policy: "delegated" };
    ipcState.previewErrors["deepseek-v4-flash"] = "preview unavailable";

    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    const region = within(await openAdvancedFields(user));
    await openGeneratedOutput(user);
    expect(await region.findByText("preview unavailable")).toHaveAttribute(
      "role",
      "alert",
    );
    expect(region.getByLabelText("Model reasoning effort")).toHaveValue("");
  });

  it("surfaces authoritative status IPC failures", async () => {
    ipcState.statusError = "status bridge unavailable";

    await renderWorkspace();

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "status bridge unavailable",
    );
  });

  it("uses multiline controls for generated descriptions and instructions", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openAdvancedFields(user);

    expect(
      within(flashRegion()).getByLabelText("Role description").tagName,
    ).toBe("TEXTAREA");
    expect(
      within(flashRegion()).getByLabelText("Developer instructions").tagName,
    ).toBe("TEXTAREA");
  });
});

describe("Codex Sub-Agent V2 new-plan capability defaults", () => {
  it("defaults built-in profile templates to fixed high without sharing profile state", () => {
    const defaults = createDefaultCodexSubagentV2Config();
    expect(
      Object.values(defaults.profiles).map((profile) => profile.reasoning),
    ).toEqual([
      { policy: "fixed", effort: "high" },
      { policy: "fixed", effort: "high" },
    ]);
    defaults.profiles["deepseek-v4-flash"].reasoning = {
      policy: "fixed",
      effort: "low",
    };
    expect(
      createDefaultCodexSubagentV2Config().profiles["deepseek-v4-flash"]
        .reasoning,
    ).toEqual({ policy: "fixed", effort: "high" });
  });

  it("states that Workspace V2 selection is best-effort guidance and retains built-in roles", async () => {
    await renderWorkspace();

    expect(screen.getAllByText(/best-effort/).length).toBeGreaterThan(0);
    expect(
      screen.getByText(/questionnaire and role descriptions guide selection/),
    ).toBeVisible();
    expect(screen.getByText(/do not guarantee Flash or Pro/)).toBeVisible();
    expect(screen.getByText(/default,\s*worker,\s*and explorer/)).toBeVisible();
  });

  it("creates an official-only workspace plan without phantom profiles and adopts backend initialization", async () => {
    ipcState.nextInitializedProvider = {
      id: "backend-will-adopt-persisted-id",
      name: "Backend Initialized Official Plan",
      category: "custom",
      settingsConfig: {
        codexRouting: {
          enabled: true,
          subagentVersion: "v2",
          routes: [],
          subagentV2: {
            schemaVersion: 1,
            selectionPolicy: "balanced",
            profiles: {
              "gpt-5.6-sol": {
                model: "gpt-5.6-sol",
                enabled: false,
                questionnaire: {
                  taskStrengths: ["high_risk_review"],
                  optimization: "quality",
                  writeScope: "complex_changes",
                  preference: "eligible",
                  reasoningEffort: "high",
                },
              },
            },
          },
        },
        modelCatalog: {
          models: [{ model: "gpt-5.6-sol", contextWindow: 262144 }],
        },
      },
    };
    const user = userEvent.setup();
    const { queryClient } = await mountWorkspaceWithoutPlan(officialProvider());
    await user.click(
      (
        await screen.findAllByRole("button", {
          name: "Create multi-route plan",
        })
      )[0],
    );
    await waitFor(() => expect(addProviderCalls()).toHaveLength(1));

    const persisted = (addProviderCalls()[0][1] as { provider: Provider })
      .provider;
    expect(persisted.settingsConfig.codexRouting.subagentV2).toBeUndefined();
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("initialize_codex_subagent_v2", {
        providerId: persisted.id,
      }),
    );
    await user.click(screen.getByRole("tab", { name: "Sub-Agent" }));
    await user.click(
      screen.getByRole("button", { name: /Official models \(advanced\)/ }),
    );
    expect(await openProfile(user, "gpt-5.6-sol")).toBeInTheDocument();
    expect(
      screen.queryByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", {
        name: "deepseek-v4-pro sub-agent configuration",
      }),
    ).not.toBeInTheDocument();
    const cached = queryClient.getQueryData<{
      providers: Record<string, Provider>;
    }>(["providers", "codex"]);
    expect(cached?.providers[persisted.id]).toMatchObject({
      id: persisted.id,
      name: "Backend Initialized Official Plan",
      settingsConfig: {
        codexRouting: {
          subagentV2: {
            profiles: {
              "gpt-5.6-sol": expect.objectContaining({
                model: "gpt-5.6-sol",
              }),
            },
          },
        },
      },
    });
  });

  it("publishes and initializes a new V2 plan in one backend batch transaction", async () => {
    const source = provider();
    ipcState.providers = { [source.id]: source };
    const wizard = await mountWizardFromPersistedPlan();
    await wizard.user.click(
      screen.getByRole("button", { name: "Save and publish" }),
    );
    await waitFor(() => expect(providerSetBatchCommitCalls()).toHaveLength(1));

    const persisted = latestSavedPlan();
    expect(persisted).toBeDefined();
    expect(persisted?.settingsConfig.codexRouting.subagentV2.profiles).toEqual({
      "qwen-draft": expect.objectContaining({ model: "QWEN-ＤＲＡＦＴ" }),
    });
    expect(
      vi
        .mocked(invoke)
        .mock.calls.filter(
          ([command]) => command === "initialize_codex_subagent_v2",
        ),
    ).toHaveLength(0);
    expect(
      ipcState.providers[persisted!.id].settingsConfig.codexRouting.subagentV2
        .profiles,
    ).toEqual({
      "qwen-draft": expect.objectContaining({ model: "QWEN-ＤＲＡＦＴ" }),
    });
  });

  it("initializes an existing uninitialized schema v2 plan in the batch transaction", async () => {
    seedPersistedPlan(false);
    ipcState.providers.router.settingsConfig.codexRouting.subagentVersion =
      "v2";
    const wizard = await mountWizardFromPersistedPlan();
    expect(
      screen.queryByRole("button", { name: /Sub-Agent V2/ }),
    ).not.toBeInTheDocument();
    await wizard.user.click(
      screen.getByRole("button", { name: "Save and publish" }),
    );
    await waitFor(() => expect(providerSetBatchCommitCalls()).toHaveLength(1));

    const savedProvider = latestSavedPlan();
    expect(
      savedProvider?.settingsConfig.codexRouting.subagentV2.profiles,
    ).toEqual({
      "qwen-draft": expect.objectContaining({ model: "QWEN-ＤＲＡＦＴ" }),
    });
    expect(
      vi
        .mocked(invoke)
        .mock.calls.filter(
          ([command]) => command === "initialize_codex_subagent_v2",
        ),
    ).toHaveLength(0);
  });
});

describe("Codex Sub-Agent V2 backend-owned catalog reconciliation", () => {
  it("keeps official profiles in an explicit advanced section instead of the third-party list", async () => {
    const current =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2;
    current.profiles["gpt-5.6-sol"] = {
      model: "gpt-5.6-sol",
      enabled: false,
      questionnaire: {
        taskStrengths: ["high_risk_review"],
        optimization: "quality",
        writeScope: "complex_changes",
        preference: "eligible",
      },
      reasoning: { policy: "fixed", effort: "high" },
    };
    ipcState.statusResponse = {
      ...statusFixture,
      profiles: [
        ...statusFixture.profiles,
        {
          profileKey: "gpt-5.6-sol",
          model: "gpt-5.6-sol",
          providerKind: "official",
          enabled: false,
          routable: true,
          status: "disabled",
          warnings: [],
        },
      ],
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      screen.queryByRole("button", { name: "Configure gpt-5.6-sol" }),
    ).not.toBeInTheDocument();
    await user.click(
      screen.getByRole("button", { name: /Official models \(advanced\)/ }),
    );
    expect(
      screen.getByRole("button", { name: "Configure gpt-5.6-sol" }),
    ).toBeVisible();
    expect(
      screen.getByText(/Official models usually do not need fixed roles/),
    ).toBeVisible();
  });

  it("initializes through the backend instead of constructing canonical keys in the frontend", async () => {
    const user = userEvent.setup();
    await renderWorkspace(false);

    await user.click(
      await screen.findByRole("button", {
        name: "Initialize V2 sub-agent capabilities",
      }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("initialize_codex_subagent_v2", {
        providerId: "router",
      }),
    );
    const backendDraft = await openProfile(user, "QWEN-ＤＲＡＦＴ");
    expect(
      screen.getByRole("switch", {
        name: "Enable QWEN-ＤＲＡＦＴ as a V2 sub-agent",
      }),
    ).not.toBeChecked();
    expect(backendDraft).toBeVisible();
    expect(
      screen.queryByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", {
        name: "deepseek-v4-pro sub-agent configuration",
      }),
    ).not.toBeInTheDocument();
    expect(v2PersistenceCalls()).toHaveLength(0);
  });

  it("synchronizes every catalog model as a backend-keyed disabled draft", async () => {
    const models =
      ipcState.providers["third-party"].settingsConfig.modelCatalog.models;
    models.push({
      model: "qwen3.6",
      displayName: "Qwen 3.6",
      contextWindow: 262144,
    });
    const currentDraft = JSON.parse(
      JSON.stringify(
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2,
      ),
    );
    const unsavedDescription = "Unsaved draft survives catalog sync.";
    const expectedUnsavedDraft = JSON.parse(JSON.stringify(currentDraft));
    expectedUnsavedDraft.profiles["repository-scout"].overrides.description =
      unsavedDescription;
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    const flashRegion = await openAdvancedFields(user);
    const description = within(flashRegion).getByLabelText("Role description");
    await user.clear(description);
    await user.type(description, unsavedDescription);
    expect(description).toHaveValue(unsavedDescription);

    await user.click(
      await screen.findByRole("button", {
        name: "Repair missing model profiles",
      }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        {
          providerId: "router",
          action: "sync_catalog",
          subagentV2: expectedUnsavedDraft,
        },
      ),
    );
    const flashAfterSync = await openAdvancedFields(user);
    expect(
      within(flashAfterSync).getByLabelText("Role description"),
    ).toHaveValue(unsavedDescription);
    expect(
      screen.getByRole("switch", {
        name: "Enable qwen3.6 as a V2 sub-agent",
      }),
    ).not.toBeChecked();
  });

  it("offers one backend-owned batch removal action for every malformed profile", async () => {
    seedMalformedProfiles();
    const expectedValidProfile = {
      ...preservedValidProfile(),
      questionnaire: {
        ...preservedValidProfile().questionnaire,
        optimization: "speed" as const,
      },
      overrides: {
        ...preservedValidProfile().overrides,
        description: "UNSAVED_REMOVE_DESCRIPTION",
      },
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      await screen.findByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).toBeInTheDocument();
    expect(
      await screen.findByRole("region", {
        name: "Invalid capability configuration 2",
      }),
    ).toBeInTheDocument();
    await expectPreservedValidProfileInUi(user);
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Third-party first",
    );
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "Speed",
    );
    const description =
      within(flashRegion()).getByLabelText("Role description");
    await user.clear(description);
    await user.type(description, "UNSAVED_REMOVE_DESCRIPTION");
    const expectedDraft = JSON.parse(
      JSON.stringify(
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2,
      ),
    );
    expectedDraft.selectionPolicy = "third_party_first";
    expectedDraft.profiles["repository-scout"] = expectedValidProfile;
    await user.click(
      screen.getByRole("button", {
        name: "Delete all invalid capability configurations (2 items)",
      }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        {
          providerId: "router",
          action: "remove_all_invalid",
          subagentV2: expectedDraft,
        },
      ),
    );
    await waitFor(() =>
      expect(
        screen.queryByRole("region", {
          name: "Invalid capability configuration 1",
        }),
      ).not.toBeInTheDocument(),
    );
    expect(
      screen.queryByRole("region", {
        name: "Invalid capability configuration 2",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.getByLabelText("Third-party sub-agent selection policy"),
    ).toHaveValue("third_party_first");
    expect(
      within(flashRegion()).getByLabelText("Optimization target"),
    ).toHaveValue("speed");
    expect(
      within(flashRegion()).getByLabelText("Role description"),
    ).toHaveValue("UNSAVED_REMOVE_DESCRIPTION");
    expect(
      within(flashRegion()).getByLabelText("Developer instructions"),
    ).toHaveValue("KEEP_VALID_INSTRUCTIONS");
    const profilesAfterRemoval =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    expect(profilesAfterRemoval).toEqual({
      "repository-scout": expectedValidProfile,
    });
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_ALPHA",
    );
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_BETA",
    );
  });

  it("offers one backend-owned catalog recovery action for every malformed profile", async () => {
    seedMalformedProfiles();
    const expectedValidProfile = {
      ...preservedValidProfile(),
      overrides: {
        ...preservedValidProfile().overrides,
        roleName: "unsaved-recovery-role",
      },
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      await screen.findByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).toBeInTheDocument();
    expect(
      await screen.findByRole("region", {
        name: "Invalid capability configuration 2",
      }),
    ).toBeInTheDocument();
    await expectPreservedValidProfileInUi(user);
    const roleName = within(flashRegion()).getByLabelText("Role name");
    await user.clear(roleName);
    await user.type(roleName, "unsaved-recovery-role");
    const expectedDraft = JSON.parse(
      JSON.stringify(
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2,
      ),
    );
    expectedDraft.profiles["repository-scout"] = expectedValidProfile;
    await user.click(
      screen.getByRole("button", {
        name: "Restore all invalid capability configurations from the model catalog (2 items)",
      }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        {
          providerId: "router",
          action: "recover_all_invalid_from_catalog",
          subagentV2: expectedDraft,
        },
      ),
    );
    expect(
      await screen.findByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    ).toBeInTheDocument();
    expect(
      await screen.findByRole("button", {
        name: "Configure deepseek-v4-pro",
      }),
    ).toBeInTheDocument();
    expect(
      await screen.findByRole("button", {
        name: "Configure qwen3.6",
      }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("region", {
        name: "Invalid capability configuration 2",
      }),
    ).not.toBeInTheDocument();
    expect(within(flashRegion()).getByLabelText("Role name")).toHaveValue(
      "unsaved-recovery-role",
    );
    expect(
      within(flashRegion()).getByLabelText("Role description"),
    ).toHaveValue("KEEP_VALID_DESCRIPTION");
    const profilesAfterRecovery =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    expect(Object.keys(profilesAfterRecovery).sort()).toEqual([
      "deepseek-v4-pro",
      "qwen3.6",
      "repository-scout",
    ]);
    expect(profilesAfterRecovery["repository-scout"]).toEqual(
      expectedValidProfile,
    );
    expect(profilesAfterRecovery["deepseek-v4-pro"]).toEqual({
      model: "deepseek-v4-pro",
      enabled: false,
      questionnaire: {
        taskStrengths: ["complex_implementation"],
        optimization: "quality",
        writeScope: "complex_changes",
        preference: "eligible",
      },
      reasoning: { policy: "delegated" },
    });
    expect(profilesAfterRecovery["qwen3.6"]).toEqual({
      model: "qwen3.6",
      enabled: false,
      questionnaire: {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "eligible",
      },
      reasoning: { policy: "delegated" },
    });
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_ALPHA",
    );
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_BETA",
    );
  });

  it("offers a backend-owned sync action that removes every unroutable profile", async () => {
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    // The status fixture marks "offline-writer" (deepseek-v4-pro, no route) as
    // unroutable, so the sync button is offered with a count of 1.
    const syncButton = await screen.findByRole("button", {
      name: "Sync with catalog: delete unavailable models (1 items)",
    });
    expect(syncButton).toBeInTheDocument();

    await user.click(syncButton);

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        expect.objectContaining({
          providerId: "router",
          action: "prune_unroutable",
        }),
      ),
    );

    // The unroutable profile is removed from the persisted draft; the routable
    // profile is kept.
    const profilesAfterPrune =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    expect(Object.keys(profilesAfterPrune)).toEqual(["repository-scout"]);
    expect(profilesAfterPrune["offline-writer"]).toBeUndefined();
  });

  it("offers backend re-key recovery for a structurally usable canonical key mismatch", async () => {
    const legacyProfile = preservedValidProfile();
    const config =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2;
    config.profiles = {
      LEGACY_ALIAS_SENTINEL: legacyProfile,
    };
    ipcState.statusResponse = {
      mode: "v2",
      generationSource: "configured_profiles",
      profiles: [
        {
          routable: false,
          status: "invalid",
          nonGenerationReason: "invalid",
          warnings: [],
        },
      ],
      warnings: [],
    };
    const expectedDraft = JSON.parse(JSON.stringify(config));
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    expect(
      await screen.findByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    ).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("LEGACY_ALIAS_SENTINEL");
    await user.click(
      await screen.findByRole("button", {
        name: "Restore all invalid capability configurations from the model catalog (1 items)",
      }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        {
          providerId: "router",
          action: "recover_all_invalid_from_catalog",
          subagentV2: expectedDraft,
        },
      ),
    );
    const recovered = await openAdvancedFields(user);
    expect(within(recovered).getByLabelText("Role name")).toHaveValue(
      "keep-valid-role",
    );
    expect(within(recovered).getByLabelText("Role description")).toHaveValue(
      "KEEP_VALID_DESCRIPTION",
    );
    expect(
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
        "deepseek-v4-flash"
      ],
    ).toEqual(legacyProfile);
    expect(document.body.textContent).not.toContain("LEGACY_ALIAS_SENTINEL");
  });
});

describe("Codex Sub-Agent V2 searchable Accordion workspace", () => {
  it("sorts enabled routable profiles first and expands only one Accordion model", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    const triggers = await screen.findAllByRole("button", {
      name: /Configure deepseek-v4-/i,
    });
    expect(
      triggers.map((button) => button.getAttribute("aria-expanded")),
    ).toEqual(["true", "false"]);
    expect(triggers[0]).toHaveTextContent("deepseek-v4-flash");
    expect(within(triggers[0]).getByText("Third-party")).toBeVisible();
    expect(within(triggers[0]).getByText("Routable")).toBeVisible();
    expect(within(triggers[0]).getByText("Eligible")).toBeVisible();
    expect(within(triggers[0]).getByText("Reasoning medium")).toBeVisible();
    expect(within(triggers[0]).getByText("Manual overrides")).toBeVisible();
    expect(
      within(triggers[0]).getByText("Repository exploration"),
    ).toBeVisible();
    expect(
      screen.getByRole("switch", {
        name: "Enable deepseek-v4-flash as a V2 sub-agent",
      }),
    ).toBeChecked();

    await user.click(triggers[1]);

    expect(triggers[0]).toHaveAttribute("aria-expanded", "false");
    expect(triggers[1]).toHaveAttribute("aria-expanded", "true");
    expect(within(triggers[1]).getByText("Unroutable")).toBeVisible();
    expect(within(triggers[1]).getByText("Fallback")).toBeVisible();
    expect(
      within(triggers[1]).getByText("Complex implementation"),
    ).toBeVisible();
  });

  it("supports Accordion keyboard navigation without coupling the adjacent model Switch", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const triggers = await screen.findAllByRole("button", {
      name: /Configure deepseek-v4-/i,
    });
    const flashSwitch = screen.getByRole("switch", {
      name: "Enable deepseek-v4-flash as a V2 sub-agent",
    });
    const proSwitch = screen.getByRole("switch", {
      name: "Enable deepseek-v4-pro as a V2 sub-agent",
    });

    expect(triggers[0]).toHaveAttribute("aria-controls");
    const flashPanelId = triggers[0].getAttribute("aria-controls")!;
    expect(document.getElementById(flashPanelId)).toBe(
      screen.getByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    );
    expect(flashSwitch).toHaveAccessibleName(
      "Enable deepseek-v4-flash as a V2 sub-agent",
    );
    expect(proSwitch).toHaveAccessibleName(
      "Enable deepseek-v4-pro as a V2 sub-agent",
    );

    triggers[0].focus();
    await user.keyboard("{ArrowDown}");
    expect(triggers[1]).toHaveFocus();
    await user.keyboard("{Enter}");
    expect(triggers[0]).toHaveAttribute("aria-expanded", "false");
    expect(triggers[1]).toHaveAttribute("aria-expanded", "true");
    expect(triggers[1]).toHaveAttribute("aria-controls");
    const proPanelId = triggers[1].getAttribute("aria-controls")!;
    expect(proPanelId).not.toBe(flashPanelId);
    expect(document.getElementById(proPanelId)).toBe(
      screen.getByRole("region", {
        name: "deepseek-v4-pro sub-agent configuration",
      }),
    );

    expect(
      screen.getByRole("button", { name: "Edit deepseek-v4-pro" }),
    ).toBeDisabled();
    await user.tab();
    expect(proSwitch).toHaveFocus();
    expect(proSwitch).toBeChecked();
    await user.keyboard(" ");
    expect(proSwitch).not.toBeChecked();
    expect(triggers[1]).toHaveAttribute("aria-expanded", "true");
  });

  it("通过搜索模型、profile key 和 Provider 类型快速定位配置", async () => {
    await renderWorkspace();
    const search = await screen.findByRole("searchbox", {
      name: "Search sub-agent models",
    });

    fireEvent.change(search, { target: { value: "offline-writer" } });
    expect(
      screen.getByRole("button", { name: /Configure deepseek-v4-pro/i }),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /Configure deepseek-v4-flash/i }),
    ).not.toBeInTheDocument();

    fireEvent.change(search, { target: { value: "third_party" } });
    expect(
      screen.getAllByRole("button", { name: /Configure deepseek-v4-/i }),
    ).toHaveLength(2);
  });

  it("使用筛选区分已启用、待配置、不可路由并可恢复全部", async () => {
    seedPersistedPlan(true);
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "offline-writer"
    ].enabled = false;
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    const draftFilter = await screen.findByRole("button", {
      name: "Not configured",
    });
    await user.click(draftFilter);
    expect(draftFilter).toHaveAttribute("aria-pressed", "true");
    expect(
      screen.getByRole("button", { name: /Configure deepseek-v4-pro/i }),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /Configure deepseek-v4-flash/i }),
    ).not.toBeInTheDocument();

    const unroutableFilter = screen.getByRole("button", { name: "Unroutable" });
    await user.click(unroutableFilter);
    expect(unroutableFilter).toHaveAttribute("aria-pressed", "true");
    expect(
      screen.getByRole("button", { name: /Configure deepseek-v4-pro/i }),
    ).toBeVisible();

    const enabledFilter = screen.getByRole("button", { name: "Enabled" });
    await user.click(enabledFilter);
    expect(
      screen.getByRole("button", { name: /Configure deepseek-v4-flash/i }),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: /Configure deepseek-v4-pro/i }),
    ).not.toBeInTheDocument();

    const allFilter = screen.getByRole("button", { name: "All" });
    await user.click(allFilter);
    expect(allFilter).toHaveAttribute("aria-pressed", "true");
    expect(
      screen.getAllByRole("button", { name: /Configure deepseek-v4-/i }),
    ).toHaveLength(2);
  });

  it("在搜索和筛选无结果时提供可执行的清除入口", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await user.type(
      await screen.findByRole("searchbox", { name: "Search sub-agent models" }),
      "model-does-not-exist",
    );

    expect(
      screen.getByText("No sub-agent models match the filters"),
    ).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Clear filters" }));
    expect(
      screen.getAllByRole("button", { name: /Configure deepseek-v4-/i }),
    ).toHaveLength(2);
  });

  it("keeps invalid profiles in the repair area while normal models are filtered", async () => {
    seedMalformedProfiles();
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();

    await user.type(
      await screen.findByRole("searchbox", { name: "Search sub-agent models" }),
      "model-does-not-exist",
    );

    expect(
      screen.getByText("No sub-agent models match the filters"),
    ).toBeVisible();
    expect(
      screen.getByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).toBeVisible();
    expect(
      screen.getByRole("region", {
        name: "Invalid capability configuration 2",
      }),
    ).toBeVisible();
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_ALPHA",
    );
    expect(document.body.textContent).not.toContain(
      "RAW_INVALID_PROFILE_KEY_BETA",
    );
  });

  it("keeps 高级字段 and generated TOML collapsed until requested", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = flashRegion();

    expect(
      within(flash).getByRole("group", { name: "Task strengths" }),
    ).toBeVisible();
    expect(
      within(flash).queryByLabelText("Role description"),
    ).not.toBeInTheDocument();
    expect(
      within(flash).queryByText(previewFixture.tomlPreview, {
        normalizer: getDefaultNormalizer({
          trim: false,
          collapseWhitespace: false,
        }),
      }),
    ).not.toBeInTheDocument();

    await openAdvancedFields(user);
    expect(within(flash).getByLabelText("Role description")).toBeVisible();
    await openGeneratedOutput(user);
    expect(
      within(flash).getByText(previewFixture.tomlPreview, {
        normalizer: getDefaultNormalizer({
          trim: false,
          collapseWhitespace: false,
        }),
      }),
    ).toBeVisible();
  });

  it("用清晰的模型目录动作保留完整未保存草稿", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "Quality",
    );
    const expectedUnsavedDraft = JSON.parse(
      JSON.stringify(
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2,
      ),
    );
    expectedUnsavedDraft.profiles[
      "repository-scout"
    ].questionnaire.optimization = "quality";

    expect(
      screen.getByText(
        "Normally, new models are added automatically when the provider is saved and disabled by default. Use this only to repair missing entries caused by historical config or interrupted operations; existing questionnaires and manual settings are preserved.",
      ),
    ).toBeVisible();
    await user.click(
      screen.getByRole("button", { name: "Repair missing model profiles" }),
    );

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "reconcile_codex_subagent_v2_profiles",
        {
          providerId: "router",
          action: "sync_catalog",
          subagentV2: expectedUnsavedDraft,
        },
      ),
    );
    expect(
      await screen.findByText(
        "Missing model profiles repaired; existing settings were preserved; Database and Codex Agent file were written and read back successfully; restart Codex/app-server and create a new session to apply",
      ),
    ).toBeVisible();
  });

  it("reports a legal inactive/not_required reconcile without claiming role files were applied", async () => {
    ipcState.nextProjection = { status: "not_required" };
    const user = userEvent.setup();
    await renderWorkspace();

    await user.click(
      screen.getByRole("button", { name: "Repair missing model profiles" }),
    );

    expect(
      await screen.findByText(
        "Missing model profiles repaired; existing settings were preserved; Database saved; the current plan is inactive, so the Codex Agent file was not changed",
      ),
    ).toBeVisible();
    expect(
      screen.queryByText(
        /Codex Agent file were written and read back successfully/,
      ),
    ).toBeNull();
  });

  it("在粘性保存区反馈未保存和保存成功状态", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    expect(screen.getByText("All changes saved")).toBeVisible();
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "Quality",
    );
    expect(screen.getByText("Unsaved changes")).toBeVisible();

    await saveV2(user);

    expect(
      await screen.findByText(
        "Database and Codex Agent file were written and read back successfully; restart Codex/app-server and create a new session to apply",
      ),
    ).toBeVisible();
    expect(screen.getByText("All changes saved")).toBeVisible();
  });

  it("does not report success when the backend omits write verification", async () => {
    ipcState.omitWriteVerification = true;
    const user = userEvent.setup();
    await renderWorkspace();
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "Quality",
    );

    await saveV2(user);

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Backend did not return Codex Agent file-write verification.",
    );
    expect(
      screen.queryByText(
        /Codex Agent file were written and read back successfully/,
      ),
    ).toBeNull();
  });

  it.each([
    ["missing", undefined],
    ["incorrect", "already_active"],
  ])(
    "does not report ordinary save success when verification.activation is %s",
    async (_label, activation) => {
      ipcState.nextVerification = appliedVerification({ activation });
      const user = userEvent.setup();
      await renderWorkspace();
      await chooseOption(
        user,
        within(flashRegion()).getByLabelText("Optimization target"),
        "Quality",
      );

      await saveV2(user);

      expect(
        await screen.findByText(
          "Backend returned inconsistent Codex Agent activation conditions.",
        ),
      ).toBeVisible();
      expect(
        screen.queryByText(
          /Codex Agent file were written and read back successfully/,
        ),
      ).toBeNull();
    },
  );

  it("persists explicit text and image input capability in the V2 profile JSON", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const capability = within(flashRegion()).getByLabelText("Input capability");

    await chooseOption(user, capability, "Text and image");
    await saveV2(user);

    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].inputModalities,
      ).toEqual(["text", "image"]),
    );
  });
});

describe("Codex Sub-Agent V2 reasoning bulk controls and scroll containment", () => {
  it("selects max only for supported profiles and waits for Save before persistence", async () => {
    const user = userEvent.setup();
    ipcState.reasoningCapabilities = {
      "DEEPSEEK-V4-FLASH": deepseekReasoningCapability,
      "deepseek-v4-pro": {
        ...deepseekReasoningCapability,
        codexSelectableEfforts: ["low", "high"],
      },
    };
    const originalProfiles = JSON.parse(
      JSON.stringify(
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2
          .profiles,
      ),
    );
    await mountWorkspaceFromPersistedPlan();
    expect(
      await screen.findByText("Max effort: 0 / 1 supported profiles"),
    ).toBeVisible();
    expect(
      within(flashRegion()).getByText(
        "New Sub-Agent selections offer only Max or High. High is preferred when supported; Max remains available when explicitly selected. If neither is supported, no fixed effort is invented. Saved legacy choices are kept read-only.",
      ),
    ).toBeVisible();
    const action = screen.getByRole("button", {
      name: "Use Max where supported",
    });
    await waitFor(() => expect(action).toBeEnabled());
    expect(v2PersistenceCalls()).toHaveLength(0);

    await user.click(action);

    expect(
      within(flashRegion()).getByLabelText("Model reasoning effort"),
    ).toHaveValue("max");
    expect(
      screen.getByText("Max effort: 1 / 1 supported profiles"),
    ).toBeVisible();
    expect(action).toBeDisabled();
    expect(
      screen.getByText(
        "Selected Max for supported profiles (1). Save to keep these settings.",
      ),
    ).toBeVisible();
    expect(
      within(
        screen.getByRole("button", { name: "Configure deepseek-v4-pro" }),
      ).getByText("Reasoning high"),
    ).toBeVisible();
    expect(v2PersistenceCalls()).toHaveLength(0);
    expect(
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles,
    ).toEqual(originalProfiles);

    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles,
      ).toEqual({
        ...originalProfiles,
        "repository-scout": {
          ...originalProfiles["repository-scout"],
          reasoning: { policy: "fixed", effort: "max" },
        },
      }),
    );
  });

  it("disables bulk max until the changed draft has a current capability response", async () => {
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const action = screen.getByRole("button", {
      name: "Use Max where supported",
    });
    await waitFor(() => expect(action).toBeEnabled());
    let resolveCapabilities!: (
      result: Record<string, CodexSubagentReasoningCapability>,
    ) => void;
    const pendingCapabilities = new Promise<
      Record<string, CodexSubagentReasoningCapability>
    >((resolve) => {
      resolveCapabilities = resolve;
    });
    const capabilitySpy = vi
      .spyOn(codexSubagentV2Api, "getReasoningCapabilities")
      .mockReturnValueOnce(pendingCapabilities);
    try {
      await chooseOption(
        user,
        screen.getByLabelText("Third-party sub-agent selection policy"),
        "third_party_first",
      );
      expect(action).toBeDisabled();
      expect(
        screen.getByText("Checking current model capabilities…"),
      ).toBeVisible();
      await waitFor(() => expect(capabilitySpy).toHaveBeenCalledTimes(1));
      expect(action).toBeDisabled();
      resolveCapabilities({
        "DEEPSEEK-V4-FLASH": unknownReasoningCapability,
        "DEEPSEEK-V4-PRO": unknownReasoningCapability,
      });
      expect(
        await screen.findByText("No profiles currently advertise max"),
      ).toBeVisible();
      expect(action).toBeDisabled();
      expect(
        within(flashRegion()).getByLabelText("Model reasoning effort"),
      ).toHaveValue("medium");
      expect(v2PersistenceCalls()).toHaveLength(0);
    } finally {
      resolveCapabilities({});
      capabilitySpy.mockRestore();
    }
  });

  it("does not touch malformed or unsupported profiles when applying max", async () => {
    const user = userEvent.setup();
    const profiles =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    profiles["broken-profile"] = {
      model: "deepseek-v4-flash",
      reasoning: null,
    };
    profiles["offline-writer"].reasoning = { policy: "disabled" };
    ipcState.reasoningCapabilities = {
      "deepseek-v4-flash": deepseekReasoningCapability,
      "deepseek-v4-pro": unknownReasoningCapability,
    };
    await mountWorkspaceFromPersistedPlan();
    expect(
      await screen.findByText("Max effort: 0 / 1 supported profiles"),
    ).toBeVisible();

    await user.click(
      screen.getByRole("button", { name: "Use Max where supported" }),
    );

    expect(
      screen.getByRole("region", {
        name: "Invalid capability configuration 1",
      }),
    ).toBeVisible();
    expect(
      within(
        screen.getByRole("button", { name: "Configure deepseek-v4-pro" }),
      ).getByText("Reasoning disabled"),
    ).toBeVisible();
    expect(
      screen.getByText("Max effort: 1 / 1 supported profiles"),
    ).toBeVisible();
    expect(profiles["broken-profile"]).toEqual({
      model: "deepseek-v4-flash",
      reasoning: null,
    });
    expect(v2PersistenceCalls()).toHaveLength(0);
  });

  it("does not authorize max from preview or status fallback when the current capability map is empty", async () => {
    ipcState.reasoningCapabilities = {};
    await mountWorkspaceFromPersistedPlan();
    expect(
      await screen.findByText("No profiles currently advertise max"),
    ).toBeVisible();
    await waitFor(() =>
      expect(
        screen.queryByText("Checking current model capabilities…"),
      ).not.toBeInTheDocument(),
    );
    expect(
      screen.getByRole("button", { name: "Use Max where supported" }),
    ).toBeDisabled();
    expect(
      within(flashRegion()).getByLabelText("Model reasoning effort"),
    ).toHaveValue("medium");
    expect(v2PersistenceCalls()).toHaveLength(0);
  });

  it("uses the latest case-insensitive capability map instead of stale max diagnostics", async () => {
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    await screen.findByText("Max effort: 0 / 2 supported profiles");
    ipcState.reasoningCapabilities = {
      "DEEPSEEK-V4-FLASH": {
        ...deepseekReasoningCapability,
        codexSelectableEfforts: ["low", "high"],
      },
      "DEEPSEEK-V4-PRO": unknownReasoningCapability,
    };
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "third_party_first",
    );

    expect(
      await screen.findByText("No profiles currently advertise max"),
    ).toBeVisible();
    expect(
      screen.getByRole("button", { name: "Use Max where supported" }),
    ).toBeDisabled();
    expect(
      within(flashRegion()).getByLabelText("Model reasoning effort"),
    ).toHaveValue("medium");
    expect(v2PersistenceCalls()).toHaveLength(0);
  });

  it("skips offscreen layout only for closed cards and restores the expanded editor", async () => {
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const flashTrigger = screen.getByRole("button", {
      name: "Configure deepseek-v4-flash",
    });
    const proTrigger = screen.getByRole("button", {
      name: "Configure deepseek-v4-pro",
    });
    const flashCard = flashTrigger.closest<HTMLElement>("[data-profile-tone]")!;
    const proCard = proTrigger.closest<HTMLElement>("[data-profile-tone]")!;
    expect(flashCard.style.contentVisibility).toBe("");
    expect(proCard.style.contentVisibility).toBe("auto");
    expect(proCard.style.containIntrinsicBlockSize).toBe("auto 9rem");

    await user.click(proTrigger);

    expect(flashTrigger).toHaveAttribute("aria-expanded", "false");
    expect(proTrigger).toHaveAttribute("aria-expanded", "true");
    expect(flashCard.style.contentVisibility).toBe("auto");
    expect(proCard.style.contentVisibility).toBe("");
    expect(proCard.style.containIntrinsicBlockSize).toBe("");
    expect(
      screen.getByRole("region", {
        name: "deepseek-v4-pro sub-agent configuration",
      }),
    ).toBeVisible();
    expect(
      screen.getByRole("switch", {
        name: "Enable deepseek-v4-pro as a V2 sub-agent",
      }),
    ).toBeChecked();
  });
});

describe("Codex Sub-Agent V2 shared editor accessible areas", () => {
  it.each([
    ["an authoritative empty projected catalog", { models: [] }],
    [
      "a projected catalog containing only an excluded model",
      {
        models: [
          {
            model: "deepseek-v4-flash",
            enabled: false,
            inputModalities: ["text", "image"],
          },
        ],
      },
    ],
  ])(
    "does not infer modalities from stale provider rows with %s",
    async (_, catalog) => {
      const selectedPlan = plan(true);
      selectedPlan.settingsConfig.modelCatalog = {
        models: [
          { model: "deepseek-v4-flash", inputModalities: ["text", "image"] },
        ],
      };
      render(
        <QueryClientProvider client={createQueryClient()}>
          <CodexSubagentProfileEditor
            provider={selectedPlan}
            modelCatalog={catalog}
          />
        </QueryClientProvider>,
      );
      expect(
        within(
          await screen.findByRole("region", {
            name: "deepseek-v4-flash sub-agent configuration",
          }),
        ).getByLabelText("Input capability"),
      ).toHaveValue("unknown");
    },
  );

  it("shows catalog-derived text-only capability before the legacy profile is resaved", async () => {
    seedPersistedPlan(true);
    ipcState.providers["third-party"].settingsConfig.modelCatalog.models[0] = {
      ...ipcState.providers["third-party"].settingsConfig.modelCatalog
        .models[0],
      inputModalities: ["text"],
      textOnly: true,
      supportsImage: false,
    };
    await mountWorkspaceFromPersistedPlan();

    expect(
      within(flashRegion()).getByLabelText("Input capability"),
    ).toHaveValue("text_only");
  });

  it("disables editing for an unavailable model and keeps routable models editable", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    expect(
      screen.getByRole("button", { name: "Edit deepseek-v4-pro" }),
    ).toBeDisabled();
    await user.click(
      screen.getByRole("button", { name: "Edit deepseek-v4-flash" }),
    );

    expect(
      screen.getByRole("region", {
        name: "deepseek-v4-flash sub-agent configuration",
      }),
    ).toBeVisible();
  });

  it("keeps the questionnaire visible and advanced areas collapsed", async () => {
    const user = userEvent.setup();
    await renderWorkspace();

    expect(
      await screen.findByRole("heading", { name: "Selection policy" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "Configure deepseek-v4-flash" }),
    ).toHaveAttribute("aria-expanded", "true");
    const flash = flashRegion();
    expect(
      within(flash).getByRole("group", { name: "Task strengths" }),
    ).toBeVisible();
    const advanced = within(flash).getByRole("button", {
      name: "Advanced fields",
    });
    const generated = within(flash).getByRole("button", {
      name: "Generated result and TOML",
    });
    expect(advanced).toHaveAttribute("aria-expanded", "false");
    expect(generated).toHaveAttribute("aria-expanded", "false");

    await user.click(advanced);
    expect(within(flash).getByLabelText("Role description")).toBeVisible();
    await user.click(generated);
    expect(
      within(flashBackendRegion()).getByText("Requested role name"),
    ).toBeVisible();
  });
});

describe("Codex Sub-Agent V2 governance clarity", () => {
  it("labels write scope as instruction guidance rather than an enforced sandbox", async () => {
    await renderWorkspace();
    const scope = within(flashRegion()).getByRole("combobox", {
      name: "Write scope (instruction guidance)",
    });
    expect(scope).toHaveAccessibleDescription(
      "Behavioral guidance only; this does not enforce a sandbox or lock tools.",
    );
    expect(scope).toHaveValue("read_only");
    expect(scope).toBeEnabled();
    expect(
      vi
        .mocked(invoke)
        .mock.calls.some(([command]) => command === "update_codex_subagent_v2"),
    ).toBe(false);
  });

  it("explains baseline-preserving custom role text without granting lifecycle or release authority", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const instructions = within(await openAdvancedFields(user)).getByLabelText(
      "Developer instructions",
    );
    expect(instructions).toHaveAccessibleDescription(
      "Custom text supplements the baseline; it cannot replace scope, ownership, or repository instructions. These are behavioral rules, not an execution sandbox.",
    );
    expect(
      screen.getByText(
        "Delegating a task does not authorize image or release builds, shared-process or container lifecycle changes, installation, publishing, or release. These actions require explicit user authorization and compliance with repository rules. Scoped test compilation is allowed only within authorized work.",
      ),
    ).toBeVisible();
    await user.clear(instructions);
    await user.type(instructions, "Collect evidence for the parent agent.");
    await saveV2(user);
    const savedProfile =
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ];
    expect(savedProfile.overrides.developerInstructions).toBe(
      "Collect evidence for the parent agent.",
    );
    expect(savedProfile.questionnaire.writeScope).toBe("read_only");
    expect(savedProfile).not.toHaveProperty("sandbox");
    expect(savedProfile).not.toHaveProperty("toolPermissions");
  });

  it("separates inherited host permissions and high/max effort from operational access", async () => {
    await renderWorkspace();
    const boundary = screen.getByRole("region", {
      name: "Guidance and execution permissions",
    });
    expect(
      within(boundary).getByText(
        "Custom role text supplements generated baseline instructions; it cannot replace baseline scope, ownership, or repository restrictions.",
      ),
    ).toBeVisible();
    expect(
      within(boundary).getByText(
        "Host sandbox and tool permissions are inherited separately. High/Max changes reasoning effort, not operational access. Instruction guidance does not guarantee model compliance.",
      ),
    ).toBeVisible();
    expect(
      vi
        .mocked(invoke)
        .mock.calls.some(
          ([command]) =>
            command === "update_codex_subagent_v2" ||
            command === "update_codex_subagent_policy",
        ),
    ).toBe(false);
  });
});

describe("Codex Sub-Agent V2 editable instruction projection", () => {
  const editableProse = "Inspect the assigned sources.";
  const customProse = `${editableProse} Return concrete evidence.`;
  const oldEffectiveInstructions = `${editableProse}\nOLD_READ_ONLY_SCOPE\nCANONICAL_BASELINE_GOVERNANCE`;
  const currentEffectiveInstructions = `${customProse}\nCURRENT_BOUNDED_SCOPE\nCANONICAL_BASELINE_GOVERNANCE`;

  async function mountAutomaticInstructionProfile() {
    seedPersistedPlan(true);
    delete ipcState.providers.router.settingsConfig.codexRouting.subagentV2
      .profiles["repository-scout"].overrides.developerInstructions;
    await mountWorkspaceFromPersistedPlan();
  }

  it("keeps generated policy out of automatic instruction edits and persisted overrides", async () => {
    ipcState.instructionPreviewResponses = {
      read_only: {
        editableDeveloperInstructions: editableProse,
        developerInstructions: oldEffectiveInstructions,
      },
    };
    const user = userEvent.setup();
    await mountAutomaticInstructionProfile();
    const instructions = within(await openAdvancedFields(user)).getByLabelText(
      "Developer instructions",
    );
    await waitFor(() => expect(instructions).toHaveValue(editableProse));
    await user.type(instructions, " Return concrete evidence.");
    await saveV2(user);
    const saved =
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ];
    expect(saved.overrides.developerInstructions).toBe(customProse);
    expect(saved.overrides.developerInstructions).not.toContain(
      "OLD_READ_ONLY_SCOPE",
    );
    expect(saved.overrides.developerInstructions).not.toContain(
      "CANONICAL_BASELINE_GOVERNANCE",
    );
    expect(saved).not.toHaveProperty("editableDeveloperInstructions");
  });

  it("keeps raw prose clean when a scope change refreshes the full canonical boundary", async () => {
    ipcState.instructionPreviewResponses = {
      read_only: {
        editableDeveloperInstructions: editableProse,
        developerInstructions: oldEffectiveInstructions,
      },
      bounded_changes: {
        editableDeveloperInstructions: customProse,
        developerInstructions: currentEffectiveInstructions,
      },
    };
    const user = userEvent.setup();
    await mountAutomaticInstructionProfile();
    const region = await openAdvancedFields(user);
    const instructions = within(region).getByLabelText(
      "Developer instructions",
    );
    await waitFor(() => expect(instructions).toHaveValue(editableProse));
    await user.type(instructions, " Return concrete evidence.");
    await user.selectOptions(
      within(region).getByLabelText("Write scope (instruction guidance)"),
      "bounded_changes",
    );
    await waitFor(() =>
      expect(
        vi.mocked(invoke).mock.calls.some(([command, args]) => {
          const profile = (
            args as { profile?: CodexSubagentV2Profile } | undefined
          )?.profile;
          return (
            command === "preview_codex_subagent_profile" &&
            profile?.questionnaire.writeScope === "bounded_changes" &&
            profile?.overrides?.developerInstructions === customProse
          );
        }),
      ).toBe(true),
    );
    await openGeneratedOutput(user);
    const effective = await within(flashBackendRegion()).findByText(
      /CURRENT_BOUNDED_SCOPE/,
    );
    expect(effective.textContent).toBe(currentEffectiveInstructions);
    expect(
      effective.textContent?.match(/CANONICAL_BASELINE_GOVERNANCE/g),
    ).toHaveLength(1);
    expect(effective).not.toHaveTextContent("OLD_READ_ONLY_SCOPE");
    expect(instructions).toHaveValue(customProse);
    await saveV2(user);
    const saved =
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ];
    expect(saved.questionnaire.writeScope).toBe("bounded_changes");
    expect(saved.overrides.developerInstructions).toBe(customProse);
    expect(saved.overrides.developerInstructions).not.toContain(
      "CANONICAL_BASELINE_GOVERNANCE",
    );
  });

  it("keeps generated modality guards out of automatic description edits and persisted overrides", async () => {
    const editableDescription = "A role for repository analysis.";
    const customDescription = `${editableDescription} Return actionable findings.`;
    ipcState.instructionPreviewResponses = {
      read_only: {
        editableDeveloperInstructions: editableProse,
        developerInstructions: oldEffectiveInstructions,
        editableDescription,
        description: `${editableDescription} CANONICAL_MODALITY_GUARD`,
      },
    };
    const user = userEvent.setup();
    await mountAutomaticInstructionProfile();
    const description = within(await openAdvancedFields(user)).getByLabelText(
      "Role description",
    );
    await waitFor(() => expect(description).toHaveValue(editableDescription));
    await user.type(description, " Return actionable findings.");
    ipcState.instructionPreviewResponses.read_only = {
      ...ipcState.instructionPreviewResponses.read_only,
      editableDescription: customDescription,
      description: `${customDescription} CANONICAL_MODALITY_GUARD`,
    };
    await waitFor(() =>
      expect(
        vi.mocked(invoke).mock.calls.some(([command, args]) => {
          const profile = (
            args as { profile?: CodexSubagentV2Profile } | undefined
          )?.profile;
          return (
            command === "preview_codex_subagent_profile" &&
            profile?.overrides?.description === customDescription
          );
        }),
      ).toBe(true),
    );
    await openGeneratedOutput(user);
    const fullDescription = await within(flashBackendRegion()).findByText(
      /CANONICAL_MODALITY_GUARD/,
    );
    expect(fullDescription.textContent).toBe(
      `${customDescription} CANONICAL_MODALITY_GUARD`,
    );
    expect(
      fullDescription.textContent?.match(/CANONICAL_MODALITY_GUARD/g),
    ).toHaveLength(1);
    await saveV2(user);
    const saved =
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ];
    expect(saved.overrides.description).toBe(customDescription);
    expect(saved.overrides.description).not.toContain(
      "CANONICAL_MODALITY_GUARD",
    );
    expect(saved).not.toHaveProperty("editableDescription");
  });

  it("does not copy full policy when an older preview omits editable instructions", async () => {
    ipcState.instructionPreviewResponses = {
      read_only: { developerInstructions: oldEffectiveInstructions },
    };
    const user = userEvent.setup();
    await mountAutomaticInstructionProfile();
    const instructions = within(await openAdvancedFields(user)).getByLabelText(
      "Developer instructions",
    );
    await openGeneratedOutput(user);
    await within(flashBackendRegion()).findByText(/OLD_READ_ONLY_SCOPE/);
    expect(instructions).toHaveValue("");
    await user.type(instructions, "User-authored role prose.");
    await saveV2(user);
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].overrides.developerInstructions,
    ).toBe("User-authored role prose.");
  });
});

describe("Codex Sub-Agent V2 dual-theme visual contract", () => {
  it("uses the MultiRouter blue, violet, and cyan hierarchy in both themes", async () => {
    await renderWorkspace();

    const editor = document.querySelector<HTMLElement>(
      '[data-theme-contract="codex-subagent-v2"]',
    );
    if (!editor) throw new Error("missing V2 theme contract root");
    expect(editor).toHaveClass(
      "from-blue-50/80",
      "to-violet-50/70",
      "dark:from-blue-950/25",
      "dark:to-violet-950/20",
    );

    const strategy = editor.querySelector<HTMLElement>(
      '[data-subagent-panel="strategy"]',
    );
    const catalog = editor.querySelector<HTMLElement>(
      '[data-subagent-panel="catalog"]',
    );
    expect(strategy).toHaveClass(
      "border-blue-200",
      "bg-blue-50/70",
      "dark:border-blue-500/40",
      "dark:bg-blue-950/20",
    );
    expect(catalog).toHaveClass(
      "border-cyan-200/70",
      "bg-cyan-50/60",
      "dark:border-cyan-500/30",
      "dark:bg-cyan-950/15",
    );
  });

  it("assigns semantic paired colors to routable and unroutable model cards", async () => {
    await renderWorkspace();

    const flashTrigger = await screen.findByRole("button", {
      name: "Configure deepseek-v4-flash",
    });
    const proTrigger = screen.getByRole("button", {
      name: "Configure deepseek-v4-pro",
    });
    const flashCard = flashTrigger.closest<HTMLElement>(
      '[data-profile-tone="enabled-routable"]',
    );
    const proCard = proTrigger.closest<HTMLElement>(
      '[data-profile-tone="unroutable"]',
    );
    expect(flashCard).toHaveClass(
      "border-emerald-200",
      "bg-emerald-50/70",
      "dark:border-emerald-500/40",
      "dark:bg-emerald-950/25",
    );
    expect(proCard).toHaveClass(
      "border-border/70",
      "bg-muted/35",
      "dark:border-slate-700/70",
      "dark:bg-slate-900/35",
    );
  });

  it("renders questionnaire choices as dual-theme capability chips", async () => {
    await renderWorkspace();
    const flash = flashRegion();
    const selectedChip = within(flash)
      .getByRole("checkbox", { name: "Repository exploration" })
      .closest("label");
    const idleChip = within(flash)
      .getByRole("checkbox", { name: "Complex debugging" })
      .closest("label");

    expect(selectedChip).toHaveClass(
      "border-sky-300",
      "bg-sky-100/80",
      "text-sky-950",
      "dark:border-sky-500/50",
      "dark:bg-sky-500/15",
      "dark:text-sky-100",
    );
    expect(idleChip).toHaveClass("bg-background/70", "dark:bg-slate-950/35");
  });

  it("distinguishes advanced, TOML, saved, and dirty states by paired colors", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = flashRegion();
    expect(
      within(flash).getByRole("button", { name: "Advanced fields" }),
    ).toHaveClass(
      "border-violet-200",
      "bg-violet-50",
      "dark:border-violet-500/40",
      "dark:bg-violet-950/25",
    );
    expect(
      within(flash).getByRole("button", { name: "Generated result and TOML" }),
    ).toHaveClass(
      "border-cyan-200",
      "bg-cyan-50",
      "dark:border-cyan-500/40",
      "dark:bg-cyan-950/25",
    );

    const savedBar = document.querySelector<HTMLElement>(
      '[data-save-state="saved"]',
    );
    expect(savedBar).toHaveClass(
      "border-emerald-200",
      "bg-emerald-50/95",
      "dark:border-emerald-500/40",
      "dark:bg-emerald-950/90",
    );

    await chooseOption(
      user,
      within(flash).getByLabelText("Optimization target"),
      "Quality",
    );
    const dirtyBar = document.querySelector<HTMLElement>(
      '[data-save-state="dirty"]',
    );
    expect(dirtyBar).toHaveClass(
      "border-blue-200",
      "bg-blue-50/95",
      "dark:border-blue-500/40",
      "dark:bg-blue-950/90",
    );
  });
});

describe("Codex Sub-Agent V2 persisted interactions", () => {
  it.each([
    ["Balanced", "balanced"],
    ["Official first", "official_first"],
    ["Third-party first", "third_party_first"],
  ])(
    "saves policy option %s as %s through the focused atomic command",
    async (optionName, persistedValue) => {
      const user = userEvent.setup();
      if (optionName === "Balanced") {
        seedPersistedPlan(true);
        ipcState.providers.router.settingsConfig.codexRouting.subagentV2.selectionPolicy =
          "official_first";
        await mountWorkspaceFromPersistedPlan();
      } else {
        await renderWorkspace();
      }
      const policy = await screen.findByLabelText(
        "Third-party sub-agent selection policy",
      );
      await chooseOption(user, policy, optionName);
      await saveV2(user);
      await expectSavedSettingsConfig({
        codexRouting: {
          schemaVersion: 2,
          enabled: true,
          routes: [currentV2Route()],
          subagentV2: {
            schemaVersion: 2,
            selectionPolicy: persistedValue,
            profiles: {
              "repository-scout": {
                model: "deepseek-v4-flash",
                enabled: true,
                questionnaire: {
                  taskStrengths: ["repository_exploration"],
                  optimization: "balanced",
                  writeScope: "read_only",
                  preference: "eligible",
                },
                reasoning: { policy: "fixed", effort: "medium" },
                overrides: {
                  roleName: "repository-scout",
                  developerInstructions: "Do not modify source files.",
                },
              },
              "offline-writer": {
                model: "deepseek-v4-pro",
                enabled: true,
                questionnaire: {
                  taskStrengths: ["complex_implementation"],
                  optimization: "quality",
                  writeScope: "complex_changes",
                  preference: "fallback",
                },
                reasoning: { policy: "fixed", effort: "high" },
              },
            },
          },
        },
      });
    },
  );

  it("changes only the selected model enabled flag in the full save payload", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await user.click(
      screen.getByRole("switch", {
        name: "Enable deepseek-v4-flash as a V2 sub-agent",
      }),
    );
    await saveV2(user);
    await expectSavedSettingsConfig({
      codexRouting: {
        schemaVersion: 2,
        enabled: true,
        routes: [currentV2Route()],
        subagentV2: {
          schemaVersion: 2,
          selectionPolicy: "balanced",
          profiles: {
            "repository-scout": {
              model: "deepseek-v4-flash",
              enabled: false,
              questionnaire: {
                taskStrengths: ["repository_exploration"],
                optimization: "balanced",
                writeScope: "read_only",
                preference: "eligible",
              },
              reasoning: { policy: "fixed", effort: "medium" },
              overrides: {
                roleName: "repository-scout",
                developerInstructions: "Do not modify source files.",
              },
            },
            "offline-writer": {
              model: "deepseek-v4-pro",
              enabled: true,
              questionnaire: {
                taskStrengths: ["complex_implementation"],
                optimization: "quality",
                writeScope: "complex_changes",
                preference: "fallback",
              },
              reasoning: { policy: "fixed", effort: "high" },
            },
          },
        },
      },
    });
  });

  it("saves exactly one strength selected through a real checkbox", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const strengths = within(
      within(flashRegion()).getByRole("group", { name: "Task strengths" }),
    );
    await user.click(strengths.getByDisplayValue("repository_exploration"));
    await user.click(strengths.getByDisplayValue("testing"));
    await saveV2(user);
    await expectSavedSubagentV2({
      schemaVersion: 2,
      selectionPolicy: "balanced",
      profiles: {
        "repository-scout": {
          model: "deepseek-v4-flash",
          enabled: true,
          questionnaire: {
            taskStrengths: ["testing"],
            optimization: "balanced",
            writeScope: "read_only",
            preference: "eligible",
          },
          reasoning: { policy: "fixed", effort: "medium" },
          overrides: {
            roleName: "repository-scout",
            developerInstructions: "Do not modify source files.",
          },
        },
        "offline-writer": {
          model: "deepseek-v4-pro",
          enabled: true,
          questionnaire: {
            taskStrengths: ["complex_implementation"],
            optimization: "quality",
            writeScope: "complex_changes",
            preference: "fallback",
          },
          reasoning: { policy: "fixed", effort: "high" },
        },
      },
    });
  });

  it("saves five unique strengths in stable click order", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const strengths = within(
      within(flashRegion()).getByRole("group", { name: "Task strengths" }),
    );
    for (const value of [
      "long_context_reading",
      "evidence_collection",
      "summarization",
      "testing",
    ]) {
      await user.click(strengths.getByDisplayValue(value));
    }
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].questionnaire.taskStrengths,
      ).toEqual([
        "repository_exploration",
        "long_context_reading",
        "evidence_collection",
        "summarization",
        "testing",
      ]),
    );
  });

  it("does not duplicate a strength after deselect and reselect", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const checkbox = within(
      within(flashRegion()).getByRole("group", { name: "Task strengths" }),
    ).getByDisplayValue("repository_exploration");
    await user.click(checkbox);
    await user.click(checkbox);
    await user.click(checkbox);
    await user.click(checkbox);
    await chooseOption(
      user,
      screen.getByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].questionnaire.taskStrengths,
      ).toEqual(["repository_exploration"]),
    );
  });

  it("rejects a sixth strength with a visible limit and preserves the first five", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const strengths = within(
      within(flashRegion()).getByRole("group", { name: "Task strengths" }),
    );
    for (const value of [
      "long_context_reading",
      "evidence_collection",
      "summarization",
      "testing",
    ]) {
      await user.click(strengths.getByDisplayValue(value));
    }
    await user.click(strengths.getByDisplayValue("high_risk_review"));
    expect(
      await screen.findByText("Choose at most 5 task strengths"),
    ).toBeInTheDocument();
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].questionnaire.taskStrengths,
      ).toEqual([
        "repository_exploration",
        "long_context_reading",
        "evidence_collection",
        "summarization",
        "testing",
      ]),
    );
  });

  it.each([
    [
      "Optimization target",
      "speed",
      "quality",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "speed",
        writeScope: "read_only",
        preference: "eligible",
      },
    ],
    [
      "Optimization target",
      "balanced",
      "speed",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "eligible",
      },
    ],
    [
      "Optimization target",
      "quality",
      "speed",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "quality",
        writeScope: "read_only",
        preference: "eligible",
      },
    ],
    [
      "Write scope (instruction guidance)",
      "read_only",
      "bounded_changes",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "eligible",
      },
    ],
    [
      "Write scope (instruction guidance)",
      "bounded_changes",
      "read_only",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "bounded_changes",
        preference: "eligible",
      },
    ],
    [
      "Write scope (instruction guidance)",
      "complex_changes",
      "read_only",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "complex_changes",
        preference: "eligible",
      },
    ],
    [
      "Model preference",
      "preferred",
      "fallback",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "preferred",
      },
    ],
    [
      "Model preference",
      "eligible",
      "preferred",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "eligible",
      },
    ],
    [
      "Model preference",
      "fallback",
      "preferred",
      {
        taskStrengths: ["repository_exploration"],
        optimization: "balanced",
        writeScope: "read_only",
        preference: "fallback",
      },
    ],
  ])(
    "saves %s=%s without changing questionnaire siblings",
    async (label, value, alternate, expectedQuestionnaire) => {
      const user = userEvent.setup();
      await renderWorkspace();
      const control = within(flashRegion()).getByLabelText(label);
      const startedAtRequestedValue =
        (control instanceof HTMLSelectElement && control.value === value) ||
        (!(control instanceof HTMLSelectElement) &&
          control.textContent?.includes(value));
      if (startedAtRequestedValue) {
        await chooseOption(user, control, alternate);
      }
      await chooseOption(user, control, value);
      if (startedAtRequestedValue) {
        await chooseOption(
          user,
          screen.getByLabelText("Third-party sub-agent selection policy"),
          "Official first",
        );
      }
      await saveV2(user);
      await waitFor(() =>
        expect(
          latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
            "repository-scout"
          ].questionnaire,
        ).toEqual(expectedQuestionnaire),
      );
    },
  );

  it.each([
    ["delegated", { policy: "delegated" }],
    ["model_default", { policy: "model_default" }],
    ["disabled", { policy: "disabled" }],
  ] as const)(
    "persists reasoning policy %s outside the questionnaire",
    async (policy, expected) => {
      const user = userEvent.setup();
      await renderWorkspace();
      await chooseOption(
        user,
        within(flashRegion()).getByLabelText("Reasoning policy"),
        policy,
      );
      await saveV2(user);
      await waitFor(() =>
        expect(
          latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
            "repository-scout"
          ].reasoning,
        ).toEqual(expected),
      );
    },
  );

  it.each([
    ["Role name", "audit-scout", "roleName", "audit-scout"],
    [
      "Role description",
      "Audit repositories and preserve evidence.",
      "description",
      "Audit repositories and preserve evidence.",
    ],
    [
      "Developer instructions",
      "Inspect deeply and never write source files.",
      "developerInstructions",
      "Inspect deeply and never write source files.",
    ],
    [
      "Nickname candidates",
      "Navigator, Reviewer",
      "nicknameCandidates",
      ["Navigator", "Reviewer"],
    ],
  ])(
    "edits %s and persists only its override while preserving the others",
    async (label, typedValue, overrideKey, persistedValue) => {
      const user = userEvent.setup();
      await renderWorkspace();
      const input = within(await openAdvancedFields(user)).getByLabelText(
        label,
      );
      await user.clear(input);
      await user.type(input, typedValue);
      await saveV2(user);
      await waitFor(() =>
        expect(
          latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
            "repository-scout"
          ].overrides,
        ).toEqual({
          roleName:
            overrideKey === "roleName" ? persistedValue : "repository-scout",
          ...(overrideKey === "description"
            ? { description: persistedValue }
            : {}),
          developerInstructions:
            overrideKey === "developerInstructions"
              ? persistedValue
              : "Do not modify source files.",
          ...(overrideKey === "nicknameCandidates"
            ? { nicknameCandidates: persistedValue }
            : {}),
        }),
      );
    },
  );

  it("offers only Max/High for new choices while preserving a saved legacy effort", async () => {
    const user = userEvent.setup();
    const firstMount = await renderWorkspace();
    const flash = within(flashRegion());
    expect(
      flash.getByRole("button", { name: "Advanced fields" }),
    ).toHaveAttribute("aria-expanded", "false");
    const effort = flash.getByLabelText("Model reasoning effort");
    expect(effort).toHaveValue("medium");
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["medium", "high", "max"]);
    expect(
      within(effort).getByRole("option", {
        name: "medium (saved; read-only; not offered for new selections)",
      }),
    ).toBeDisabled();
    await chooseOption(user, effort, "high");
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].reasoning,
      ).toEqual({ policy: "fixed", effort: "high" }),
    );
    firstMount.unmount();
    await mountWorkspaceFromPersistedPlan();
    expect(
      within(flashRegion()).getByLabelText("Model reasoning effort"),
    ).toHaveValue("high");
  });

  it("defaults a newly Fixed Sub-Agent to requested High while retaining saved explicit Max", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentReasoningEffort =
      "high";
    const profiles =
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles;
    profiles["repository-scout"].reasoning = { policy: "delegated" };
    profiles["offline-writer"].reasoning = { policy: "fixed", effort: "max" };
    const user = userEvent.setup();
    const firstMount = await mountWorkspaceFromPersistedPlan();
    const flash = within(flashRegion());
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toHaveValue("high");
    expect(
      flash.getByText(
        "The plan applies high to this model. The profile policy is preserved.",
      ),
    ).toBeVisible();
    expect(flash.queryByText(/Delegated effort may inherit/)).toBeNull();
    expect(
      flash.getByText("When the plan uses profile settings"),
    ).toBeVisible();
    await chooseOption(user, flash.getByLabelText("Reasoning policy"), "fixed");
    expect(flash.getByLabelText("Model reasoning effort")).toHaveValue("high");
    await saveV2(user);
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning,
    ).toEqual({ policy: "fixed", effort: "high" });
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "offline-writer"
      ].reasoning,
    ).toEqual({ policy: "fixed", effort: "max" });
    expect(
      screen.getByRole("button", { name: "Use Max where supported" }),
    ).toBeInTheDocument();

    await user.selectOptions(
      flash.getByLabelText("Model reasoning effort"),
      "max",
    );
    await saveV2(user);
    firstMount.unmount();
    await mountWorkspaceFromPersistedPlan();
    expect(
      within(flashRegion()).getByLabelText("Model reasoning effort"),
    ).toHaveValue("max");
    expect(
      within(flashRegion()).getByText(
        "The plan applies high to this model. The profile policy is preserved.",
      ),
    ).toBeVisible();
    expect(
      screen.getByRole("combobox", { name: "All Sub-Agent reasoning effort" }),
    ).toHaveValue("high");
  });

  it.each([
    [["low", "high", "max"], "high"],
    [["minimal", "low", "medium", "max"], "max"],
    [["minimal", "max"], "max"],
    [["high", "xhigh"], "high"],
    [["max", "xhigh"], "max"],
  ] as const)(
    "prefers High, then Max without inventing legacy efforts (%s)",
    async (selectable, expected) => {
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning = { policy: "delegated" };
      ipcState.reasoningCapabilities = {
        "deepseek-v4-flash": {
          ...deepseekReasoningCapability,
          codexSelectableEfforts: [...selectable],
          providerDefaultEffort: "max",
        },
      };
      const user = userEvent.setup();
      await mountWorkspaceFromPersistedPlan();
      const flash = within(flashRegion());
      await chooseOption(
        user,
        flash.getByLabelText("Reasoning policy"),
        "fixed",
      );
      expect(flash.getByLabelText("Model reasoning effort")).toHaveValue(
        expected,
      );
      await saveV2(user);
      await waitFor(() =>
        expect(
          latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
            "repository-scout"
          ].reasoning,
        ).toEqual({ policy: "fixed", effort: expected }),
      );
    },
  );

  it("does not invent a fixed effort when the model supports neither Max nor High", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "repository-scout"
    ].reasoning = { policy: "delegated" };
    ipcState.reasoningCapabilities = {
      "deepseek-v4-flash": {
        ...deepseekReasoningCapability,
        codexSelectableEfforts: ["minimal", "low", "medium", "xhigh"],
        providerDefaultEffort: "medium",
      },
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const flash = within(await openProfile(user, "deepseek-v4-flash"));
    const policy = flash.getByLabelText("Reasoning policy");
    expect(policy).toHaveValue("delegated");
    expect(flash.queryByText(/The plan applies high/)).toBeNull();
    expect(flash.queryByText("When the plan uses profile settings")).toBeNull();
    expect(flash.getByText(/Delegated effort may inherit/)).toBeVisible();
    expect(
      within(policy).queryByRole("option", { name: "Fixed effort" }),
    ).not.toBeInTheDocument();
    expect(flash.getByLabelText("Model reasoning effort")).toBeDisabled();
    expect(
      flash.getByText(
        "New Sub-Agent selections offer only Max or High. High is preferred when supported; Max remains available when explicitly selected. If neither is supported, no fixed effort is invented. Saved legacy choices are kept read-only.",
      ),
    ).toBeInTheDocument();
  });

  it("warns that delegated effort can inherit expensive parent settings without changing the saved policy", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentReasoningEffort =
      "profile";
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "repository-scout"
    ].reasoning = { policy: "delegated" };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const flash = within(await openProfile(user, "deepseek-v4-flash"));
    expect(
      flash.getByText(
        "Delegated effort may inherit the parent’s max or Ultra setting and increase usage. Choose Fixed effort to control this sub-agent’s cost.",
      ),
    ).toBeVisible();
    expect(flash.getByLabelText("Reasoning policy")).toHaveValue("delegated");
    expect(
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning,
    ).toEqual({ policy: "delegated" });
  });

  it("keeps an existing fixed effort visible when capability data no longer offers it", async () => {
    ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
      "repository-scout"
    ].reasoning = { policy: "fixed", effort: "ultra" };
    ipcState.reasoningCapabilities = {
      "deepseek-v4-flash": {
        ...deepseekReasoningCapability,
        codexSelectableEfforts: ["low", "high"],
      },
    };
    const user = userEvent.setup();
    await mountWorkspaceFromPersistedPlan();
    const flash = within(await openProfile(user, "deepseek-v4-flash"));
    expect(flash.getByLabelText("Reasoning policy")).toHaveValue("fixed");
    const effort = flash.getByLabelText("Model reasoning effort");
    expect(effort).toHaveValue("ultra");
    expect(
      within(effort).getByRole("option", {
        name: "ultra (saved; read-only; not offered for new selections)",
      }),
    ).toBeDisabled();
    expect(
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning,
    ).toEqual({ policy: "fixed", effort: "ultra" });
  });

  it("edits model reasoning effort and preserves all other overrides", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openAdvancedFields(user);
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Model reasoning effort"),
      "high",
    );
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].overrides,
      ).toEqual({
        roleName: "repository-scout",
        developerInstructions: "Do not modify source files.",
      }),
    );
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning,
    ).toEqual({ policy: "fixed", effort: "high" });
  });

  it("persists max and exposes it in the generated role preview", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openAdvancedFields(user);
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Model reasoning effort"),
      "max",
    );
    const flash = within(flashRegion());
    await user.click(
      flash.getByRole("button", { name: "Generated result and TOML" }),
    );
    expect(
      await flash.findByText(/model_reasoning_effort = "max"/),
    ).toBeInTheDocument();
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].reasoning,
      ).toEqual({ policy: "fixed", effort: "max" }),
    );
  });

  it("uses the backend selectable efforts even for a Sublyx capability source", async () => {
    ipcState.reasoningCapabilities = {
      "deepseek-v4-flash": {
        ...deepseekReasoningCapability,
        source: "sublyx",
        codexSelectableEfforts: ["high", "max"],
      },
    };
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = within(await openAdvancedFields(user));

    expect(
      flash.getByText("Capability source:sublyx (confirmed)"),
    ).toBeInTheDocument();
    const effort = flash.getByLabelText("Model reasoning effort");
    expect(effort).toHaveValue("medium");
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["medium", "high", "max"]);
    expect(
      within(effort).getByRole("option", {
        name: "medium (saved; read-only; not offered for new selections)",
      }),
    ).toBeDisabled();
    expect(
      within(effort)
        .getAllByRole("option")
        .filter((option) => !(option as HTMLOptionElement).disabled)
        .map((option) => option.getAttribute("value")),
    ).toEqual(["high", "max"]);
  });

  it.each([
    ["xhigh", "xhigh"],
    [undefined, "Undeclared"],
  ] as const)(
    "displays only the resolved Ultra provider target %s",
    async (providerTarget, label) => {
      ipcState.reasoningCapabilities = {
        "deepseek-v4-flash": {
          ...deepseekReasoningCapability,
          source: "sublyx",
          codexUltraOrchestrationEnabled: true,
          effortMap: {
            max: "max",
            ...(providerTarget ? { ultra: providerTarget } : {}),
          },
        },
      };
      const user = userEvent.setup();
      await renderWorkspace();
      const flash = within(await openAdvancedFields(user));

      expect(
        flash.getByText(
          new RegExp(`The third-party provider receives ${label}\\.`),
        ),
      ).toBeInTheDocument();
    },
  );

  it("uses backend capability evidence to restrict DeepSeek fixed effort choices", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = within(await openAdvancedFields(user));

    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "get_codex_subagent_reasoning_capabilities",
        expect.objectContaining({ settingsConfig: expect.any(Object) }),
      ),
    );
    expect(
      flash.getByText("Capability source:builtin (confirmed)"),
    ).toBeInTheDocument();
    expect(
      flash.getByText("Provider-native efforts:low / high / max"),
    ).toBeInTheDocument();
    expect(
      flash.getByText(
        "Codex-selectable efforts:none / low / medium / high / xhigh / max",
      ),
    ).toBeInTheDocument();
    expect(
      flash.getByText(
        "Mapping:low→low, medium→high, high→high, xhigh→high, max→max",
      ),
    ).toBeInTheDocument();

    const effort = flash.getByLabelText("Model reasoning effort");
    expect(
      within(effort)
        .getAllByRole("option")
        .map((option) => option.getAttribute("value")),
    ).toEqual(["medium", "high", "max"]);
  });

  it("passes the latest Provider-derived catalog to every V2 diagnostic", async () => {
    seedPersistedPlan(true);
    ipcState.providers["third-party"].settingsConfig.modelCatalog.models[0] = {
      model: "deepseek-v4-flash",
      contextWindow: 524288,
      inputModalities: ["text", "image"],
      reasoning: {
        schemaVersion: 2,
        supportStatus: "confirmed_supported",
        controlKind: "graded",
        supportedEfforts: ["low", "high", "max"],
        defaultEffort: "max",
      },
      codexUltra: { enabled: true, providerEffort: "max" },
    };

    await mountWorkspaceFromPersistedPlan();

    await waitFor(() => {
      const diagnosticCalls = vi
        .mocked(invoke)
        .mock.calls.filter(([command]) =>
          [
            "get_codex_subagent_reasoning_capabilities",
            "get_codex_subagent_profile_statuses",
            "preview_codex_subagent_profile",
          ].includes(command as string),
        );
      expect(diagnosticCalls.length).toBeGreaterThan(0);
      for (const [, args] of diagnosticCalls) {
        expect((args as any).settingsConfig.modelCatalog.models[0]).toEqual(
          expect.objectContaining({
            model: "deepseek-v4-flash",
            contextWindow: 524288,
            inputModalities: ["text", "image"],
            codexUltra: { enabled: true, providerEffort: "max" },
          }),
        );
      }
    });
  });

  it("makes delegated, model-default, fixed and disabled semantics explicit", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const flash = within(await openProfile(user, "deepseek-v4-flash"));
    const policy = flash.getByLabelText("Reasoning policy");

    await chooseOption(
      user,
      policy,
      "Allow the parent agent / spawn to specify",
    );
    expect(
      await flash.findByText(
        "Determined by the parent agent, spawn parameters, or Codex defaults",
      ),
    ).toBeInTheDocument();

    await chooseOption(user, policy, "Use model default (fixed)");
    expect(
      await flash.findByText("Fixed to the model’s current default high"),
    ).toBeInTheDocument();

    await chooseOption(user, policy, "Disable reasoning");
    expect(
      await flash.findByText(
        "Reasoning disabled; the upstream uses the provider’s confirmed disabled semantics",
      ),
    ).toBeInTheDocument();
  });

  it("removes description alone after all five overrides were established", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    const region = within(await openAdvancedFields(user));
    for (const [label, value] of [
      ["Role name", "audit-role"],
      ["Role description", "Manual description to restore"],
      ["Developer instructions", "Audit without modifying source files."],
      ["Nickname candidates", "Audit, Reviewer"],
    ]) {
      const input = region.getByLabelText(label);
      // This setup establishes complete values; restoration, not per-key
      // editing, is under test. Paste still exercises the normal input path.
      await user.clear(input);
      await user.paste(value);
    }
    await chooseOption(
      user,
      region.getByLabelText("Model reasoning effort"),
      "high",
    );
    await user.click(
      region.getByRole("button", {
        name: "Restore automatic role description",
      }),
    );
    await saveV2(user);
    await waitFor(() =>
      expect(
        latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
          "repository-scout"
        ].overrides,
      ).toEqual({
        roleName: "audit-role",
        developerInstructions: "Audit without modifying source files.",
        nicknameCandidates: ["Audit", "Reviewer"],
      }),
    );
    expect(
      latestSavedPlan()?.settingsConfig.codexRouting.subagentV2.profiles[
        "repository-scout"
      ].reasoning,
    ).toEqual({ policy: "fixed", effort: "high" });
  });

  it("reloads policy, questionnaire, and override from get_providers after save/remount", async () => {
    const user = userEvent.setup();
    const firstMount = await renderWorkspace();
    await chooseOption(
      user,
      await screen.findByLabelText("Third-party sub-agent selection policy"),
      "Third-party first",
    );
    await chooseOption(
      user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "quality",
    );
    await openAdvancedFields(user);
    const description =
      within(flashRegion()).getByLabelText("Role description");
    await user.clear(description);
    await user.type(description, "Persisted manual description");
    await saveV2(user);
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("update_codex_subagent_v2", {
        providerId: "router",
        subagentV2: expect.objectContaining({
          selectionPolicy: "third_party_first",
          profiles: expect.objectContaining({
            "repository-scout": expect.objectContaining({
              questionnaire: expect.objectContaining({
                optimization: "quality",
              }),
              overrides: expect.objectContaining({
                description: "Persisted manual description",
              }),
            }),
          }),
        }),
      }),
    );
    expect(v2PersistenceCalls()).toHaveLength(1);
    expect(updateProviderCalls()).toHaveLength(0);
    firstMount.unmount();

    await mountWorkspaceFromPersistedPlan();
    await openAdvancedFields(user);
    expectControlValue(
      await screen.findByLabelText("Third-party sub-agent selection policy"),
      "third_party_first",
      "Third-party first",
    );
    expectControlValue(
      within(flashRegion()).getByLabelText("Optimization target"),
      "quality",
    );
    expect(
      within(flashRegion()).getByLabelText("Role description"),
    ).toHaveValue("Persisted manual description");
    expect(
      vi
        .mocked(invoke)
        .mock.calls.filter(([command]) => command === "get_providers"),
    ).toHaveLength(2);
  });

  it("shares the workspace-saved V2 source with the remounted workspace", async () => {
    const workspace = await renderPersistedWorkspace();
    await openAdvancedFields(workspace.user);
    await chooseOption(
      workspace.user,
      await screen.findByLabelText("Third-party sub-agent selection policy"),
      "Official first",
    );
    await chooseOption(
      workspace.user,
      within(flashRegion()).getByLabelText("Model preference"),
      "preferred",
    );
    await chooseOption(
      workspace.user,
      within(flashRegion()).getByLabelText("Optimization target"),
      "Quality",
    );
    const roleName = within(flashRegion()).getByLabelText("Role name");
    await workspace.user.clear(roleName);
    // Persistence/remount is under test, not one render per typed character.
    await workspace.user.paste("workspace-scout");
    await saveV2(workspace.user);
    await waitFor(() => expect(v2PersistenceCalls()).toHaveLength(1));
    workspace.unmount();

    await mountWorkspaceFromPersistedPlan();
    await openAdvancedFields(workspace.user);
    expectControlValue(
      await screen.findByLabelText("Third-party sub-agent selection policy"),
      "official_first",
      "Official first",
    );
    expectControlValue(
      within(flashRegion()).getByLabelText("Model preference"),
      "preferred",
    );
    expectControlValue(
      within(flashRegion()).getByLabelText("Optimization target"),
      "quality",
    );
    expect(within(flashRegion()).getByLabelText("Role name")).toHaveValue(
      "workspace-scout",
    );
  });

  it("keeps a pending projection warning visible after the workspace persisted callback refreshes provider props", async () => {
    const warning = "数据库已保存，Codex live 投影待重试。";
    ipcState.nextProjection = {
      status: "pending_retry",
      warning: {
        code: "codex_live_projection_pending_retry",
        message: warning,
      },
    };
    const workspace = await renderPersistedWorkspace();
    await openAdvancedFields(workspace.user);
    const description =
      within(flashRegion()).getByLabelText("Role description");
    await workspace.user.clear(description);
    await workspace.user.type(description, "warning lifecycle refresh draft");

    await saveV2(workspace.user);
    await waitFor(() => expect(v2PersistenceCalls()).toHaveLength(1));
    await new Promise((resolve) => setTimeout(resolve, 25));

    expect(screen.getByText(warning)).toBeInTheDocument();
    expect(
      screen.getByText(
        "Database saved; Codex Agent file projection is pending an automatic retry",
      ),
    ).toBeInTheDocument();
    expect(
      within(flashRegion()).getByLabelText("Role description"),
    ).toHaveValue("warning lifecycle refresh draft");
  });

  it("initializes V2 with one backend-owned focused mutation", async () => {
    const user = userEvent.setup();
    await renderWorkspace(false);
    await user.click(
      await screen.findByRole("button", {
        name: "Initialize V2 sub-agent capabilities",
      }),
    );
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("initialize_codex_subagent_v2", {
        providerId: "router",
      }),
    );
    expect(
      await screen.findByText(
        "V2 sub-agent capability configuration initialized;Database and Codex Agent file were written and read back successfully; restart Codex/app-server and create a new session to apply",
      ),
    ).toBeVisible();
    expect(v2PersistenceCalls()).toHaveLength(0);
    expect(
      ipcState.providers.router.settingsConfig.codexRouting.subagentV2,
    ).toEqual({
      schemaVersion: 2,
      selectionPolicy: "balanced",
      profiles: {
        "qwen-draft": {
          model: "QWEN-ＤＲＡＦＴ",
          enabled: false,
          questionnaire: {
            taskStrengths: ["repository_exploration"],
            optimization: "balanced",
            writeScope: "read_only",
            preference: "eligible",
          },
          reasoning: { policy: "delegated" },
        },
      },
    });
  });
});

describe("Codex Sub-Agent V2 preview visible output", () => {
  it("distinguishes requested and effective role names", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openGeneratedOutput(user);
    const output = within(flashBackendRegion());
    expect(await output.findByText("Requested role name")).toBeInTheDocument();
    expect(output.getByText("repository-scout")).toBeInTheDocument();
    expect(output.getByText("Effective role name")).toBeInTheDocument();
    expect(output.getByText("repository-scout-2")).toBeInTheDocument();
  });

  it.each([
    ["description", previewFixture.description],
    ["developer instructions", previewFixture.developerInstructions],
    ["first nickname candidate", "Scout"],
    ["second nickname candidate", "Reader"],
    ["fixed model provider", "codex_model_router_v2"],
    ["model reasoning effort", "medium"],
    ["context window", "128000"],
    ["warning", "Role name was collision-resolved."],
  ])("renders backend-returned %s", async (_field, value) => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openGeneratedOutput(user);
    expect(
      (await within(flashBackendRegion()).findAllByText(value)).length,
    ).toBeGreaterThan(0);
  });

  it("renders backend-returned backend TOML", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openGeneratedOutput(user);
    expect(
      await within(flashBackendRegion()).findByText(
        previewFixture.tomlPreview,
        {
          normalizer: getDefaultNormalizer({
            trim: false,
            collapseWhitespace: false,
          }),
        },
      ),
    ).toBeInTheDocument();
  });

  it("requests preview with exact settingsConfig, model, and profile", async () => {
    const { selectedPlan } = await renderWorkspace();
    const projectedModelCatalog = {
      ...provider().settingsConfig.modelCatalog,
      displayNameStyle: "provider-model",
      models: provider().settingsConfig.modelCatalog.models.map(
        (model: { model: string; contextWindow: number }) => ({
          ...model,
          upstreamModel: model.model,
          displayName: model.model,
          providerName: "DeepSeek",
          // Diagnostic-only route provenance; source catalogs remain unchanged.
          targetProviderId: provider().id,
          apiFormat: "openai_chat",
          apiFormatSource: "default",
        }),
      ),
      spawnAgentModels: ["deepseek-v4-flash", "deepseek-v4-pro"],
    };
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith("preview_codex_subagent_profile", {
        settingsConfig: {
          ...selectedPlan.settingsConfig,
          modelCatalog: projectedModelCatalog,
        },
        model: "deepseek-v4-flash",
        profile: {
          model: "deepseek-v4-flash",
          enabled: true,
          questionnaire: {
            taskStrengths: ["repository_exploration"],
            optimization: "balanced",
            writeScope: "read_only",
            preference: "eligible",
          },
          reasoning: { policy: "fixed", effort: "medium" },
          overrides: {
            roleName: "repository-scout",
            developerInstructions: "Do not modify source files.",
          },
        },
      }),
    );
    expect(
      ipcState.providers[provider().id].settingsConfig.modelCatalog.models,
    ).toEqual([
      { model: "deepseek-v4-flash", contextWindow: 128000 },
      { model: "deepseek-v4-pro", contextWindow: 128000 },
    ]);
    expect(selectedPlan.settingsConfig).not.toHaveProperty("modelCatalog");
  });
});

describe("Codex Sub-Agent V2 authoritative status visible output", () => {
  it.each([
    ["provider kind", "Provider type:third_party", "flash"],
    ["routable flag", "Routable:Yes", "flash"],
    ["enabled flag", "Enabled:Yes", "flash"],
    ["role-name source", "Role name source:override", "flash"],
    ["description source", "Role description source:automatic", "flash"],
    [
      "developer-instructions source",
      "Developer instructions source:override",
      "flash",
    ],
    [
      "nickname-candidates source",
      "Nickname candidates source:automatic",
      "flash",
    ],
    [
      "model-reasoning source",
      "Model reasoning effort source:override",
      "flash",
    ],
    [
      "absolute role path",
      "C:\\Codex\\agents\\repository-scout-2.toml",
      "flash",
    ],
    ["model", "Model:deepseek-v4-flash", "flash"],
    ["model provider", "Model provider:codex_model_router_v2", "flash"],
    ["reasoning effort", "Reasoning effort:medium", "flash"],
    ["generation source", "Generation source:configured_profiles", "global"],
    ["generated status", "Generation status:generated", "flash"],
    ["second profile status", "offline-writer: unroutable", "pro"],
    ["second profile controlled reason", "Why not generated:unroutable", "pro"],
  ])("renders authoritative %s", async (_field, value, scope) => {
    const user = userEvent.setup();
    await renderWorkspace();
    if (scope === "flash") await openGeneratedOutput(user);
    if (scope === "pro") {
      await openGeneratedOutput(user, "deepseek-v4-pro");
    }
    const output =
      scope === "flash"
        ? within(flashBackendRegion())
        : scope === "pro"
          ? within(proBackendRegion())
          : screen;
    expect(await output.findByText(value)).toBeInTheDocument();
  });

  it("renders authoritative requested and effective roles separately", async () => {
    const user = userEvent.setup();
    await renderWorkspace();
    await openGeneratedOutput(user);
    const output = within(flashBackendRegion());
    expect(await output.findByText("Requested role name")).toBeInTheDocument();
    expect(output.getByText("repository-scout")).toBeInTheDocument();
    expect(output.getByText("Effective role name")).toBeInTheDocument();
    expect(output.getByText("repository-scout-2")).toBeInTheDocument();
  });

  it("requests authoritative statuses with the exact settingsConfig-only payload", async () => {
    const { selectedPlan } = await renderWorkspace();
    const projectedModelCatalog = {
      ...provider().settingsConfig.modelCatalog,
      displayNameStyle: "provider-model",
      models: provider().settingsConfig.modelCatalog.models.map(
        (model: { model: string; contextWindow: number }) => ({
          ...model,
          upstreamModel: model.model,
          displayName: model.model,
          providerName: "DeepSeek",
          // Diagnostic-only route provenance; source catalogs remain unchanged.
          targetProviderId: provider().id,
          apiFormat: "openai_chat",
          apiFormatSource: "default",
        }),
      ),
      spawnAgentModels: ["deepseek-v4-flash", "deepseek-v4-pro"],
    };
    await waitFor(() =>
      expect(invoke).toHaveBeenCalledWith(
        "get_codex_subagent_profile_statuses",
        {
          settingsConfig: {
            ...selectedPlan.settingsConfig,
            modelCatalog: projectedModelCatalog,
          },
        },
      ),
    );
    expect(
      ipcState.providers[provider().id].settingsConfig.modelCatalog.models,
    ).toEqual([
      { model: "deepseek-v4-flash", contextWindow: 128000 },
      { model: "deepseek-v4-pro", contextWindow: 128000 },
    ]);
    expect(selectedPlan.settingsConfig).not.toHaveProperty("modelCatalog");
  });
});
