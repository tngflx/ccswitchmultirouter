import i18n from "@/i18n";
import { normalizeCodexChatReasoningForSave } from "@/lib/codexChatReasoning";
import { buildLocalProxyRequestOverrides } from "@/lib/requestOverrides";
import { normalizeCodexPublicModelKey } from "@/lib/protocol-lab/codex-overrides";
import type {
  CodexApiFormat,
  CodexCatalogModel,
  CodexChatReasoning,
  CodexHistoryReplay,
  CodexProtocolMode,
  CodexProtocolOverride,
  CodexReasoningProjection,
  CodexToolSchemaDialect,
  PromptCacheRoutingMode,
  Provider,
  ProviderCategory,
  ProviderMeta,
} from "@/types";

export interface CodexManualProtocolSettings {
  protocolMode: CodexProtocolMode;
  protocolOverrides?: Record<string, CodexProtocolOverride>;
  apiFormat: CodexApiFormat;
  reasoningProjection: CodexReasoningProjection;
  toolSchemaDialect: CodexToolSchemaDialect;
  historyReplay: CodexHistoryReplay;
}

export type CodexProtocolSettingState = Omit<
  CodexManualProtocolSettings,
  "apiFormat"
>;

export function isDeepSeekResponsesEndpoint(
  apiFormat: CodexApiFormat,
  baseUrl?: string,
): boolean {
  if (apiFormat !== "openai_responses" || !baseUrl) return false;
  try {
    const url = new URL(baseUrl);
    return (
      (url.protocol === "https:" || url.protocol === "http:") &&
      url.hostname === "api.deepseek.com"
    );
  } catch {
    return false;
  }
}

export function readCodexProtocolSettings(
  meta: ProviderMeta | undefined,
  apiFormat: CodexApiFormat,
): CodexProtocolSettingState {
  const reasoningProjection = ["raw_reasoning_text", "none"].includes(
    meta?.codexReasoningProjection ?? "",
  )
    ? (meta?.codexReasoningProjection as CodexReasoningProjection)
    : "none";
  const toolSchemaDialect = ["openai", "moonshot_mfjs"].includes(
    meta?.codexToolSchemaDialect ?? "",
  )
    ? (meta?.codexToolSchemaDialect as CodexToolSchemaDialect)
    : "openai";
  const responsesHistory = [
    "native_only",
    "responses_reasoning_text_content",
    "responses_reasoning_summary_only",
    "omit",
  ].includes(meta?.codexHistoryReplay ?? "")
    ? (meta?.codexHistoryReplay as CodexHistoryReplay)
    : "native_only";

  return {
    protocolMode: meta?.codexProtocolMode === "manual" ? "manual" : "auto",
    reasoningProjection,
    toolSchemaDialect,
    historyReplay:
      apiFormat === "openai_chat" ? "chat_reasoning_content" : responsesHistory,
  };
}

export function buildCodexProtocolMeta(
  current: ProviderMeta | undefined,
  settings: CodexManualProtocolSettings,
  baseUrl?: string,
): ProviderMeta {
  const {
    codexProtocolMode: _mode,
    codexProtocolOverrides: _overrides,
    codexReasoningProjection: _projection,
    codexToolSchemaDialect: _schema,
    codexHistoryReplay: _history,
    reasoningContentMode: _legacyHistory,
    ...base
  } = current ?? {};
  const protocolOverrides = Object.fromEntries(
    Object.entries(settings.protocolOverrides ?? {}).flatMap(
      ([model, transport]) => {
        const key = normalizeCodexPublicModelKey(model);
        return key ? [[key, transport] as const] : [];
      },
    ),
  );
  const baseWithOverrides =
    Object.keys(protocolOverrides).length > 0
      ? { ...base, codexProtocolOverrides: protocolOverrides }
      : base;

  if (
    settings.protocolMode === "auto" ||
    !matchesProbeTransport(settings.apiFormat)
  ) {
    return baseWithOverrides;
  }

  return {
    ...baseWithOverrides,
    codexProtocolMode: "manual",
    codexToolSchemaDialect: settings.toolSchemaDialect,
    codexHistoryReplay:
      settings.apiFormat === "openai_chat"
        ? "chat_reasoning_content"
        : isDeepSeekResponsesEndpoint(settings.apiFormat, baseUrl)
          ? "responses_reasoning_text_content"
          : settings.historyReplay,
    ...(settings.apiFormat === "openai_chat"
      ? {
          codexReasoningProjection:
            settings.reasoningProjection === "raw_reasoning_text"
              ? "raw_reasoning_text"
              : "none",
        }
      : {}),
  };
}

export interface CodexProtocolProbeProviderDraftInput extends CodexManualProtocolSettings {
  providerId?: string;
  providerName: string;
  baseUrl: string;
  apiKey: string;
  isFullUrl: boolean;
  defaultModel: string;
  models: CodexCatalogModel[];
  websiteUrl?: string;
  category?: ProviderCategory;
  customUserAgent: string;
  localProxyHeadersOverride: string;
  localProxyBodyOverride: string;
  takeoverEnabled: boolean;
  codexChatReasoning: CodexChatReasoning;
  promptCacheRouting: PromptCacheRoutingMode;
}

export function buildCodexProtocolProbeProviderDraft(
  input: CodexProtocolProbeProviderDraftInput,
): Provider {
  if (!matchesProbeTransport(input.apiFormat)) {
    throw new Error(
      i18n.t("codexProviderUi.probeUnsupported", {
        defaultValue:
          "Deep probing only supports Responses and Chat Completions upstreams",
      }),
    );
  }
  const overrides = buildLocalProxyRequestOverrides(
    input.localProxyHeadersOverride,
    input.localProxyBodyOverride,
  );
  if (overrides.error) {
    throw new Error(
      i18n.t("codexProviderUi.overridesInvalid", {
        defaultValue: "Invalid local proxy request overrides: {{error}}",
        error: overrides.error,
      }),
    );
  }

  const apiFormat = input.apiFormat;
  const meta = buildCodexProtocolMeta(
    {
      apiFormat,
      ...(input.isFullUrl ? { isFullUrl: true } : {}),
      ...(input.customUserAgent.trim()
        ? { customUserAgent: input.customUserAgent.trim() }
        : {}),
      ...(overrides.overrides
        ? { localProxyRequestOverrides: overrides.overrides }
        : {}),
      ...(apiFormat === "openai_chat" && input.takeoverEnabled
        ? {
            codexChatReasoning: normalizeCodexChatReasoningForSave(
              input.codexChatReasoning,
              {
                providerName: input.providerName,
                baseUrl: input.baseUrl,
                models: input.models,
              },
            ),
          }
        : {}),
      ...(apiFormat === "openai_chat" && input.promptCacheRouting !== "auto"
        ? { promptCacheRouting: input.promptCacheRouting }
        : {}),
    },
    input,
    input.baseUrl,
  );

  return {
    id: input.providerId ?? "codex-draft",
    name: input.providerName.trim() || "Codex provider",
    settingsConfig: {
      auth: { OPENAI_API_KEY: input.apiKey },
      config: [
        `model = ${JSON.stringify(input.defaultModel)}`,
        'model_provider = "ccswitch_probe"',
        "[model_providers.ccswitch_probe]",
        `base_url = ${JSON.stringify(input.baseUrl.trim())}`,
        `wire_api = ${JSON.stringify(apiFormat === "openai_chat" ? "chat" : "responses")}`,
      ].join("\n"),
      apiFormat,
      modelCatalog: { models: input.models },
    },
    ...(input.websiteUrl ? { websiteUrl: input.websiteUrl } : {}),
    ...(input.category ? { category: input.category } : {}),
    meta,
    inFailoverQueue: false,
  };
}

function matchesProbeTransport(
  apiFormat: CodexApiFormat,
): apiFormat is "openai_chat" | "openai_responses" {
  return apiFormat === "openai_chat" || apiFormat === "openai_responses";
}
