import {
  fetchCodexOauthModels,
  fetchCodexOfficialFallbackModels,
  type FetchedModel,
} from "@/lib/api/model-fetch";

type CodexOfficialModelDiscovery =
  | { source: "oauth"; models: FetchedModel[] }
  | { source: "public"; models: FetchedModel[]; onlineError: unknown }
  | { source: "unavailable"; onlineError: unknown; fallbackError: unknown };

export async function discoverCodexOfficialModels(
  accountId: string | null | undefined,
  isCurrent: () => boolean,
): Promise<CodexOfficialModelDiscovery | null> {
  try {
    const models = await fetchCodexOauthModels(accountId);
    if (models.length === 0) {
      throw new Error(
        "The ChatGPT OAuth model endpoint returned an empty list (codex_oauth_empty_models)",
      );
    }
    return { source: "oauth", models };
  } catch (onlineError) {
    if (!isCurrent()) return null;
    try {
      const models = await fetchCodexOfficialFallbackModels();
      return { source: "public", models, onlineError };
    } catch (fallbackError) {
      return { source: "unavailable", onlineError, fallbackError };
    }
  }
}
