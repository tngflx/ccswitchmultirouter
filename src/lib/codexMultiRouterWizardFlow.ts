export type WizardPageKey =
  | "welcome"
  | "inventory"
  | "first-provider"
  | "readiness"
  | "sources"
  | "credential-routing"
  | "catalog"
  | "protocol"
  | "models"
  | "model-order"
  | "reasoning"
  | "subagents-tools"
  | "routing-review"
  | "save-enable"
  | "acceptance";

export type WizardAcceptanceStatus = "waiting" | "passed" | "failed";

export interface WizardFlowContext {
  providerCount: number;
  selectedSourceCount: number;
  allSelectedSourcesReady: boolean;
  hasCredentialRouting: boolean;
  catalogPrepared: boolean;
  protocolProbeComplete: boolean;
  hasVisibleModels: boolean;
  planSaved: boolean;
  planEnabled: boolean;
  acceptanceStatus: WizardAcceptanceStatus;
}

const BEFORE_SOURCE_PAGES: WizardPageKey[] = ["welcome", "inventory"];
const AFTER_SOURCE_PAGES: WizardPageKey[] = [
  "readiness",
  "sources",
  "credential-routing",
  "catalog",
  "protocol",
  "models",
  "model-order",
  "reasoning",
  "subagents-tools",
  "routing-review",
  "save-enable",
  "acceptance",
];

export function buildWizardPageSequence(
  context: WizardFlowContext,
): WizardPageKey[] {
  const pages =
    context.providerCount === 0
      ? [
          ...BEFORE_SOURCE_PAGES,
          "first-provider" as const,
          ...AFTER_SOURCE_PAGES,
        ]
      : [...BEFORE_SOURCE_PAGES, ...AFTER_SOURCE_PAGES];
  return pages.filter(
    (page) => page !== "credential-routing" || context.hasCredentialRouting,
  );
}

export function canEnterWizardPage(
  page: WizardPageKey,
  context: WizardFlowContext,
): boolean {
  switch (page) {
    case "welcome":
    case "inventory":
      return true;
    case "first-provider":
      return context.providerCount === 0;
    case "readiness":
    case "sources":
      return context.providerCount > 0;
    case "credential-routing":
      return context.hasCredentialRouting && context.selectedSourceCount > 0;
    case "catalog":
      return context.selectedSourceCount > 0 && context.allSelectedSourcesReady;
    case "protocol":
      return context.selectedSourceCount > 0 && context.catalogPrepared;
    case "models":
      // The model-selection page must remain editable when the user has
      // deselected every model. Its recovery controls ("Follow all models
      // automatically" and the individual checkboxes) live on this page.
      return (
        context.selectedSourceCount > 0 &&
        context.allSelectedSourcesReady &&
        context.protocolProbeComplete &&
        context.catalogPrepared
      );
    case "model-order":
    case "reasoning":
    case "subagents-tools":
      return context.protocolProbeComplete && context.hasVisibleModels;
    case "routing-review":
    case "save-enable":
      return (
        context.protocolProbeComplete &&
        context.hasVisibleModels &&
        context.selectedSourceCount > 0
      );
    case "acceptance":
      return context.planSaved && context.planEnabled;
    default:
      return false;
  }
}

export function requiredWizardPrerequisite(
  page: WizardPageKey,
  context: WizardFlowContext,
): WizardPageKey | null {
  if (canEnterWizardPage(page, context)) return null;

  switch (page) {
    case "readiness":
    case "sources":
      return "first-provider";
    case "credential-routing":
    case "catalog":
      return "sources";
    case "protocol":
      return context.selectedSourceCount > 0 ? "catalog" : "sources";
    case "models":
      if (context.selectedSourceCount === 0) return "sources";
      if (!context.allSelectedSourcesReady) return "sources";
      if (!context.catalogPrepared) return "catalog";
      if (!context.protocolProbeComplete) return "protocol";
      return null;
    case "model-order":
    case "reasoning":
    case "subagents-tools":
    case "routing-review":
    case "save-enable":
      if (context.selectedSourceCount === 0) return "sources";
      if (!context.allSelectedSourcesReady) return "sources";
      if (!context.catalogPrepared || !context.hasVisibleModels)
        return "catalog";
      return "protocol";
    case "acceptance":
      return "save-enable";
    case "first-provider":
      return "readiness";
    case "welcome":
    case "inventory":
    default:
      return null;
  }
}
