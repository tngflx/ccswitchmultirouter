// Both automatic recovery and an explicit owner Continue address an exact
// thread through its owned local app-server client. Neither edits a composer
// or applies picker defaults. Owner preparation is not network authorization.
const codexContinuationIntents = Object.freeze({
  AutoRecovery: "AutoRecovery",
  UsageLimitResume: "UsageLimitResume",
  InterruptedResume: "InterruptedResume",
  OwnerContinue: "OwnerContinue",
});
const codexContinuationHeadChanged =
  "The latest Codex turn does not match the recovery candidate";
const codexContinuationExactTurnActive =
  "The exact interrupted Codex turn is still active";
const codexContinuationReadFailure = (error) => {
  const message = String(error?.message || error);
  // Native recovery only acts on these reasons from the exact-turn checks.
  return message === codexContinuationHeadChanged ||
    message === codexContinuationExactTurnActive
    ? "The Codex thread could not be confirmed"
    : message;
};
// One accessor-safe field reader for every renderer runtime fragment.
// `strictMessage` preserves the stricter owner-remote contract without a
// second implementation; an accessor descriptor is never invoked.
const codexContinuationOwnData = (value, key, strictMessage = null) => {
  if (!value || (typeof value !== "object" && typeof value !== "function"))
    return undefined;
  const descriptor = Object.getOwnPropertyDescriptor(value, key);
  if (!descriptor) return undefined;
  if (!Object.hasOwn(descriptor, "value")) {
    if (strictMessage) throw new Error(strictMessage);
    return undefined;
  }
  return descriptor.value;
};
const codexUsageLimitThreadOwnership = (thread) => {
  let unreadable = false;
  const read = (object, key) => {
    if (!object || typeof object !== "object") return undefined;
    const field = Object.getOwnPropertyDescriptor(object, key);
    if (!field) return undefined;
    if (Object.hasOwn(field, "value")) return field.value;
    unreadable = true;
  };
  const source = read(thread, "source");
  const classifications = [
    read(thread, "threadSource"),
    read(thread, "thread_source"),
  ];
  const exclusionFlags = [
    "archived",
    "ephemeral",
    "isSubagent",
    "isSubAgent",
    "is_subagent",
  ].map((key) => read(thread, key));
  const isWorkerSource = (value) => {
    if (typeof value !== "string") return false;
    const normalized = value
      .replaceAll("_", "")
      .replaceAll("-", "")
      .toLowerCase();
    return (
      normalized === "worker" ||
      normalized === "subagent" ||
      normalized === "subagentreview" ||
      normalized === "subagentcompact" ||
      normalized === "subagentmemoryconsolidation" ||
      normalized === "subagentother" ||
      normalized.startsWith("subagentthreadspawn")
    );
  };
  // Fork lineage is separate from sub-agent and attachment ownership.
  if (
    exclusionFlags.includes(true) ||
    isWorkerSource(source) ||
    isWorkerSource(read(source, "type")) ||
    isWorkerSource(read(source, "kind")) ||
    [
      "parentThreadId",
      "parent_thread_id",
      "attachedToThreadId",
      "attached_to_thread_id",
      "agentRole",
      "agent_role",
      "agentNickname",
      "agent_nickname",
    ].some((key) => read(thread, key) != null) ||
    ["subAgent", "subagent", "sub_agent", "threadSpawn", "thread_spawn"].some(
      (key) => read(source, key) != null,
    ) ||
    classifications.some(
      (kind) => typeof kind === "string" && kind.length > 0 && kind !== "user",
    )
  )
    return "excluded";
  if (
    unreadable ||
    (source != null && !["", "appServer", "cli", "vscode"].includes(source)) ||
    exclusionFlags.some((flag) => flag != null && typeof flag !== "boolean") ||
    classifications.some(
      (kind) => kind != null && kind !== "" && kind !== "user",
    )
  )
    return "unknown";
  // This classifier runs on exact reads from a verified local client. An
  // omitted classification is normal for ordinary main chats, unlike an
  // explicit unknown, attached, or worker source.
  return "main";
};
const codexContinuationPageCursor = (response, allowMissingCursor = false) => {
  if (!response || typeof response !== "object") return undefined;
  const cursor = Object.getOwnPropertyDescriptor(response, "nextCursor");
  if (!cursor) return allowMissingCursor ? null : undefined;
  if (!Object.hasOwn(cursor, "value")) return undefined;
  const value = cursor.value;
  if (value === null) return null;
  return typeof value === "string" && value.length > 0 && value.length <= 4096
    ? value
    : undefined;
};
const continuationStorageKey = "ccswitch-codex-continuations-v1";
const continuationActionStorageKey = "ccswitch-codex-user-turn-actions-v1";
// The Rust terminal classifier owns this embedded policy. The renderer runs
// without a Rust callback while validating an exact failed thread.
const continuationTerminalErrorPolicy = __CCSWITCH_TERMINAL_ERROR_POLICY__;
if (
  continuationTerminalErrorPolicy.schemaVersion !== 1 ||
  !continuationTerminalErrorPolicy.categories.length ||
  !continuationTerminalErrorPolicy.cancelledCode ||
  !continuationTerminalErrorPolicy.nonRetryable?.categoryCode ||
  !continuationTerminalErrorPolicy.nonRetryable?.retryablePaths?.length
)
  throw new Error("Invalid embedded terminal-error policy");
const continuationTerminalErrorSeparators = new Set(
  continuationTerminalErrorPolicy.ignoredSeparators,
);
const normalizeContinuationTerminalError = (value) =>
  [...value]
    .filter((char) => !continuationTerminalErrorSeparators.has(char))
    .join("")
    .replace(/[A-Z]/g, (char) => char.toLowerCase());
const continuationTerminalErrorCategories =
  continuationTerminalErrorPolicy.categories.map((category) => {
    const markers = category.markers.map(normalizeContinuationTerminalError);
    const serializedMarkers = (
      category.serializedMarkers || category.markers
    ).map(normalizeContinuationTerminalError);
    if (
      !category.code ||
      !markers.length ||
      !serializedMarkers.length ||
      [...markers, ...serializedMarkers].some((marker) => !marker)
    )
      throw new Error("Invalid embedded terminal-error category");
    return { code: category.code, markers, serializedMarkers };
  });
const continuationTerminalErrorAtPath = (payload, pointer) => {
  if (!pointer) return payload;
  return pointer
    .slice(1)
    .split("/")
    .reduce(
      (value, part) => value?.[part.replace(/~1/g, "/").replace(/~0/g, "~")],
      payload,
    );
};
const continuationTemporaryUsageLimitPolicy =
  continuationTerminalErrorPolicy.temporaryUsageLimit;
if (
  !continuationTemporaryUsageLimitPolicy ||
  !continuationTerminalErrorCategories.some(
    (category) =>
      category.code === continuationTemporaryUsageLimitPolicy.categoryCode,
  ) ||
  !continuationTemporaryUsageLimitPolicy.retryErrorPaths?.length
)
  throw new Error("Invalid embedded temporary usage-limit policy");
const continuationTemporaryUsageLimitMarkers = {};
for (const key of [
  "usageMarkers",
  "retryMarkers",
  "retryDenialMarkers",
  "hardLimitMarkers",
  "periodLimitBlockingMarkers",
]) {
  const markers = continuationTemporaryUsageLimitPolicy[key]?.map(
    normalizeContinuationTerminalError,
  );
  if (!markers?.length || markers.some((marker) => !marker))
    throw new Error("Invalid embedded temporary usage-limit markers");
  continuationTemporaryUsageLimitMarkers[key] = markers;
}
const continuationPeriodUsageLimitMarkers = Object.values(
  continuationTemporaryUsageLimitPolicy.periodLimitMarkers,
).flatMap((markers) => markers.map(normalizeContinuationTerminalError));
const isCodexPeriodLimitBillingNotice = (error) => {
  const message = codexContinuationOwnData(error, "message");
  if (
    codexContinuationOwnData(error, "type") !==
      continuationTemporaryUsageLimitPolicy.periodLimitBillingType ||
    typeof message !== "string" ||
    message.length > 256
  )
    return false;
  const statement = normalizeContinuationTerminalError(message);
  const limit = statement.replace(/(?:reached|exceeded|exhausted)$/, "");
  return (
    limit !== statement &&
    limit.endsWith("limit") &&
    continuationPeriodUsageLimitMarkers.some(
      (marker) => marker === statement || marker === limit,
    )
  );
};
const continuationCodexPlanCreditSuggestion =
  normalizeContinuationTerminalError("to purchase more credits");
const codexContinuationTerminalErrorClassification = (
  eventName,
  payload,
  {
    ignoreCodexPlanCreditSuggestion = false,
    allowPeriodLimit = false,
    transportError = null,
    inspectQuotaSignal = false,
    hasBillingNotice = false,
  } = {},
) => {
  if (continuationTerminalErrorPolicy.cancelledEvents.includes(eventName))
    return {
      terminalCode: continuationTerminalErrorPolicy.cancelledCode,
      temporaryUsageLimit: false,
      periodUsageLimit: false,
    };
  // Keep the provider response and Codex's transport error separate so
  // their canonical fields can both veto a continuation.
  const sources = transportError
    ? [payload, { error: transportError }]
    : [payload];
  const readFields = (paths) =>
    sources.flatMap((source) =>
      paths.map((pointer) => continuationTerminalErrorAtPath(source, pointer)),
    );
  const summary = readFields(continuationTerminalErrorPolicy.summaryPaths)
    .filter((value) => typeof value === "string")
    .map(normalizeContinuationTerminalError);
  const serialized = readFields(continuationTerminalErrorPolicy.serializedPaths)
    .filter((value) => value !== undefined)
    .map((value) => normalizeContinuationTerminalError(JSON.stringify(value)));
  const errorDetails = [...summary, ...serialized];
  const periodLimitDetails = hasBillingNotice
    ? sources.flatMap((source) => {
        const billingNoticePaths =
          continuationTemporaryUsageLimitPolicy.retryErrorPaths.filter((path) =>
            isCodexPeriodLimitBillingNotice(
              continuationTerminalErrorAtPath(source, path),
            ),
          );
        return [
          ...continuationTerminalErrorPolicy.summaryPaths
            .filter(
              (path) =>
                !path.endsWith("/type") ||
                !billingNoticePaths.includes(path.slice(0, -5)),
            )
            .map((path) => continuationTerminalErrorAtPath(source, path))
            .filter((value) => typeof value === "string"),
          ...continuationTerminalErrorPolicy.serializedPaths.flatMap((path) => {
            const value = continuationTerminalErrorAtPath(source, path);
            if (value === undefined) return [];
            if (!billingNoticePaths.includes(path))
              return [JSON.stringify(value)];
            return Object.entries(value)
              .filter(([key]) => key !== "type")
              .map(([key, entry]) => `${key}:${JSON.stringify(entry)}`);
          }),
        ].map(normalizeContinuationTerminalError);
      })
    : errorDetails;
  const matchesMarker = (values, markers) =>
    values.some((value) => markers.some((marker) => value.includes(marker)));
  // A retry hint about an overload must not make a separate quota error
  // eligible for automatic continuation.
  const hasUsageLimitRetryWindow = () =>
    readFields(continuationTemporaryUsageLimitPolicy.retryErrorPaths).some(
      (error) => {
        const message = typeof error === "string" ? error : error?.message;
        if (typeof message !== "string") return false;
        const normalizedMessage = normalizeContinuationTerminalError(message);
        return (
          matchesMarker(
            [normalizedMessage],
            continuationTemporaryUsageLimitMarkers.retryMarkers,
          ) &&
          matchesMarker(
            [
              normalizedMessage,
              ...[error?.code, error?.type]
                .filter((value) => typeof value === "string")
                .map(normalizeContinuationTerminalError),
            ],
            continuationTemporaryUsageLimitMarkers.usageMarkers,
          )
        );
      },
    );
  // Read the shared known error paths only. Request/debug metadata and string
  // "false" are not an explicit provider decision about this failed turn.
  const explicitRetryDenial =
    readFields(
      continuationTerminalErrorPolicy.nonRetryable.retryablePaths,
    ).includes(false) ||
    matchesMarker(
      summary,
      continuationTemporaryUsageLimitMarkers.retryDenialMarkers,
    );
  const retryDenied =
    explicitRetryDenial ||
    matchesMarker(
      errorDetails,
      continuationTemporaryUsageLimitMarkers.retryDenialMarkers,
    );
  const periodUsageLimit =
    allowPeriodLimit &&
    !retryDenied &&
    matchesMarker(summary, continuationPeriodUsageLimitMarkers) &&
    !matchesMarker(
      periodLimitDetails,
      continuationTemporaryUsageLimitMarkers.periodLimitBlockingMarkers,
    );
  const temporaryUsageLimit =
    !retryDenied &&
    hasUsageLimitRetryWindow() &&
    !matchesMarker(
      ignoreCodexPlanCreditSuggestion
        ? errorDetails.map((value) =>
            value.replace(continuationCodexPlanCreditSuggestion, ""),
          )
        : errorDetails,
      continuationTemporaryUsageLimitMarkers.hardLimitMarkers,
    );
  const terminalCode =
    continuationTerminalErrorCategories.find(
      (category) =>
        !(
          (temporaryUsageLimit || periodUsageLimit) &&
          category.code === continuationTemporaryUsageLimitPolicy.categoryCode
        ) &&
        (matchesMarker(summary, category.markers) ||
          matchesMarker(serialized, category.serializedMarkers)),
    )?.code ||
    (explicitRetryDenial
      ? continuationTerminalErrorPolicy.nonRetryable.categoryCode
      : null);
  const quotaSignal =
    inspectQuotaSignal &&
    continuationTerminalErrorCategories.some(
      (category) =>
        category.code === continuationTemporaryUsageLimitPolicy.categoryCode &&
        (matchesMarker(summary, category.markers) ||
          matchesMarker(serialized, category.serializedMarkers)),
    );
  const usageLimitBlocked =
    retryDenied ||
    matchesMarker(
      errorDetails,
      continuationTemporaryUsageLimitMarkers.hardLimitMarkers,
    ) ||
    matchesMarker(
      errorDetails,
      continuationTemporaryUsageLimitMarkers.periodLimitBlockingMarkers,
    );
  return {
    terminalCode,
    temporaryUsageLimit,
    periodUsageLimit,
    usageLimitBlocked,
    quotaSignal,
  };
};
const codexContinuationTerminalErrorCode = (eventName, payload) =>
  codexContinuationTerminalErrorClassification(eventName, payload).terminalCode;
const codexPlanLimitWithCreditSuggestion =
  /^You['’]ve hit your usage limit\. (?:Upgrade to Pro \(https:\/\/chatgpt\.com\/explore\/pro\), visit |Visit )https:\/\/chatgpt\.com\/settings\/usage to purchase more credits or try again (?:later|at [^.\r\n]+)\.$/;
const codexUsageLimitTypedError = (error) => {
  const fields = ["code", "type"]
    .map((field) => codexContinuationOwnData(error, field))
    .filter((value) => value !== undefined);
  return (
    fields.length > 0 &&
    fields.every((value) =>
      continuationTemporaryUsageLimitPolicy.deferredErrorCodes.includes(value),
    )
  );
};
const codexUsageLimitExactCodeError = (error) =>
  ["code", "type"].some((field) =>
    continuationTemporaryUsageLimitPolicy.standaloneDeferredErrorCodes.includes(
      codexContinuationOwnData(error, field),
    ),
  );
// Codex may preserve the provider's error body only inside its HTTP error
// message. Remove the exact status and URL envelope before classifying it.
const codexRetryLimitTransportPattern =
  /^exceeded retry limit, last status: (?:403 Forbidden|429 Too Many Requests)(?:\. Try again at (\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) UTC\.)?$/i;
const isCodexRetryLimitTransportError = (message) => {
  if (typeof message !== "string") return false;
  const match = codexRetryLimitTransportPattern.exec(message.trim());
  if (!match) return false;
  if (!match[1]) return true;
  const timestamp = `${match[1].replace(" ", "T")}Z`;
  const parsed = Date.parse(timestamp);
  return (
    Number.isFinite(parsed) &&
    new Date(parsed).toISOString() === timestamp.replace("Z", ".000Z")
  );
};
const readCodexUsageLimitHttpError = (message, wrappedHttpError) => {
  if (typeof message !== "string") return null;
  if (isCodexRetryLimitTransportError(message))
    return {
      error: {
        message: `usage limit reached; ${message.trim()}`,
      },
    };
  return /^unexpected status (?:403 Forbidden|429 Too Many Requests):/i.test(
    message,
  )
    ? wrappedHttpError
    : null;
};
const readCodexContinuationHttpErrorBody = (body) => {
  const text = body
    .replace(/, url: https?:\/\/[^\s,]+(?:, request id: [^\s,]+)?\s*$/, "")
    .trim();
  if (!text.startsWith("{")) return { error: { message: text } };
  try {
    const payload = JSON.parse(text);
    const error = codexContinuationOwnData(payload, "error");
    return typeof error === "string"
      ? { ...payload, error: { message: error } }
      : payload;
  } catch {
    return null;
  }
};
const readCodexContinuationWrappedHttpError = (message) => {
  if (typeof message !== "string") return null;
  const prefix = /^unexpected status [1-5]\d{2} [^:\r\n]{1,64}:\s*/i.exec(
    message,
  );
  return prefix
    ? readCodexContinuationHttpErrorBody(message.slice(prefix[0].length))
    : null;
};
// A replacement could race a provider operation whose outcome is unknown.
// Check canonical error fields before quota/transport evidence can mask an
// explicit cancellation or an unconfirmed result in a mixed failure.
const codexContinuationHasUnsafeRecoveryCode = (error, wrappedHttpError) => {
  const hasCode = (value) => {
    const direct = codexContinuationOwnData(value, "error");
    const response = codexContinuationOwnData(value, "response");
    const nested = codexContinuationOwnData(response, "error");
    return [value, direct, response, nested].some((node) =>
      ["code", "type", "status", "codexErrorInfo"].some((key) => {
        const field = codexContinuationOwnData(node, key);
        if (typeof field !== "string") return false;
        const normalized = normalizeContinuationTerminalError(field.trim());
        return (
          normalized === continuationTerminalErrorPolicy.cancelledCode ||
          continuationTerminalErrorPolicy.cancelledEvents.includes(field) ||
          /^(?:err(?:cancel(?:led|ed)|aborted)|(?:cancel(?:led|ed|lation)|abort)error|operationcancel(?:led|ed)exception)$/.test(
            normalized,
          ) ||
          /^(?:ccswitchresponse(?:pending|resultunknown)|responsepending|(?:user|turn|response|request|operation)?(?:cancel(?:led|ed|lation)?|abort(?:ed)?)|(?:user|turn)(?:stop(?:ped)?|interrupt(?:ed)?)|cancel(?:led|ed)by(?:the)?user)$/.test(
            normalized,
          )
        );
      }),
    );
  };
  if (hasCode(error)) return true;
  if (wrappedHttpError !== undefined) return hasCode(wrappedHttpError);
  const message = codexContinuationOwnData(error, "message");
  if (typeof message !== "string") return false;
  const unknownPrefix = /^unexpected status 424 Failed Dependency:\s*/i.exec(
    message,
  );
  return unknownPrefix
    ? hasCode(
        readCodexContinuationHttpErrorBody(
          message.slice(unknownPrefix[0].length),
        ),
      )
    : false;
};
const classifyCodexContinuationUsageLimitError = (
  error,
  { hasProxyObservation, wrappedHttpError },
) => {
  const info = codexContinuationOwnData(error, "codexErrorInfo");
  const message = codexContinuationOwnData(error, "message");
  const wrapped = readCodexUsageLimitHttpError(message, wrappedHttpError);
  const retryLimitTransport = isCodexRetryLimitTransportError(message);
  const errors = [
    error,
    ...(wrapped ? [wrapped, wrapped.error, wrapped.response?.error] : []),
  ];
  const hasTypedLimit = errors.some(codexUsageLimitTypedError);
  const hasNativeLimit = info === "usageLimitExceeded";
  const hasBillingNotice = errors.some(isCodexPeriodLimitBillingNotice);
  // Terminal stream errors can lose the provider code and HTTP status. An
  // exact proxy observation can corroborate a plain limit-exhaustion message.
  // Bare context, tool, or recursion limits do not establish quota exhaustion.
  const plainLimit =
    (info === "other" || info === undefined) &&
    typeof message === "string" &&
    /^(?:(?:the upstream provider's|the|your) )?(\w+) (usage )?limit (?:was |has been )?(?:exceeded|reached)[.!]?$/i.exec(
      message.trim(),
    );
  const plainLimitMessage =
    plainLimit &&
    (plainLimit[2] ||
      plainLimit[1].toLowerCase() === "rate" ||
      continuationTemporaryUsageLimitMarkers.hardLimitMarkers.includes(
        plainLimit[1].toLowerCase(),
      ));
  const hasProxyEvidence =
    hasProxyObservation &&
    (wrapped ||
      plainLimitMessage ||
      [
        codexContinuationOwnData(error, "httpStatusCode"),
        ...[
          "httpConnectionFailed",
          "responseStreamConnectionFailed",
          "responseStreamDisconnected",
          "responseTooManyFailedAttempts",
        ].map((variant) =>
          codexContinuationOwnData(
            codexContinuationOwnData(info, variant),
            "httpStatusCode",
          ),
        ),
      ].some((status) => status === 403 || status === 429));
  const allowPeriodLimit = !!(
    hasTypedLimit ||
    hasNativeLimit ||
    hasProxyEvidence ||
    hasBillingNotice ||
    errors.some(codexUsageLimitExactCodeError)
  );
  // Only the official Codex plan-reset message may exempt a purchase
  // suggestion from the ordinary hard-limit checks.
  const ignoreCodexPlanCreditSuggestion =
    info === "usageLimitExceeded" &&
    typeof message === "string" &&
    codexPlanLimitWithCreditSuggestion.test(message);
  const transportError =
    wrapped && allowPeriodLimit
      ? {
          code: codexContinuationOwnData(error, "code"),
          type: codexContinuationOwnData(error, "type"),
          additionalDetails: codexContinuationOwnData(
            error,
            "additionalDetails",
          ),
          codexErrorInfo: info,
          retryable: codexContinuationOwnData(error, "retryable"),
          providerDetails: wrapped.additionalDetails,
        }
      : null;
  const {
    terminalCode,
    temporaryUsageLimit,
    periodUsageLimit,
    usageLimitBlocked,
    quotaSignal,
  } = codexContinuationTerminalErrorClassification(
    "",
    transportError ? wrapped : { error },
    {
      ignoreCodexPlanCreditSuggestion,
      allowPeriodLimit,
      transportError,
      inspectQuotaSignal: true,
      hasBillingNotice,
    },
  );
  // A native `usageLimitExceeded` is Codex's own authoritative classification.
  // Like a typed provider code it does not need a reset hint to be deferred.
  const exactTypedLimit =
    (hasTypedLimit ||
      hasNativeLimit ||
      errors.some(codexUsageLimitExactCodeError)) &&
    (terminalCode === null ||
      terminalCode === continuationTemporaryUsageLimitPolicy.categoryCode) &&
    !usageLimitBlocked;
  const recoverable =
    (!terminalCode &&
      (periodUsageLimit ||
        (!wrapped && temporaryUsageLimit) ||
        (hasProxyEvidence && retryLimitTransport && temporaryUsageLimit))) ||
    exactTypedLimit;
  // Ambiguous limits must not be upgraded to generic failures merely because
  // the transport stripped the provider type or an explicit retry denial.
  const quota =
    recoverable ||
    hasTypedLimit ||
    hasNativeLimit ||
    plainLimitMessage ||
    retryLimitTransport ||
    quotaSignal;
  return { recoverable, quota, terminalCode };
};
// One canonical persisted action document. Explicit installation upgrades legacy
// records before owner references can exist; reads and action writes never try
// to repair an unknown/old document after that boundary. Every canonical write
// gets a new document revision, so an honest stale read/modify/write cannot
// restore the revision captured by an owner view (even for another thread).
const codexContinuationUserActionMethods = Object.freeze([
  "turn/start",
  "turn/interrupt",
  "thread/rollback",
  "thread/revert",
  "thread/archive",
]);
const createCodexUserActionId = () => {
  try {
    if (
      typeof crypto === "undefined" ||
      typeof crypto.getRandomValues !== "function"
    )
      return null;
    const bytes = new Uint8Array(16);
    crypto.getRandomValues(bytes);
    return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join(
      "",
    );
  } catch {
    // Never substitute Math.random, timestamps, or a copied revision.
    return null;
  }
};
const codexContinuationActionIdIsValid = (value) =>
  typeof value === "string" && /^[a-f0-9]{32}$/.test(value);
const codexContinuationActionThreadIdIsValid = (value) =>
  typeof value === "string" &&
  value.length > 0 &&
  value.length <= 256 &&
  value === value.trim() &&
  !/[\u0000-\u0020\u007f]/.test(value);
// Only bounded model identities may cross the proxy-ticket bridge.
const codexContinuationProxyRequestModel = (value) =>
  codexContinuationActionThreadIdIsValid(value) &&
  /^~?[A-Za-z0-9][A-Za-z0-9._/:@+-]*$/.test(value) &&
  !value.includes("://") &&
  !/^~?(?:sk|rk|pk)[-_]/i.test(value) &&
  value.toLowerCase() !== "unknown"
    ? value
    : null;
const codexContinuationActionOwnFields = (value) => {
  if (!value || typeof value !== "object" || Array.isArray(value))
    throw new Error("Codex action evidence has an invalid object");
  const prototype = Object.getPrototypeOf(value);
  if (prototype !== Object.prototype && prototype !== null)
    throw new Error("Codex action evidence has an invalid object");
  const fields = Object.create(null);
  for (const key of Reflect.ownKeys(value)) {
    if (typeof key !== "string")
      throw new Error("Codex action evidence has an invalid field");
    const descriptor = Object.getOwnPropertyDescriptor(value, key);
    if (!descriptor || !Object.hasOwn(descriptor, "value"))
      throw new Error("Codex action evidence has an unreadable field");
    fields[key] = descriptor.value;
  }
  return fields;
};
const codexContinuationActionRecord = (value, allowUnidentified = false) => {
  const fields = codexContinuationActionOwnFields(value);
  const keys = Object.keys(fields);
  if (
    keys.some((key) => !["method", "atMs", "actionId"].includes(key)) ||
    !Object.hasOwn(fields, "method") ||
    !Object.hasOwn(fields, "atMs") ||
    !codexContinuationUserActionMethods.includes(fields.method) ||
    !Number.isSafeInteger(fields.atMs) ||
    fields.atMs <= 0 ||
    (!codexContinuationActionIdIsValid(fields.actionId) &&
      !(
        allowUnidentified &&
        (fields.actionId === undefined || fields.actionId === null)
      ))
  )
    throw new Error("Codex action evidence has an invalid record");
  return Object.freeze({
    method: fields.method,
    atMs: fields.atMs,
    actionId: codexContinuationActionIdIsValid(fields.actionId)
      ? fields.actionId
      : null,
  });
};
const codexContinuationActionRecords = (value, allowUnidentified = false) => {
  const fields = codexContinuationActionOwnFields(value);
  const records = Object.create(null);
  for (const key of Object.keys(fields)) {
    if (!codexContinuationActionThreadIdIsValid(key))
      throw new Error("Codex action evidence has an invalid thread");
    records[key] = codexContinuationActionRecord(
      fields[key],
      allowUnidentified,
    );
  }
  return Object.freeze(records);
};
// Every read checks the serialized storage value. Reuse only the last fully
// validated v2 document when its contents match exactly.
let codexContinuationActionDocumentCache = null;
const parseCodexContinuationActionDocument = (raw, legacyMode = "deny") => {
  if (raw !== null && typeof raw !== "string")
    throw new Error("Codex action evidence has invalid serialized data");
  if (raw === null && legacyMode === "deny")
    throw new Error("Codex action evidence is unavailable");
  if (codexContinuationActionDocumentCache?.raw === raw)
    return codexContinuationActionDocumentCache.document;
  const parsed = raw === null ? {} : JSON.parse(raw);
  const fields = codexContinuationActionOwnFields(parsed);
  const keys = Object.keys(fields);
  const isEnvelope = ["schemaVersion", "revision", "actions"].some((key) =>
    Object.hasOwn(fields, key),
  );
  if (isEnvelope) {
    if (
      keys.length !== 3 ||
      !["schemaVersion", "revision", "actions"].every((key) =>
        Object.hasOwn(fields, key),
      ) ||
      fields.schemaVersion !== 2 ||
      !codexContinuationActionIdIsValid(fields.revision)
    )
      throw new Error("Codex action evidence has an unsupported document");
    const document = Object.freeze({
      schemaVersion: 2,
      revision: fields.revision,
      actions: codexContinuationActionRecords(fields.actions),
    });
    codexContinuationActionDocumentCache = { raw, document };
    return document;
  }
  if (legacyMode === "deny")
    throw new Error(
      "Codex action evidence needs an explicit installation upgrade",
    );
  const actions = codexContinuationActionRecords(parsed, true);
  // A null nonce was never valid persisted owner evidence. Only automatic
  // timestamp compatibility may inspect it; installation does not bless it.
  if (legacyMode === "migrate") {
    for (const key of keys) {
      const record = codexContinuationActionOwnFields(fields[key]);
      if (
        Object.hasOwn(record, "actionId") &&
        !codexContinuationActionIdIsValid(record.actionId)
      )
        throw new Error("Codex legacy action evidence has an invalid identity");
    }
  }
  return Object.freeze({ schemaVersion: 1, revision: null, actions });
};
// Monotonic proof for this installed runtime, separate from owner readiness.
// Once valid v2 was read or a canonical write confirmed, AUTO must not treat a
// later legacy clobber as missing history. Never-v2 legacy/no-Crypto runtimes
// retain their original timestamp compatibility until they observe valid v2.
let codexContinuationActionV2Established = false;
const readCodexContinuationActionDocument = (legacyMode = "deny") => {
  const document = parseCodexContinuationActionDocument(
    localStorage.getItem(continuationActionStorageKey),
    legacyMode,
  );
  if (document.schemaVersion === 2) codexContinuationActionV2Established = true;
  return document;
};
const readCodexContinuationLocalActionProjection = (requirePresent = false) => {
  const descriptor = Object.getOwnPropertyDescriptor(
    state,
    "codexUserTurnActions",
  );
  if (!descriptor) {
    if (requirePresent)
      throw new Error("Codex local action projection is unavailable");
    return Object.freeze(Object.create(null));
  }
  if (!Object.hasOwn(descriptor, "value"))
    throw new Error("Codex local action projection is unreadable");
  return descriptor.value;
};
const codexContinuationActionProjection = (canonical, observed) => {
  const projection = Object.create(null);
  for (const key of Object.keys(canonical)) projection[key] = canonical[key];
  for (const key of Object.keys(observed)) {
    const observation = observed[key];
    const persisted = canonical[key];
    if (
      persisted &&
      observation.method === persisted.method &&
      observation.atMs === persisted.atMs &&
      (!observation.actionId || observation.actionId === persisted.actionId)
    ) {
      projection[key] = persisted;
      continue;
    }
    // A local stop/start may have failed to persist. Never replace it with an
    // older canonical record; retain that observation for max-time/identity.
    const actionId = observation.actionId || createCodexUserActionId();
    if (!actionId)
      throw new Error("Codex action identity randomness is unavailable");
    projection[key] = Object.freeze({ ...observation, actionId });
  }
  return Object.freeze(projection);
};
const assignCodexContinuationActionProjection = (projection) => {
  const descriptor = Object.getOwnPropertyDescriptor(
    state,
    "codexUserTurnActions",
  );
  if (descriptor && !Object.hasOwn(descriptor, "value"))
    throw new Error("Codex local action projection is unreadable");
  Object.defineProperty(state, "codexUserTurnActions", {
    value: projection,
    writable: true,
    configurable: true,
    enumerable: true,
  });
};
const writeCodexContinuationActionDocument = (
  actions,
  previousRevision = null,
) => {
  // Generate at this write, never while reading/copying a previous document.
  const revision = createCodexUserActionId();
  if (!revision || revision === previousRevision)
    throw new Error("Codex action revision randomness is unavailable");
  const document = Object.freeze({ schemaVersion: 2, revision, actions });
  const serialized = JSON.stringify(document);
  localStorage.setItem(continuationActionStorageKey, serialized);
  // Web Storage writes are atomic, but failure/partial adapter behavior must
  // not turn an unconfirmed installation/write into an owner-capable runtime.
  if (localStorage.getItem(continuationActionStorageKey) !== serialized)
    throw new Error("Codex action evidence write was not confirmed");
  const confirmed = parseCodexContinuationActionDocument(serialized);
  codexContinuationActionV2Established = true;
  return confirmed;
};
// A failed observation write is not proof of no user action. Keep a sticky
// in-memory capability failure across compatibility reinjection, even if a
// projection is replaced. It is not another persisted action ledger, and a
// read/clock change/unrelated successful write must never silently clear it.
let codexContinuationActionPersistenceFailed = false;
const codexContinuationActionPersistenceIsUncertain = () => {
  const descriptor = Object.getOwnPropertyDescriptor(
    state,
    "codexUserTurnActionPersistenceFailed",
  );
  if (
    descriptor &&
    (!Object.hasOwn(descriptor, "value") ||
      typeof descriptor.value !== "boolean")
  )
    throw new Error("Codex action persistence capability is unreadable");
  return codexContinuationActionPersistenceFailed || descriptor?.value === true;
};
const markCodexContinuationActionPersistenceFailed = () => {
  codexContinuationActionPersistenceFailed = true;
  try {
    Object.defineProperty(state, "codexUserTurnActionPersistenceFailed", {
      value: true,
      writable: true,
      configurable: true,
      enumerable: true,
    });
  } catch {}
};
let codexContinuationActionDocumentReady = false;
let codexContinuationActionDocumentInitialized = false;
const codexContinuationActionInstallationGeneration = codexContinuationOwnData(
  state,
  "runtimeGeneration",
);
const initializeCodexContinuationActionDocument = () => {
  if (codexContinuationActionDocumentInitialized)
    return codexContinuationActionDocumentReady;
  codexContinuationActionDocumentInitialized = true;
  try {
    const persistenceUncertain =
      codexContinuationActionPersistenceIsUncertain();
    if (!createCodexUserActionId())
      throw new Error("Codex action identity randomness is unavailable");
    const observed = codexContinuationActionRecords(
      readCodexContinuationLocalActionProjection(),
      true,
    );
    let document = readCodexContinuationActionDocument("migrate");
    if (document.schemaVersion === 1) {
      const actions = Object.create(null);
      for (const key of Object.keys(document.actions)) {
        const record = document.actions[key];
        const observation = observed[key];
        const matchingObservedIdentity =
          observation &&
          observation.method === record.method &&
          observation.atMs === record.atMs
            ? observation.actionId
            : null;
        const actionId =
          record.actionId ||
          matchingObservedIdentity ||
          createCodexUserActionId();
        if (!actionId)
          throw new Error("Codex action identity randomness is unavailable");
        actions[key] = Object.freeze({ ...record, actionId });
      }
      // Validate local observations before touching persisted evidence. A
      // failed/crashed migration exposes no owner reference from this runtime.
      const projection = codexContinuationActionProjection(actions, observed);
      document = writeCodexContinuationActionDocument(Object.freeze(actions));
      assignCodexContinuationActionProjection(projection);
    } else {
      assignCodexContinuationActionProjection(
        codexContinuationActionProjection(document.actions, observed),
      );
    }
    codexContinuationActionDocumentReady = !persistenceUncertain;
  } catch {
    // Do not replace malformed/future data or silently retry a migration on a
    // read/action. Existing valid local observations remain available to auto.
    codexContinuationActionDocumentReady = false;
    if (typeof recordFailure === "function")
      recordFailure(
        new Error("Codex action evidence installation is unavailable"),
      );
  }
  return codexContinuationActionDocumentReady;
};
// Deliberate installation boundary, before owner view/continuation entrypoints
// are installed. Reinjection already invalidates old runtime-generation refs.
initializeCodexContinuationActionDocument();
const codexShutdownHandoffDurationMs = 15000;
const codexShutdownMutationMethods = new Set([
  ...codexContinuationUserActionMethods,
  "turn/steer",
  "thread/start",
  "thread/resume",
  "thread/fork",
]);
const codexShutdownAdmission = (state.codexShutdownAdmission ??= {
  mutationRevision: 0,
  mutationsInFlight: 0,
  lease: null,
  released: new Map(),
});
const codexShutdownHandoffIsActive = () => {
  if (
    codexShutdownAdmission.lease &&
    (codexShutdownAdmission.lease.generation !== state.runtimeGeneration ||
      (!codexShutdownAdmission.lease.finalizing &&
        performance.now() >= codexShutdownAdmission.lease.deadline))
  )
    codexShutdownAdmission.lease = null;
  return codexShutdownAdmission.lease !== null;
};
const reserveCodexShutdownHandoff = (token) => {
  const now = performance.now();
  for (const [released, deadline] of codexShutdownAdmission.released) {
    if (now >= deadline) codexShutdownAdmission.released.delete(released);
  }
  if (
    !codexContinuationActionIdIsValid(token) ||
    !continuationInstallationIsCurrent() ||
    codexShutdownAdmission.mutationsInFlight !== 0 ||
    codexShutdownHandoffIsActive() ||
    codexShutdownAdmission.released.has(token) ||
    codexShutdownAdmission.released.size >= 64
  )
    return false;
  codexShutdownAdmission.lease = {
    token,
    generation: state.runtimeGeneration,
    deadline: now + codexShutdownHandoffDurationMs,
    finalizing: false,
  };
  return true;
};
state.releaseCodexShutdownHandoff = (token) => {
  if (!codexContinuationActionIdIsValid(token)) return false;
  // A canceled CDP evaluation can arrive after its release on another socket.
  // Remember the release through the maximum lifetime of that late lease.
  codexShutdownAdmission.released.set(
    token,
    performance.now() + codexShutdownHandoffDurationMs,
  );
  if (codexShutdownAdmission.lease?.token === token)
    codexShutdownAdmission.lease = null;
  return true;
};
state.confirmCodexShutdownHandoff = (token) => {
  if (
    !codexContinuationActionIdIsValid(token) ||
    !continuationInstallationIsCurrent() ||
    !codexShutdownHandoffIsActive() ||
    codexShutdownAdmission.lease?.token !== token ||
    codexShutdownAdmission.lease?.generation !== state.runtimeGeneration ||
    codexShutdownAdmission.mutationsInFlight !== 0
  )
    return { confirmed: false, handoffToken: token };
  codexShutdownAdmission.lease.finalizing = true;
  return {
    confirmed: true,
    handoffToken: token,
    generation: state.runtimeGeneration,
  };
};
const beginCodexShutdownMutation = (method, params) => {
  const actualMethod =
    method === "send-cli-request-for-host"
      ? codexContinuationOwnData(params, "method")
      : method;
  if (!codexShutdownMutationMethods.has(actualMethod)) return undefined;
  if (codexShutdownHandoffIsActive()) {
    const error = new Error("Windows shutdown is being requested.");
    error.code = "CCSWITCH_SHUTDOWN_IN_PROGRESS";
    throw error;
  }
  codexShutdownAdmission.mutationRevision += 1;
  codexShutdownAdmission.mutationsInFlight += 1;
  let finished = false;
  return () => {
    if (finished) return;
    finished = true;
    codexShutdownAdmission.mutationsInFlight -= 1;
    codexShutdownAdmission.mutationRevision += 1;
  };
};
const rememberCodexUserTurnAction = (method, params) => {
  const wrapped = method === "send-cli-request-for-host";
  const actualMethod = wrapped
    ? codexContinuationOwnData(params, "method")
    : method;
  if (!codexContinuationUserActionMethods.includes(actualMethod)) return;
  const requestParams = wrapped
    ? codexContinuationOwnData(params, "params")
    : params;
  const threadId = codexContinuationOwnData(requestParams, "threadId");
  if (!codexContinuationActionThreadIdIsValid(threadId)) return;
  try {
    const action = Object.freeze({
      method: actualMethod,
      atMs: Date.now(),
      actionId: createCodexUserActionId(),
    });
    const observed = codexContinuationActionRecords(
      readCodexContinuationLocalActionProjection(),
      true,
    );
    const projection = Object.create(null);
    for (const key of Object.keys(observed)) projection[key] = observed[key];
    projection[threadId] = action;
    assignCodexContinuationActionProjection(Object.freeze(projection));
    // New observations remain local even if persistence fails. No write may
    // reinterpret a legacy clobber or an unsupported schema as an empty store.
    if (
      !codexContinuationActionIdIsValid(action.actionId) ||
      !Number.isSafeInteger(action.atMs) ||
      action.atMs <= 0
    )
      throw new Error("Codex action identity is unavailable");
    const current = readCodexContinuationActionDocument();
    const cutoff = Date.now() - 24 * 60 * 60 * 1000;
    const actions = Object.create(null);
    for (const key of Object.keys(current.actions)) {
      if (current.actions[key].atMs >= cutoff)
        actions[key] = current.actions[key];
    }
    actions[threadId] = action;
    writeCodexContinuationActionDocument(
      Object.freeze(actions),
      current.revision,
    );
  } catch {
    markCodexContinuationActionPersistenceFailed();
    codexContinuationActionDocumentReady = false;
    if (typeof recordFailure === "function")
      recordFailure(new Error("Codex action evidence could not be persisted"));
  }
};
const codexContinuationHasNewerUserAction = (threadId, observedAtMs) => {
  if (codexContinuationActionPersistenceIsUncertain())
    throw new Error("Codex user-action persistence is uncertain");
  const document = readCodexContinuationActionDocument(
    codexContinuationActionV2Established ? "deny" : "automatic",
  );
  const observed = codexContinuationActionRecords(
    readCodexContinuationLocalActionProjection(),
    true,
  );
  const latestActionAtMs = Math.max(
    Number(document.actions[threadId]?.atMs || 0),
    Number(observed[threadId]?.atMs || 0),
  );
  // Preserve automatic recovery's original timestamp > cutoff policy.
  return latestActionAtMs > observedAtMs;
};
const readCodexOwnerUserActionEvidence = (threadId) => {
  try {
    if (
      !codexContinuationActionDocumentReady ||
      codexContinuationActionPersistenceIsUncertain() ||
      !codexContinuationActionThreadIdIsValid(threadId) ||
      !Number.isSafeInteger(codexContinuationActionInstallationGeneration) ||
      codexContinuationActionInstallationGeneration <= 0 ||
      codexContinuationOwnData(state, "runtimeGeneration") !==
        codexContinuationActionInstallationGeneration ||
      (typeof installationIsCurrent === "function" && !installationIsCurrent())
    )
      return null;
    const document = readCodexContinuationActionDocument();
    const localFields = codexContinuationActionOwnFields(
      readCodexContinuationLocalActionProjection(true),
    );
    const inspect = (records, preserveIdentity = false) => {
      const descriptor = Object.getOwnPropertyDescriptor(records, threadId);
      if (!descriptor)
        return { record: null, actionId: null, method: null, atMs: null };
      if (!Object.hasOwn(descriptor, "value")) return null;
      const record = codexContinuationActionRecord(descriptor.value);
      return {
        record: preserveIdentity ? descriptor.value : record,
        actionId: record.actionId,
        method: record.method,
        atMs: record.atMs,
      };
    };
    const persistedAction = inspect(document.actions);
    const localAction = inspect(localFields, true);
    if (!persistedAction || !localAction) return null;
    return Object.freeze({
      threadId,
      documentRevision: document.revision,
      runtimeGeneration: codexContinuationActionInstallationGeneration,
      localRecord: localAction.record,
      localActionId: localAction.actionId,
      localMethod: localAction.method,
      localAtMs: localAction.atMs,
      persistedActionId: persistedAction.actionId,
      persistedMethod: persistedAction.method,
      persistedAtMs: persistedAction.atMs,
    });
  } catch {
    return null;
  }
};
const captureCodexOwnerUserActionEvidence = (threadId) => {
  // Capability is proved at installation and secure randomness must still be
  // usable now. Reads never initialize/migrate/repair an action document.
  if (!createCodexUserActionId()) return null;
  return readCodexOwnerUserActionEvidence(threadId);
};
const codexOwnerUserActionEvidenceIsCurrent = (threadId, evidence) => {
  if (!evidence) return false;
  const current = readCodexOwnerUserActionEvidence(threadId);
  return (
    !!current &&
    [
      "threadId",
      "documentRevision",
      "runtimeGeneration",
      "localRecord",
      "localActionId",
      "localMethod",
      "localAtMs",
      "persistedActionId",
      "persistedMethod",
      "persistedAtMs",
    ].every(
      (key) =>
        codexContinuationOwnData(current, key) ===
        codexContinuationOwnData(evidence, key),
    )
  );
};
// Normalize the alternate paused representation used by some Desktop builds.
// Pending-work and exact-turn checks still run after this mapping.
const codexContinuationThreadStatusType = (value) => {
  const raw =
    value && typeof value === "object"
      ? codexContinuationOwnData(value, "type")
      : value;
  return raw === "paused" ? "idle" : raw;
};
const codexContinuationTurnStatus = (value) =>
  value === "paused" ? "interrupted" : value;
const continuationStatus = (value) =>
  String(codexContinuationThreadStatusType(value) || "").toLowerCase();
const classifyCodexContinuationThread = (thread, threadId, expectedModel) => {
  const requestedModel = String(expectedModel || "").trim();
  if (!requestedModel || requestedModel.toLowerCase() === "unknown") {
    return { ready: false, reason: "The interrupted Codex model is required" };
  }
  if (
    String(codexContinuationOwnData(thread, "id") || "").trim() !== threadId
  ) {
    return { ready: false, reason: "Codex returned a different thread" };
  }
  if (
    continuationStatus(codexContinuationOwnData(thread, "status")) === "active"
  ) {
    return {
      ready: false,
      reason: "The interrupted Codex thread is still active",
    };
  }
  const turns = codexContinuationOwnData(thread, "turns");
  const turn =
    Array.isArray(turns) && turns.length
      ? codexContinuationOwnData(turns, String(turns.length - 1))
      : null;
  const turnId = String(codexContinuationOwnData(turn, "id") || "").trim();
  if (!turnId)
    return {
      ready: false,
      reason: "Codex did not identify the interrupted turn",
    };
  const status = continuationStatus(
    codexContinuationTurnStatus(codexContinuationOwnData(turn, "status")),
  );
  if (status !== "failed" && status !== "interrupted") {
    return {
      ready: false,
      reason: `The latest Codex turn is ${status || "not terminal"}`,
    };
  }
  const turnError = codexContinuationOwnData(turn, "error");
  const error = JSON.stringify(turnError || "");
  if (
    /cancel(?:led|ed|lation)?|user.?abort|turn.?abort|user.?interrupt/i.test(
      error,
    )
  ) {
    return { ready: false, reason: "The latest Codex turn was cancelled" };
  }
  if (
    codexContinuationHasUnsafeRecoveryCode(turnError) ||
    codexContinuationTerminalErrorCode("", { error: turnError })
  ) {
    return {
      ready: false,
      reason: "The latest Codex turn needs a user action",
    };
  }
  // App-server reports a user stop as interrupted without an error. Recover
  // interrupted turns only when their error identifies an unexpected failure.
  if (
    status === "interrupted" &&
    !/overload|capacity|rate.?limit|usage.?limit|server.?error|transport|connection|network|socket|fetch.?(?:failed|error)|econn(?:reset|refused)|enotfound|eai.?again|enetunreach|ehostunreach|unexpected|premature|eof|stream|timeout|timed.?out|crash|process.?exit/i.test(
      error,
    ) &&
    !/(?:^|[^\d.])(?:408|425|429|5\d{2})(?!\d|\.\d)/.test(error)
  ) {
    return {
      ready: false,
      reason:
        "The latest Codex turn was interrupted without a recoverable error",
    };
  }
  return classifyCodexContinuationModel(thread, turn, requestedModel, turnId);
};
const classifyCodexContinuationModel = (
  thread,
  turn,
  requestedModel,
  turnId,
) => {
  if (!requestedModel || requestedModel.toLowerCase() === "unknown") {
    return { ready: false, reason: "The interrupted Codex model is required" };
  }
  const threadModel = String(
    codexContinuationOwnData(thread, "model") || "",
  ).trim();
  const turnModel = String(
    codexContinuationOwnData(turn, "model") || "",
  ).trim();
  if (!threadModel && !turnModel) {
    return {
      ready: false,
      reason: "Codex did not identify the interrupted model",
    };
  }
  if (threadModel && turnModel && threadModel !== turnModel) {
    return {
      ready: false,
      reason: "The interrupted Codex thread returned conflicting models",
    };
  }
  const model = threadModel || turnModel;
  if (model !== requestedModel) {
    return {
      ready: false,
      reason: "The interrupted Codex thread changed model",
    };
  }
  return { ready: true, turnId };
};
// Owner intent is a deliberate new user action, not a retryable-error policy.
// Its private view reference binds the exact base turn, model and provider. The
// canonical app-server idle state proves quiescence. A loaded systemError is
// eligible only when its exact latest turn failed/interrupted and no pending
// operation is reported. It remains an error for display, never inferred idle;
// missing, active, unloaded or unfamiliar state cannot authorize submission.
const codexOwnerContinuationPendingState = (thread) => {
  const status = codexContinuationOwnData(thread, "status");
  if (!status || typeof status !== "object") return "unknown";
  let blocked = false;
  for (const [source, key, expectsList] of [
    [status, "activeFlags", true],
    [thread, "pendingApprovals", true],
    [thread, "pendingOperations", true],
    [thread, "pendingRequests", true],
    [thread, "pendingApproval", false],
    [thread, "pendingOperation", false],
    [thread, "waitingOnApproval", false],
    [thread, "waitingOnUserInput", false],
  ]) {
    const descriptor = Object.getOwnPropertyDescriptor(source, key);
    if (!descriptor) continue;
    if (!Object.hasOwn(descriptor, "value")) return "unknown";
    const value = descriptor.value;
    if (expectsList ? !Array.isArray(value) : typeof value !== "boolean")
      return "unknown";
    blocked ||= expectsList ? value.length !== 0 : value;
  }
  return blocked ? "blocked" : "clear";
};
const codexOwnerContinuationPendingStateIsClear = (thread) =>
  codexOwnerContinuationPendingState(thread) === "clear";
const codexContinuationThreadIsQuiescent = (thread) => {
  const status = codexContinuationOwnData(thread, "status");
  const type = codexContinuationThreadStatusType(status);
  return (
    (type === "idle" || type === "systemError") &&
    codexOwnerContinuationPendingStateIsClear(thread)
  );
};
const codexContinuationIsGenericDesktopFailure = (error) => {
  if (!error || typeof error !== "object") return false;
  const prototype = Object.getPrototypeOf(error);
  if (prototype !== null && prototype !== Object.prototype) return false;
  const message = codexContinuationOwnData(error, "message");
  if (
    typeof message !== "string" ||
    !/^(?:an error occurred|something went wrong)[.!]?$/i.test(message.trim())
  )
    return false;
  return Reflect.ownKeys(error).every((key) => {
    const descriptor = Object.getOwnPropertyDescriptor(error, key);
    if (!descriptor || !Object.hasOwn(descriptor, "value")) return false;
    return (
      key === "message" ||
      (key === "codexErrorInfo" && descriptor.value === "other") ||
      (key === "additionalDetails" && descriptor.value === null)
    );
  });
};
const codexContinuationReportsCancellation = (value) => {
  if (typeof value !== "string") return false;
  const message = value.trim();
  return (
    /\buser (?:has )?(?:cancel(?:led|ed)|aborted|interrupted|stopped)\b/i.test(
      message,
    ) ||
    /\b(?:cancel(?:led|ed)|aborted|interrupted|stopped) by (?:the )?user\b/i.test(
      message,
    ) ||
    /^(?:(?:the|this) )?(?:(?:upstream|provider) )?(?:turn|request|response|operation) (?:(?:was|has been) )?cancel(?:led|ed)\b/i.test(
      message,
    ) ||
    /^cancel(?:led|ed)(?:$|[.!:,]|\s+(?:\(|(?:by|after|because|due to)\b))/i.test(
      message,
    ) ||
    /^(?:cancel|(?:user[ -]|user[ -]requested[ -])?cancellation(?: requested)?)[.!]?$/i.test(
      message,
    )
  );
};
// Shared by native scan, settled proxy corroboration, and manual Continue.
// A failed status may lack error enrichment. An interrupted status alone is
// not evidence of failure (it is also the ordinary user-stop state).
const classifyCodexBlockingTurn = (turn, hasProxyObservation = false) => {
  const status = codexContinuationTurnStatus(
    codexContinuationOwnData(turn, "status"),
  );
  if (status !== "failed" && status !== "interrupted") return null;
  const descriptor = Object.getOwnPropertyDescriptor(turn, "error");
  if (descriptor && !Object.hasOwn(descriptor, "value")) return null;
  const error = descriptor?.value;
  if (error == null) return status === "failed" ? "missing" : null;
  if (typeof error !== "object" || Array.isArray(error)) return null;
  if (
    Reflect.ownKeys(error).some(
      (key) =>
        !Object.hasOwn(Object.getOwnPropertyDescriptor(error, key), "value"),
    )
  )
    return null;
  const message = codexContinuationOwnData(error, "message");
  const code = codexContinuationOwnData(error, "code");
  const type = codexContinuationOwnData(error, "type");
  const wrappedHttpError = readCodexContinuationWrappedHttpError(message);
  if (
    codexContinuationHasUnsafeRecoveryCode(error, wrappedHttpError) ||
    codexContinuationReportsCancellation(message) ||
    codexContinuationReportsCancellation(
      codexContinuationOwnData(error, "additionalDetails"),
    ) ||
    (wrappedHttpError &&
      continuationTerminalErrorPolicy.summaryPaths.some((pointer) =>
        codexContinuationReportsCancellation(
          continuationTerminalErrorAtPath(wrappedHttpError, pointer),
        ),
      ))
  )
    return null;
  if (
    typeof message === "string" &&
    (/^(?:(?:the )?turn )?(?:stop(?:ped)?|interrupt(?:ed)?|abort(?:ed)?|paused)(?: by (?:the )?user)?[.!]?$/i.test(
      message.trim(),
    ) ||
      /^(?:this|the) (?:operation|turn) was aborted(?: by (?:the )?user)?[.!]?$/i.test(
        message.trim(),
      ))
  )
    return null;
  const { recoverable, quota, terminalCode } =
    classifyCodexContinuationUsageLimitError(error, {
      hasProxyObservation,
      wrappedHttpError,
    });
  // A response whose outcome is still unknown may have upstream side effects.
  // Never queue a replacement turn on the basis of that failure notice.
  if (
    terminalCode === "response_pending" ||
    terminalCode === continuationTerminalErrorPolicy.cancelledCode
  )
    return null;
  if (recoverable) return "usageLimit";
  if (quota) return null;
  if (
    typeof message === "string" &&
    /^(?:an error occurred|something went wrong)[.!]?$/i.test(message.trim())
  ) {
    return status === "failed" &&
      hasProxyObservation &&
      codexContinuationIsGenericDesktopFailure(error)
      ? "generic"
      : null;
  }
  const validText = (value) =>
    typeof value === "string" && value.trim().length > 0;
  if (![message, code, type].some(validText)) return null;
  return "failure";
};
const classifyCodexUsageLimitContinuationThread = (
  thread,
  turn,
  threadId,
  expectedModel,
  expectedTurnId,
  nativeObservation,
  isMainChat,
  allowMissingProxyModel = false,
  allowUnloaded = false,
) => {
  if (codexContinuationOwnData(thread, "archived") === true)
    return { ready: false, reason: "The Codex thread was archived" };
  if (!isMainChat)
    return { ready: false, reason: "The Codex thread is not a main chat" };
  if (
    codexContinuationOwnData(thread, "id") !== threadId ||
    codexContinuationOwnData(turn, "id") !== expectedTurnId
  )
    return {
      ready: false,
      reason: "The latest Codex turn does not match the recovery candidate",
    };
  const status = codexContinuationOwnData(thread, "status");
  const statusType = codexContinuationThreadStatusType(status);
  const turnStatus = codexContinuationTurnStatus(
    codexContinuationOwnData(turn, "status"),
  );
  if (turnStatus === "completed")
    return { ready: false, reason: "The Codex turn already completed" };
  if (statusType === "active" && turnStatus === "inProgress")
    return {
      ready: false,
      usageLimitDeferred: true,
      reason: "The Codex turn is still active",
    };
  const failureKind = classifyCodexBlockingTurn(turn, !nativeObservation);
  if (!failureKind || (allowUnloaded && failureKind !== "usageLimit"))
    return {
      ready: false,
      reason: "The latest Codex turn is no longer a verified blocking failure",
    };
  const quiescent = codexContinuationThreadIsQuiescent(thread);
  const unloaded =
    statusType === "notLoaded" &&
    codexOwnerContinuationPendingStateIsClear(thread);
  const unloadedProxyPeer = !nativeObservation && unloaded;
  const unready = {
    ready: false,
    usageLimitDeferred: true,
    reason: "The Codex thread is not ready for continuation",
  };
  if (!quiescent && !unloadedProxyPeer && !(allowUnloaded && unloaded))
    return unready;
  if (nativeObservation) {
    const threadModel = Object.getOwnPropertyDescriptor(thread, "model");
    const turnModel = codexContinuationOwnData(turn, "model");
    if (
      (threadModel && !Object.hasOwn(threadModel, "value")) ||
      codexContinuationOwnData(thread, "modelProvider") !==
        nativeObservation.modelProvider ||
      [threadModel?.value, turnModel].some(
        (model) => model != null && model !== expectedModel,
      )
    )
      return {
        ready: false,
        reason: "The Codex thread changed provider or model",
      };
    // Native thread and turn reads can omit the model. The exact observed
    // turn, verified local client, and current provider bind this continuation.
    return { ready: true, turnId: expectedTurnId, failureKind, unloaded };
  }
  const providerField = codexContinuationOwnData(thread, "modelProvider");
  const provider = codexContinuationActionThreadIdIsValid(providerField)
    ? providerField
    : undefined;
  let modelBinding;
  if (allowMissingProxyModel) {
    const descriptors = [thread, turn].map((value) =>
      Object.getOwnPropertyDescriptor(value, "model"),
    );
    if (
      !codexContinuationProxyRequestModel(expectedModel) ||
      provider === undefined ||
      descriptors.some(
        (field) =>
          field &&
          (!Object.hasOwn(field, "value") ||
            (field.value != null && field.value !== expectedModel)),
      )
    )
      return {
        ready: false,
        reason: "The Codex thread changed provider or model",
      };
    // A trusted exact proxy ticket supplies the model when Desktop omits it.
    // The caller compares this verified provider across every bounded read.
    modelBinding = { ready: true, turnId: expectedTurnId };
  } else {
    modelBinding = classifyCodexContinuationModel(
      thread,
      turn,
      expectedModel,
      expectedTurnId,
    );
  }
  if (unloadedProxyPeer) {
    // A cold client can confirm this exact failed head, but only a loaded
    // client can authorize continuation. Keep the same binding checks for both.
    return modelBinding.ready
      ? {
          ...unready,
          exactUnloadedPeer: true,
          turnId: expectedTurnId,
          failureKind,
          provider,
        }
      : unready;
  }
  return { ...modelBinding, failureKind, provider };
};
const classifyCodexInterruptedContinuationThread = (
  thread,
  turn,
  threadId,
  expectedTurnId,
  nativeObservation,
  isMainChat,
  allowUnloaded = false,
) => {
  if (!isMainChat)
    return { ready: false, reason: "The Codex thread is not a main chat" };
  if (
    codexContinuationOwnData(thread, "id") !== threadId ||
    codexContinuationOwnData(turn, "id") !== expectedTurnId
  )
    return { ready: false, reason: "The interrupted Codex turn changed" };
  const statusType = codexContinuationThreadStatusType(
    codexContinuationOwnData(thread, "status"),
  );
  const unloaded = statusType === "notLoaded";
  if (
    statusType !== "idle" &&
    statusType !== "systemError" &&
    !(allowUnloaded && unloaded)
  )
    return {
      ready: false,
      reason:
        statusType === "active"
          ? "The interrupted Codex thread is still active"
          : statusType === "notLoaded"
            ? "The interrupted Codex thread is not loaded"
            : "The interrupted Codex thread status is unavailable",
    };
  if (!codexOwnerContinuationPendingStateIsClear(thread))
    return {
      ready: false,
      reason: "The interrupted Codex thread has pending work",
    };
  if (
    codexContinuationTurnStatus(codexContinuationOwnData(turn, "status")) !==
    "interrupted"
  )
    return {
      ready: false,
      reason: "The latest Codex turn is no longer interrupted",
    };
  const error = Object.getOwnPropertyDescriptor(turn, "error");
  if (error && (!Object.hasOwn(error, "value") || error.value != null))
    return { ready: false, reason: "The interrupted Codex turn has an error" };
  const provider = codexContinuationOwnData(thread, "modelProvider");
  if (!nativeObservation || provider !== nativeObservation.modelProvider)
    return { ready: false, reason: "The interrupted Codex provider changed" };
  const threadModel = codexContinuationOwnData(thread, "model");
  const turnModel = codexContinuationOwnData(turn, "model");
  if (
    [threadModel, turnModel].some(
      (model) =>
        model != null &&
        nativeObservation.model != null &&
        model !== nativeObservation.model,
    )
  )
    return { ready: false, reason: "The interrupted Codex model changed" };
  return { ready: true, turnId: expectedTurnId, provider, unloaded };
};
const classifyCodexOwnerContinuationThread = (thread, binding) => {
  const unavailable = (reason, blocker = "thread_binding_unavailable") => ({
    ready: false,
    reason,
    blocker,
  });
  if (codexContinuationOwnData(thread, "id") !== binding.threadId)
    return unavailable("The owner view returned a different Codex thread");
  const status = codexContinuationOwnData(thread, "status");
  const statusType = codexContinuationThreadStatusType(status);
  if (statusType !== "idle" && statusType !== "systemError")
    return unavailable(
      "The owner Codex thread is not positively quiescent",
      "thread_not_idle",
    );
  if (!codexOwnerContinuationPendingStateIsClear(thread))
    return unavailable(
      "The owner Codex pending-operation state is unavailable",
      "thread_not_idle",
    );
  const turns = codexContinuationOwnData(thread, "turns");
  if (!Array.isArray(turns) || !turns.length)
    return unavailable("The owner view did not identify its latest Codex turn");
  const turn = codexContinuationOwnData(turns, String(turns.length - 1));
  const turnId = codexContinuationOwnData(turn, "id");
  if (turnId !== binding.latestTurnId)
    return unavailable(
      "The owner Codex view is stale; its latest turn changed",
    );
  const turnStatus = codexContinuationTurnStatus(
    codexContinuationOwnData(turn, "status"),
  );
  if (!["completed", "failed", "interrupted"].includes(turnStatus))
    return unavailable("The owner Codex latest turn is not terminal");
  if (
    statusType === "systemError" &&
    !["failed", "interrupted"].includes(turnStatus)
  )
    return unavailable(
      "The owner Codex error state has no failed or interrupted latest turn",
      "thread_not_idle",
    );
  const model = codexContinuationOwnData(thread, "model");
  const turnModelDescriptor = Object.getOwnPropertyDescriptor(turn, "model");
  if (turnModelDescriptor && !Object.hasOwn(turnModelDescriptor, "value"))
    return unavailable("The owner Codex latest-turn model is unavailable");
  const turnModel = turnModelDescriptor?.value;
  if (
    model !== binding.expectedModel ||
    (turnModel !== undefined && turnModel !== model)
  )
    return unavailable("The owner Codex view changed model");
  if (
    codexContinuationOwnData(thread, "modelProvider") !==
    binding.expectedModelProvider
  )
    return unavailable("The owner Codex view changed provider");
  return { ready: true, turnId };
};
const readCodexContinuationMarkers = () => {
  const value = JSON.parse(
    localStorage.getItem(continuationStorageKey) || "{}",
  );
  if (!value || typeof value !== "object" || Array.isArray(value))
    throw new Error("Codex continuation submission evidence is invalid");
  return value;
};
const writeCodexContinuationMarker = (key, marker) => {
  const markers = readCodexContinuationMarkers();
  // Elapsed time does not prove that a dispatched turn did not happen. Keep
  // both uncertain and acknowledged evidence until a future canonical exact-
  // turn reconciliation can retire it. If storage fills, refuse another send
  // rather than trading away at-most-once mutation for an arbitrary TTL.
  markers[key] = { ...marker, writtenAt: Date.now() };
  localStorage.setItem(continuationStorageKey, JSON.stringify(markers));
};
const codexContinuationRequestPatchVersion =
  typeof appServerRequestPatchVersion === "string"
    ? appServerRequestPatchVersion
    : "standalone";
const isCodexContinuationRequestClient = (client) =>
  Boolean(
    looksLikeAppServerRequestClient(client) &&
    Object.getOwnPropertyDescriptor(client, "hostId")?.value === "local" &&
    codexVerifiedAppServerOriginalRequest(
      client,
      codexContinuationRequestPatchVersion,
    ),
  );
class CodexContinuationReadUnavailable extends Error {}
// Readiness and mutation share this pure predicate; no Desktop RPC is needed
// to reject a retained client whose activity hook is absent or replaced.
const readOwnedCodexContinuationRequest = async (client, method, params) => {
  // The compatibility wrapper deliberately changes thread/resume providers.
  // Read-only owner history and recovery use the original guarded local client.
  const request = codexVerifiedAppServerOriginalRequest(
    client,
    codexContinuationRequestPatchVersion,
  );
  if (!codexContinuationClientIsCurrent(client) || !request)
    throw new Error(
      "Codex Desktop request client was not found with its guarded activity hook",
    );
  let timer;
  let response;
  try {
    response = await Promise.race([
      request(method, params),
      new Promise((_, reject) => {
        timer = setTimeout(
          () =>
            reject(
              new CodexContinuationReadUnavailable(
                method === "thread/read"
                  ? "Codex thread/read timed out"
                  : "Codex read-only request timed out",
              ),
            ),
          2500,
        );
      }),
    ]);
  } catch (error) {
    // Keep RPC failures distinct from the ownership and response checks.
    if (error instanceof CodexContinuationReadUnavailable) throw error;
    throw new CodexContinuationReadUnavailable(
      `Codex ${method} could not be read`,
    );
  } finally {
    if (timer) clearTimeout(timer);
  }
  if (
    !continuationInstallationIsCurrent() ||
    !codexContinuationClientIsCurrent(client) ||
    codexVerifiedAppServerOriginalRequest(
      client,
      codexContinuationRequestPatchVersion,
    ) !== request
  )
    throw new Error(
      "Codex Desktop request client was not found with its guarded activity hook",
    );
  return { response, request };
};
const codexContinuationReadStateIsExplicitlyRead = (descriptor, value) => {
  if (!descriptor) return false;
  if (value === null) return true;
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  const firstUnread = Object.getOwnPropertyDescriptor(value, "firstUnread");
  if (
    !firstUnread ||
    !Object.hasOwn(firstUnread, "value") ||
    firstUnread.value !== null
  )
    return false;
  const revision = Object.getOwnPropertyDescriptor(value, "revision");
  return (
    !!revision &&
    Object.hasOwn(revision, "value") &&
    typeof revision.value === "string" &&
    revision.value.length > 0 &&
    revision.value.length <= 256
  );
};
const readExactCodexContinuationThread = async (
  client,
  threadId,
  includeTurns = true,
  fallbackReadState = undefined,
) => {
  const { response, request } = await readOwnedCodexContinuationRequest(
    client,
    "thread/read",
    { threadId, includeTurns },
  );
  const responseThread =
    response && typeof response === "object"
      ? Object.getOwnPropertyDescriptor(response, "thread")
      : undefined;
  if (responseThread && !Object.hasOwn(responseThread, "value"))
    throw new Error("Codex returned an unavailable thread binding");
  const thread = responseThread ? responseThread.value : response;
  if (codexContinuationOwnData(thread, "id") !== threadId)
    throw new Error("Codex returned a different thread");
  if (includeTurns === false) {
    const turns = codexContinuationOwnData(thread, "turns");
    if (!Array.isArray(turns) || turns.length !== 0)
      throw new Error("Codex returned unbounded metadata history");
  }
  // Read state is response metadata, separate from the shared Thread object.
  // An explicit response property, including null, is authoritative. A
  // persisted list receipt is only a fallback for older Desktop responses
  // that omit the property altogether.
  const readStateDescriptor =
    response && typeof response === "object"
      ? Object.getOwnPropertyDescriptor(response, "readState")
      : undefined;
  if (readStateDescriptor && !Object.hasOwn(readStateDescriptor, "value"))
    throw new Error("Codex returned an unavailable read state");
  const readState = readStateDescriptor
    ? readStateDescriptor.value
    : fallbackReadState;
  const readStateOmitted = !readStateDescriptor;
  const readStateIsExplicitlyRead = codexContinuationReadStateIsExplicitlyRead(
    readStateDescriptor,
    readState,
  );
  const anchor = codexContinuationOwnData(readState, "firstUnread");
  const turnId = codexContinuationOwnData(anchor, "turnId");
  const revision = codexContinuationOwnData(readState, "revision");
  const unreadTurn =
    responseThread &&
    codexContinuationOwnData(anchor, "type") === "turn" &&
    codexContinuationActionThreadIdIsValid(turnId) &&
    typeof revision === "string" &&
    revision.length > 0 &&
    revision.length <= 256
      ? { turnId, revision }
      : null;
  return {
    thread,
    request,
    unreadTurn,
    readStateOmitted,
    readStateIsExplicitlyRead,
  };
};
// Read only metadata and the latest turn. Readiness polling must not load
// conversation items, including when the interrupted thread is still active.
const readBoundedCodexContinuationThread = async (
  client,
  threadId,
  ensureCurrent = () => {},
  retainTerminalError = true,
  fallbackReadState = undefined,
) => {
  ensureCurrent();
  const { thread, request, unreadTurn, readStateOmitted } =
    await readExactCodexContinuationThread(
      client,
      threadId,
      false,
      fallbackReadState,
    );
  ensureCurrent(request);
  const page = await readOwnedCodexContinuationRequest(
    client,
    "thread/turns/list",
    {
      threadId,
      cursor: null,
      limit: 1,
      sortDirection: "desc",
      itemsView: "notLoaded",
    },
  );
  ensureCurrent(page.request);
  const turns = codexContinuationOwnData(page.response, "data");
  if (
    page.request !== request ||
    !Array.isArray(turns) ||
    turns.length > 1 ||
    codexContinuationPageCursor(page.response, true) === undefined
  )
    throw new Error("The owner Codex bounded history is unavailable");
  const snapshot = {};
  // Retain finite proof fields. Automatic recovery also needs terminal error
  // metadata to reject user cancellation and permanent failures.
  for (const key of [
    "id",
    "archived",
    "model",
    "modelProvider",
    "status",
    "pendingApproval",
    "pendingApprovals",
    "pendingOperation",
    "pendingOperations",
    "pendingRequests",
    "waitingOnApproval",
    "waitingOnUserInput",
  ]) {
    const descriptor = Object.getOwnPropertyDescriptor(thread, key);
    if (descriptor) Object.defineProperty(snapshot, key, descriptor);
  }
  snapshot.turns = [];
  if (turns.length) {
    const turn = codexContinuationOwnData(turns, "0");
    if (!turn || typeof turn !== "object")
      throw new Error("The owner Codex bounded history is unavailable");
    const unloadedItems = codexContinuationOwnData(turn, "items");
    if (
      codexContinuationOwnData(turn, "itemsView") !== "notLoaded" ||
      !Array.isArray(unloadedItems) ||
      unloadedItems.length !== 0
    )
      throw new Error("The owner Codex bounded history is unavailable");
    const latest = {};
    const fields = retainTerminalError
      ? ["id", "status", "model", "error"]
      : ["id", "status", "model"];
    for (const key of fields) {
      const descriptor = Object.getOwnPropertyDescriptor(turn, key);
      if (
        retainTerminalError &&
        descriptor &&
        !Object.hasOwn(descriptor, "value")
      )
        throw new Error("The Codex bounded turn metadata is unavailable");
      if (descriptor) Object.defineProperty(latest, key, descriptor);
    }
    snapshot.turns.push(latest);
  }
  return {
    thread: snapshot,
    request,
    unreadTurn,
    readStateOmitted,
    isMainChat: codexUsageLimitThreadOwnership(thread) === "main",
  };
};
const readExactCodexOwnerContinuationThread = (
  client,
  threadId,
  ownerTarget,
  ownerReferenceIsCurrent,
) =>
  readBoundedCodexContinuationThread(
    client,
    threadId,
    (request) => {
      if (
        ownerReferenceIsCurrent() !== true ||
        !codexContinuationClientIsCurrent(client) ||
        (request && request !== ownerTarget.request) ||
        codexVerifiedAppServerOriginalRequest(
          client,
          codexContinuationRequestPatchVersion,
        ) !== ownerTarget.request
      )
        throw new Error("The owner Codex view is no longer current");
    },
    false,
  );
const continuationInstallationIsCurrent = () =>
  typeof installationIsCurrent !== "function" || installationIsCurrent();
const codexContinuationLocalClients = () =>
  (Array.isArray(state.appServerClients) ? state.appServerClients : []).filter(
    (client, index, array) =>
      codexContinuationClientIsCurrent(client) &&
      array.indexOf(client) === index,
  );
const codexContinuationClientIsCurrent = (client) => {
  if (!isCodexContinuationRequestClient(client)) return false;
  if (
    !Array.isArray(state.appServerClients) ||
    !state.appServerClients.includes(client)
  )
    return false;
  if (!codexAppServerClientHasCurrentOwner(client)) return false;
  return true;
};
// Readiness and mutation require current discovery ownership, not merely a
// hook still attached to an object retained from a previous manager.
state.isCodexContinuationRequestClient = codexContinuationClientIsCurrent;
// A local RPC acknowledgement is mutation evidence, not an object-coercion
// surface. Accept only consistent own-data IDs; getters, aliases that disagree,
// the old base turn, and non-string IDs leave the durable attempt uncertain.
const readCodexContinuationAcknowledgement = (
  response,
  threadId,
  baseTurnId,
) => {
  const own = (object, key) => {
    if (!object || typeof object !== "object" || Array.isArray(object))
      return undefined;
    const descriptor = Object.getOwnPropertyDescriptor(object, key);
    if (descriptor && !Object.hasOwn(descriptor, "value"))
      throw new Error("continuation_acknowledgement_unreadable");
    return descriptor?.value;
  };
  const safeId = (value) =>
    typeof value === "string" &&
    value.length > 0 &&
    value.length <= 256 &&
    value.trim() === value &&
    !/[\u0000-\u0020\u007f]/.test(value);
  const turn = own(response, "turn");
  const thread = own(response, "thread");
  if (
    (turn !== undefined &&
      (!turn || typeof turn !== "object" || Array.isArray(turn))) ||
    (thread !== undefined &&
      (!thread || typeof thread !== "object" || Array.isArray(thread)))
  )
    return null;
  const turnIds = [
    own(turn, "id"),
    own(response, "turnId"),
    own(response, "turn_id"),
  ].filter((value) => value !== undefined);
  const threadIds = [
    own(response, "threadId"),
    own(response, "thread_id"),
    own(thread, "id"),
  ].filter((value) => value !== undefined);
  if (
    !turnIds.length ||
    turnIds.some((value) => !safeId(value) || value !== turnIds[0]) ||
    turnIds[0] === baseTurnId ||
    threadIds.some((value) => !safeId(value) || value !== threadId)
  )
    return null;
  return turnIds[0];
};
const readCodexNativeUsageLimitObservation = (
  threadId,
  turnId,
  model,
  observedAtMs,
  client,
) => {
  const read = codexContinuationOwnData(
    state,
    "getCodexNativeUsageLimitCandidate",
  );
  const observation =
    typeof read === "function" ? read(threadId, turnId, client) : null;
  // The proxy can supply the model even when the exact native turn omits it.
  return observation &&
    observation.observedAtMs === observedAtMs &&
    (observation.model === null || observation.model === model) &&
    codexContinuationActionThreadIdIsValid(observation.modelProvider)
    ? observation
    : null;
};
const readCodexNativeInterruptedObservation = (
  threadId,
  turnId,
  readAtMs,
  client,
) => {
  const read = codexContinuationOwnData(
    state,
    "getCodexNativeInterruptedTurnReceipt",
  );
  const observation =
    typeof read === "function"
      ? read(threadId, turnId, readAtMs, client)
      : null;
  return observation &&
    observation.threadId === threadId &&
    observation.turnId === turnId &&
    Number.isFinite(observation.readAtMs) &&
    observation.readAtMs >= readAtMs &&
    codexContinuationActionThreadIdIsValid(observation.modelProvider)
    ? observation
    : null;
};
const pendingCodexNativeInterruptedObservation = (
  threadId,
  turnId,
  readAtMs,
  client,
) => {
  const current = () =>
    !!readCodexNativeInterruptedObservation(threadId, turnId, readAtMs, client);
  const collect = codexContinuationOwnData(
    state,
    "collectCodexNativeUsageLimitCandidates",
  );
  if (typeof collect !== "function") return undefined;
  let pending;
  try {
    pending = collect();
  } catch {
    return undefined;
  }
  if (!pending || typeof pending.then !== "function") return undefined;
  const isPeer =
    typeof codexNativeInterruptedPeerCheck === "function"
      ? codexNativeInterruptedPeerCheck(threadId, turnId, readAtMs)
      : null;
  return Promise.resolve(pending).then(
    (snapshot) => current() || (isPeer?.(snapshot) ? "peer" : false),
    () => false,
  );
};
const pendingCodexNativeUsageLimitObservation = (
  threadId,
  turnId,
  model,
  observedAtMs,
  client,
) =>
  typeof codexNativeUsageLimitPendingVerification === "function"
    ? codexNativeUsageLimitPendingVerification(
        threadId,
        turnId,
        model,
        observedAtMs,
        client,
      )
    : undefined;

const pendingCodexNativeLoadableObservation = (
  threadId,
  turnId,
  readAtMs,
  kind,
  client,
) =>
  typeof codexNativeLoadableRecoveryPendingVerification === "function"
    ? codexNativeLoadableRecoveryPendingVerification(
        threadId,
        turnId,
        readAtMs,
        kind,
        client,
      )
    : undefined;

const loadCodexRecoveryThread = async (request, observation) => {
  let timer;
  try {
    const response = await Promise.race([
      request("thread/resume", {
        threadId: observation.threadId,
        excludeTurns: true,
        modelProvider: observation.modelProvider,
        ...(observation.model ? { model: observation.model } : {}),
      }),
      new Promise((resolve) => {
        timer = setTimeout(() => resolve(null), 5000);
      }),
    ]);
    const thread = codexContinuationOwnData(response, "thread");
    const model = codexContinuationOwnData(thread, "model");
    const provider = codexContinuationOwnData(thread, "modelProvider");
    return (
      codexContinuationOwnData(thread, "id") === observation.threadId &&
      (provider == null || provider === observation.modelProvider) &&
      (model == null ||
        observation.model == null ||
        model === observation.model)
    );
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
  }
};

const deferUnverifiedCodexNativeUsageLimit = () => ({
  submitted: false,
  mutationAttempted: false,
  usageLimitDeferred: true,
  reason: "The observed Codex usage-limit interruption is no longer current",
});
const deferUnverifiedCodexInterrupted = () => ({
  submitted: false,
  mutationAttempted: false,
  reason: "The interrupted Codex turn is no longer current",
});

const prepareCodexContinuation = async (
  threadId,
  recoveryId,
  expectedModel,
  observedAtMs,
  intent = codexContinuationIntents.AutoRecovery,
  ownerTarget = null,
  ownerViewReference = null,
  expectedTurnId = null,
  requireNativeObservation = false,
  allowMissingProxyModel = false,
  pendingNativeObservation,
  automaticHead,
  coldKind,
  waitForLoadAuthorization,
  actionCutoffMs,
) => {
  if (!Object.values(codexContinuationIntents).includes(intent))
    return {
      submitted: false,
      reason: "The Codex continuation intent is invalid",
    };
  const isOwner = intent === codexContinuationIntents.OwnerContinue;
  const isUsageLimitResume =
    intent === codexContinuationIntents.UsageLimitResume ||
    coldKind === "usageLimit";
  const isInterruptedResume =
    intent === codexContinuationIntents.InterruptedResume ||
    coldKind === "interrupted";
  const deferUnverifiedNativeObservation = isInterruptedResume
    ? deferUnverifiedCodexInterrupted
    : deferUnverifiedCodexNativeUsageLimit;
  const readNativeObservation = (client) =>
    coldKind
      ? state.getCodexNativeLoadableRecoveryReceipt?.(
          threadId,
          expectedTurnId,
          observedAtMs,
          coldKind,
          client,
        )
      : isInterruptedResume
        ? readCodexNativeInterruptedObservation(
            threadId,
            expectedTurnId,
            observedAtMs,
            client,
          )
        : readCodexNativeUsageLimitObservation(
            threadId,
            expectedTurnId,
            expectedModel,
            observedAtMs,
            client,
          );
  if (pendingNativeObservation) {
    const verified = await pendingNativeObservation;
    if (isInterruptedResume && verified === "peer")
      return {
        submitted: false,
        mutationAttempted: false,
        interruptedRendererMiss: true,
        reason: "This Codex renderer does not own the interrupted turn",
      };
    if (!verified) return deferUnverifiedNativeObservation();
  }
  const nativeObservation = requireNativeObservation
    ? readNativeObservation()
    : null;
  if (coldKind) expectedModel = nativeObservation?.model ?? null;
  const nativeReadStateFallback =
    isUsageLimitResume &&
    nativeObservation?.unreadRevision &&
    typeof expectedTurnId === "string"
      ? {
          firstUnread: { type: "turn", turnId: expectedTurnId },
          revision: nativeObservation.unreadRevision,
        }
      : undefined;
  const nativeObservationIsCurrent = (client) => {
    const current = readNativeObservation(client);
    return (
      !!current &&
      current.model === nativeObservation.model &&
      current.modelProvider === nativeObservation.modelProvider &&
      current.unreadRevision === nativeObservation.unreadRevision &&
      (!coldKind || current.source === nativeObservation.source)
    );
  };
  const waitForColdObservation = (client) =>
    coldKind
      ? pendingCodexNativeLoadableObservation(
          threadId,
          expectedTurnId,
          observedAtMs,
          coldKind,
          client,
        )
      : undefined;
  if (requireNativeObservation && !nativeObservation)
    return deferUnverifiedNativeObservation();
  const ownerReferenceIsCurrent = () =>
    !isOwner ||
    (typeof codexOwnerRemoteViewReferenceIsCurrent === "function" &&
      codexOwnerRemoteViewReferenceIsCurrent(
        ownerViewReference,
        ownerTarget,
      ) === true &&
      codexOwnerUserActionEvidenceIsCurrent(
        threadId,
        ownerTarget?.userActionEvidence,
      ));
  const classifyThread = (
    { thread, unreadTurn, isMainChat },
    client,
    allowUnloaded = false,
  ) => {
    if (
      nativeObservation?.unreadRevision &&
      (unreadTurn?.turnId !== expectedTurnId ||
        unreadTurn.revision !== nativeObservation.unreadRevision)
    ) {
      invalidateCodexNativeUsageLimitUnreadObservation(
        client,
        nativeObservation,
      );
      return {
        ready: false,
        reason: "The unread Codex usage-limit result changed",
      };
    }
    if (isOwner)
      return classifyCodexOwnerContinuationThread(thread, ownerTarget);
    if (isUsageLimitResume)
      return classifyCodexUsageLimitContinuationThread(
        thread,
        codexContinuationOwnData(thread.turns, "0"),
        threadId,
        expectedModel,
        expectedTurnId,
        nativeObservation,
        isMainChat,
        allowMissingProxyModel,
        allowUnloaded,
      );
    if (isInterruptedResume)
      return classifyCodexInterruptedContinuationThread(
        thread,
        codexContinuationOwnData(
          codexContinuationOwnData(thread, "turns"),
          "0",
        ),
        threadId,
        expectedTurnId,
        nativeObservation,
        isMainChat,
        allowUnloaded,
      );
    if (!isMainChat)
      return { ready: false, reason: "The Codex thread is not a main chat" };
    const turn = codexContinuationOwnData(thread.turns, "0");
    const turnId = codexContinuationOwnData(turn, "id");
    if (!codexContinuationActionThreadIdIsValid(turnId))
      return {
        ready: false,
        reason: "Codex did not identify the interrupted turn",
      };
    // Four-argument clients pin the first verified head. An old recovery id
    // cannot acquire a different head, even if retried after a refusal.
    automaticHead.turnId ??= turnId;
    if (automaticHead.turnId !== turnId)
      return {
        ready: false,
        reason: codexContinuationHeadChanged,
      };
    if (!codexContinuationThreadIsQuiescent(thread)) {
      const status = codexContinuationOwnData(thread, "status");
      if (codexContinuationThreadStatusType(status) === "active") {
        const turnStatus = codexContinuationTurnStatus(
          codexContinuationOwnData(turn, "status"),
        );
        const exactTurnMaySettle =
          expectedTurnId !== null &&
          ["inProgress", "failed", "interrupted"].includes(turnStatus) &&
          codexOwnerContinuationPendingStateIsClear(thread);
        return {
          ready: false,
          reason: exactTurnMaySettle
            ? codexContinuationExactTurnActive
            : "The interrupted Codex thread is still active",
        };
      }
      return {
        ready: false,
        reason: "The Codex thread is not ready for continuation",
      };
    }
    return classifyCodexContinuationThread(thread, threadId, expectedModel);
  };
  const readThread = (client) =>
    isOwner
      ? readExactCodexOwnerContinuationThread(
          client,
          threadId,
          ownerTarget,
          ownerReferenceIsCurrent,
        )
      : readBoundedCodexContinuationThread(
          client,
          threadId,
          undefined,
          true,
          nativeReadStateFallback,
        );
  const unavailableRead = (reason, tryAnotherRenderer = false) => {
    if (
      isUsageLimitResume &&
      codexContinuationHasNewerUserAction(threadId, actionCutoffMs)
    )
      return {
        submitted: false,
        mutationAttempted: false,
        reason:
          "The user changed or stopped the Codex thread before continuation",
      };
    return {
      submitted: false,
      mutationAttempted: false,
      usageLimitDeferred: isUsageLimitResume,
      ...(tryAnotherRenderer ? { usageLimitReadUnavailable: true } : {}),
      reason,
    };
  };
  if (!ownerReferenceIsCurrent())
    return {
      submitted: false,
      reason: "The owner Codex view is no longer current",
    };
  if (!Number.isFinite(observedAtMs) || observedAtMs <= 0)
    return {
      submitted: false,
      reason: "The interrupted turn observation time is required",
    };
  let clients = isOwner
    ? codexContinuationLocalClients().filter(
        (client) => client === ownerTarget.client,
      )
    : codexContinuationLocalClients();
  let reason = "Codex Desktop request client was not found";
  if (!clients.length && !isOwner) {
    let timer;
    try {
      // Installation can itself wait on a renderer module or React scan. Use
      // one readiness budget for that work and the asynchronous scoped pass.
      // An existing verified client needs neither operation to finish.
      await Promise.race([
        (async () => {
          try {
            await installAppServerPatch();
          } catch (error) {
            recordFailure(error);
          }
          if (!codexContinuationLocalClients().length)
            await state.scopedAppServerDiscoveryPromise;
        })(),
        new Promise((_, reject) => {
          timer = setTimeout(
            () =>
              reject(
                new Error(
                  "Codex Desktop request client was not found after discovery timed out",
                ),
              ),
            5000,
          );
        }),
      ]);
    } catch (error) {
      reason = codexContinuationReadFailure(error);
      recordFailure(error);
    } finally {
      if (timer) clearTimeout(timer);
    }
    clients = codexContinuationLocalClients();
  }
  if (!isOwner && codexContinuationHasNewerUserAction(threadId, actionCutoffMs))
    return {
      submitted: false,
      reason:
        "The user changed or stopped the Codex thread after this request started",
    };
  // Native observations are bound to the client that verified the exact turn.
  if (requireNativeObservation) {
    const pending = waitForColdObservation(nativeObservation.source?.client);
    if (pending && !(await pending)) return deferUnverifiedNativeObservation();
    clients = clients.filter(nativeObservationIsCurrent);
  }
  let allInitialReadsUnavailable = clients.length > 0;
  let unloadedProvider;
  for (const client of clients) {
    let binding;
    try {
      binding = await readThread(client);
    } catch (error) {
      allInitialReadsUnavailable &&=
        error instanceof CodexContinuationReadUnavailable;
      reason = isOwner
        ? "The owner Codex thread could not be read"
        : codexContinuationReadFailure(error);
      continue;
    }
    if (
      !ownerReferenceIsCurrent() ||
      (isOwner && binding.request !== ownerTarget.request)
    )
      return {
        submitted: false,
        reason: "The owner Codex view is no longer current",
      };
    const before = classifyThread(binding, client, !!coldKind);
    if (
      unloadedProvider !== undefined &&
      before.provider !== undefined &&
      unloadedProvider !== before.provider
    )
      return {
        submitted: false,
        reason: "The Codex thread changed provider or model",
      };
    if (!before.ready) {
      if (before.exactUnloadedPeer) {
        unloadedProvider ??= before.provider;
        continue;
      }
      return {
        submitted: false,
        reason: before.reason,
        usageLimitDeferred: before.usageLimitDeferred === true,
      };
    }
    // A second read prevents a cached failure from resuming after the user has
    // already started a newer turn. No action is taken on active user work.
    let current;
    try {
      current = await readThread(client);
    } catch (error) {
      if (!isUsageLimitResume) throw error;
      return unavailableRead(
        codexContinuationReadFailure(error),
        !requireNativeObservation &&
          error instanceof CodexContinuationReadUnavailable,
      );
    }
    if (
      !ownerReferenceIsCurrent() ||
      (isOwner && current.request !== ownerTarget.request)
    )
      return {
        submitted: false,
        reason: "The owner Codex view is no longer current",
      };
    const ready = classifyThread(current, client, !!coldKind);
    if (
      ((allowMissingProxyModel || coldKind) &&
        current.request !== binding.request) ||
      !ready.ready ||
      ready.turnId !== before.turnId ||
      ready.failureKind !== before.failureKind ||
      ready.provider !== before.provider
    ) {
      return {
        submitted: false,
        usageLimitDeferred: ready.usageLimitDeferred === true,
        reason:
          ready.reason || "The latest Codex turn changed before continuation",
      };
    }
    const pendingPreparation = waitForColdObservation(client);
    if (
      (pendingPreparation && !(await pendingPreparation)) ||
      (coldKind && !nativeObservationIsCurrent(client))
    )
      return deferUnverifiedNativeObservation();
    if (
      !isOwner &&
      codexContinuationHasNewerUserAction(threadId, actionCutoffMs)
    )
      return {
        submitted: false,
        reason:
          "The user changed or stopped the Codex thread before continuation",
      };
    if (ready.unloaded) {
      const loadRevoked = {
        submitted: false,
        usageLimitDeferred: true,
        reason: "Continuation authorization was revoked",
      };
      const loadUnconfirmed = {
        submitted: false,
        usageLimitDeferred: true,
        reason: "Codex did not confirm loading the recoverable chat",
      };
      const request = current.request;
      const canLoad = () =>
        continuationInstallationIsCurrent() &&
        codexContinuationClientIsCurrent(client) &&
        codexVerifiedAppServerOriginalRequest(
          client,
          codexContinuationRequestPatchVersion,
        ) === request &&
        nativeObservationIsCurrent(client) &&
        !codexContinuationHasNewerUserAction(threadId, actionCutoffMs);
      // The native reservation must still hold after the point reads. A
      // failed or ambiguous load cannot move the operation to another client.
      if (!canLoad() || !(await waitForLoadAuthorization())) return loadRevoked;
      const pendingAuthorization = waitForColdObservation(client);
      if ((pendingAuthorization && !(await pendingAuthorization)) || !canLoad())
        return loadRevoked;
      if (!(await loadCodexRecoveryThread(request, nativeObservation)))
        return loadUnconfirmed;
      // A successful resume can become visible on the next metadata read.
      // Recheck only while the exact head still verifies as unloaded.
      for (let attempt = 0; ; attempt++) {
        const pendingLoadRead = waitForColdObservation(client);
        if ((pendingLoadRead && !(await pendingLoadRead)) || !canLoad())
          return loadRevoked;
        try {
          current = await readThread(client);
        } catch {
          return loadUnconfirmed;
        }
        const pendingLoaded = waitForColdObservation(client);
        if (pendingLoaded && !(await pendingLoaded)) return loadRevoked;
        const loaded = classifyThread(current, client, true);
        // A different head can also invalidate the observation receipt.
        if (
          !loaded.ready ||
          loaded.turnId !== ready.turnId ||
          loaded.provider !== ready.provider ||
          loaded.failureKind !== ready.failureKind
        )
          return {
            ...loadUnconfirmed,
            reason:
              loaded.reason ||
              "The latest Codex turn changed before continuation",
          };
        if (!canLoad() || current.request !== request) return loadRevoked;
        if (!loaded.unloaded) break;
        if (attempt === 2) return loadUnconfirmed;
        await new Promise((resolve) => setTimeout(resolve, 200));
      }
    }
    // Thread reads may have waited for seconds. Return a prepared operation to
    // the backend so it can recheck canonical policy/provider/budget before
    // authorizing a mutation. Preparation itself never writes a send marker.
    const preparedRequest = current.request;
    const failedTurnId = ready.turnId;
    const checkBeforeSend = () => {
      if (!ownerReferenceIsCurrent())
        return {
          submitted: false,
          mutationAttempted: false,
          reason: "The owner Codex view is no longer current",
        };
      if (!continuationInstallationIsCurrent())
        return {
          submitted: false,
          mutationAttempted: false,
          usageLimitDeferred: isUsageLimitResume,
          reason: "The Codex compatibility runtime was replaced",
        };
      if (
        !isOwner &&
        codexContinuationHasNewerUserAction(threadId, actionCutoffMs)
      )
        return {
          submitted: false,
          mutationAttempted: false,
          reason:
            "The user changed or stopped the Codex thread before continuation",
        };
      if (requireNativeObservation && !nativeObservationIsCurrent(client))
        return deferUnverifiedNativeObservation();
      if (
        !codexContinuationClientIsCurrent(client) ||
        codexVerifiedAppServerOriginalRequest(
          client,
          codexContinuationRequestPatchVersion,
        ) !== preparedRequest
      )
        return {
          submitted: false,
          mutationAttempted: false,
          usageLimitDeferred: isUsageLimitResume,
          reason:
            "Codex Desktop request client was not found with its guarded activity hook",
        };
      return null;
    };
    const confirm = async () => {
      if (coldKind) {
        const pending = waitForColdObservation(client);
        if (pending && !(await pending))
          return deferUnverifiedNativeObservation();
      } else if (requireNativeObservation && !isInterruptedResume) {
        const pending = pendingCodexNativeUsageLimitObservation(
          threadId,
          expectedTurnId,
          expectedModel,
          observedAtMs,
          client,
        );
        if (pending && !(await pending))
          return deferUnverifiedCodexNativeUsageLimit();
      }
      const blocked = checkBeforeSend();
      if (blocked) return blocked;
      // Preparation may be separated from authorization by an arbitrary
      // backend round trip. Re-read the exact thread immediately before the
      // mutation so a newer failure/turn cannot inherit the old commit
      // closure merely because the client and thread id still match.
      let latest;
      try {
        latest = await readThread(client);
        const pending = waitForColdObservation(client);
        if (pending) {
          if (!(await pending)) return deferUnverifiedNativeObservation();
          latest = await readThread(client);
        }
      } catch (error) {
        return unavailableRead(
          isOwner
            ? "The owner Codex thread could not be read"
            : codexContinuationReadFailure(error),
          isUsageLimitResume &&
            !requireNativeObservation &&
            error instanceof CodexContinuationReadUnavailable,
        );
      }
      const newerUserAction =
        !isOwner &&
        codexContinuationHasNewerUserAction(threadId, actionCutoffMs);
      if (
        !continuationInstallationIsCurrent() ||
        !ownerReferenceIsCurrent() ||
        newerUserAction ||
        !codexContinuationClientIsCurrent(client) ||
        latest.request !== preparedRequest ||
        codexVerifiedAppServerOriginalRequest(
          client,
          codexContinuationRequestPatchVersion,
        ) !== preparedRequest
      )
        return {
          submitted: false,
          mutationAttempted: false,
          usageLimitDeferred: isUsageLimitResume && !newerUserAction,
          reason:
            "Codex continuation authorization changed while reading the thread",
        };
      if (requireNativeObservation && !nativeObservationIsCurrent(client))
        return deferUnverifiedNativeObservation();
      const latestReady = classifyThread(latest, client);
      if (
        !latestReady.ready ||
        latestReady.turnId !== failedTurnId ||
        latestReady.failureKind !== ready.failureKind ||
        latestReady.provider !== ready.provider
      )
        return {
          submitted: false,
          mutationAttempted: false,
          usageLimitDeferred: latestReady.usageLimitDeferred === true,
          reason:
            latestReady.reason ||
            "The latest Codex turn changed before continuation",
        };
      return {
        confirmed: true,
        commit: async () => {
          // No awaited operation may occur between these exact local checks,
          // durable mutation intent, and invoking the one original sender.
          // Native final authorization happens only after confirm completed.
          const blocked = checkBeforeSend();
          if (blocked) return blocked;
          const currentReady = classifyThread(latest, client);
          if (
            latest.request !== preparedRequest ||
            !currentReady.ready ||
            currentReady.turnId !== failedTurnId ||
            currentReady.failureKind !== ready.failureKind ||
            currentReady.provider !== ready.provider
          )
            return {
              submitted: false,
              mutationAttempted: false,
              usageLimitDeferred: currentReady.usageLimitDeferred === true,
              reason: "Codex continuation changed after final confirmation",
            };
          const markerKey = `${threadId}:${failedTurnId}`;
          let previous;
          let hasPrevious;
          try {
            const markers = readCodexContinuationMarkers();
            hasPrevious = Object.hasOwn(markers, markerKey);
            previous = codexContinuationOwnData(markers, markerKey);
          } catch {
            return {
              submitted: false,
              mutationAttempted: false,
              reason: "Codex continuation submission evidence is unavailable",
            };
          }
          if (hasPrevious) {
            const submitted =
              codexContinuationOwnData(previous, "status") === "submitted";
            const turnId = codexContinuationOwnData(previous, "turnId");
            return {
              submitted,
              mutationAttempted: true,
              ...(submitted && codexContinuationActionThreadIdIsValid(turnId)
                ? { turnId }
                : {}),
              reason: submitted
                ? "Continuation was already submitted for this interrupted turn"
                : "A continuation was already attempted; its result is uncertain",
            };
          }
          let finishShutdownMutation;
          try {
            finishShutdownMutation = beginCodexShutdownMutation("turn/start", {
              threadId,
            });
          } catch {
            return {
              submitted: false,
              mutationAttempted: false,
              reason: "Windows shutdown is being requested.",
            };
          }
          // Persist before sending: a lost response or renderer restart must not
          // cause another continue to be submitted for the same failed turn.
          try {
            writeCodexContinuationMarker(markerKey, {
              recoveryId,
              intent,
              status: "attempted",
            });
          } catch {
            finishShutdownMutation?.();
            return {
              submitted: false,
              mutationAttempted: false,
              reason:
                "Codex continuation submission evidence could not be persisted",
            };
          }
          try {
            // Automatic recovery and bulk resume bypass the activity wrapper.
            // Capture their exact starts so failures between scans are visible.
            const observeStart =
              (isUsageLimitResume ||
                isInterruptedResume ||
                intent === codexContinuationIntents.AutoRecovery) &&
              typeof captureCodexNativeUsageLimitAcknowledgement === "function"
                ? captureCodexNativeUsageLimitAcknowledgement(
                    client,
                    threadId,
                    expectedModel,
                    { request: preparedRequest, baseTurnId: failedTurnId },
                  )
                : undefined;
            const started = await preparedRequest("turn/start", {
              threadId,
              input: [{ type: "text", text: "continue" }],
            });
            const turnId = readCodexContinuationAcknowledgement(
              started,
              threadId,
              failedTurnId,
            );
            if (!turnId) {
              return {
                submitted: false,
                mutationAttempted: true,
                reason: "Codex did not confirm the targeted continuation",
              };
            }
            // The validated turn ID confirms delivery. If updating storage
            // fails, the persisted attempted marker still prevents a resend.
            try {
              writeCodexContinuationMarker(markerKey, {
                recoveryId,
                intent,
                status: "submitted",
                turnId,
              });
            } catch {
              recordFailure(
                "Codex continuation receipt could not be persisted",
              );
            }
            try {
              observeStart?.(started);
            } catch {
              recordFailure("Codex continuation could not be observed");
            }
            return {
              submitted: true,
              mutationAttempted: true,
              turnId,
              reason: "Continuation submitted to the interrupted Codex thread",
            };
          } catch (error) {
            return {
              submitted: false,
              mutationAttempted: true,
              reason: isOwner
                ? "The owner continuation result is uncertain"
                : `Continuation result is uncertain: ${String(error?.message || error)}`,
            };
          } finally {
            finishShutdownMutation?.();
          }
        },
      };
    };
    return {
      prepared: true,
      baseTurnId: failedTurnId,
      confirm,
      // Preserve the legacy direct automatic API. Native dispatchers use the
      // explicit confirmation phase before their final authorization instead.
      commit: async () => {
        const result = await confirm();
        return result.confirmed ? result.commit() : result;
      },
    };
  }
  return unavailableRead(
    reason,
    isUsageLimitResume && allInitialReadsUnavailable,
  );
};
const codexContinuationMutationAttempted = (job) => {
  if (!job) return false;
  if (job.submitted === true || job.status === "submitting") return true;
  if (
    (job.submitted !== undefined && typeof job.submitted !== "boolean") ||
    (job.mutationAttempted !== undefined &&
      typeof job.mutationAttempted !== "boolean")
  )
    return true;
  return typeof job.mutationAttempted === "boolean"
    ? job.mutationAttempted
    : !["pending", "prepared", "confirming", "confirmed"].includes(job.status);
};
state.codexContinuationJobs = state.codexContinuationJobs || {};
const startCodexContinuationJob = (
  threadId,
  recoveryId,
  expectedModel,
  observedAtMs,
  intent = codexContinuationIntents.AutoRecovery,
  ownerTarget = null,
  ownerViewReference = null,
  expectedTurnId = null,
  requireNativeObservation = false,
  allowMissingProxyModel = false,
  coldKind,
  actionCutoffMs = observedAtMs,
) => {
  const id = String(threadId || "").trim();
  const token = String(recoveryId || "").trim();
  const isAutomatic = intent === codexContinuationIntents.AutoRecovery;
  const isUsageLimitResume =
    intent === codexContinuationIntents.UsageLimitResume;
  const isInterruptedResume =
    intent === codexContinuationIntents.InterruptedResume;
  const isTrustedProxyModel =
    isUsageLimitResume && !requireNativeObservation && allowMissingProxyModel;
  const model =
    (isUsageLimitResume || isInterruptedResume) &&
    requireNativeObservation &&
    expectedModel === null
      ? null
      : String(expectedModel || "").trim();
  if (!id || !token)
    return {
      started: false,
      reason: "An exact Codex thread and recovery id are required",
    };
  if (
    (model === "" && !isInterruptedResume) ||
    model?.toLowerCase() === "unknown" ||
    (isTrustedProxyModel && !codexContinuationProxyRequestModel(expectedModel))
  )
    return {
      started: false,
      reason: "The interrupted Codex model is required",
    };
  if (
    isUsageLimitResume &&
    !codexContinuationActionThreadIdIsValid(expectedTurnId)
  )
    return {
      started: false,
      reason: "The usage-limited Codex turn is required",
    };
  if (
    isInterruptedResume &&
    !codexContinuationActionThreadIdIsValid(expectedTurnId)
  )
    return {
      started: false,
      reason: "The interrupted Codex turn is required",
    };
  if (
    isAutomatic &&
    expectedTurnId !== null &&
    !codexContinuationActionThreadIdIsValid(expectedTurnId)
  )
    return {
      started: false,
      reason: "An exact interrupted Codex turn is required",
    };
  if (!Number.isFinite(observedAtMs) || observedAtMs <= 0)
    return {
      started: false,
      reason: "The interrupted turn observation time is required",
    };
  if (
    !Number.isFinite(actionCutoffMs) ||
    actionCutoffMs <= 0 ||
    actionCutoffMs > observedAtMs
  )
    return {
      started: false,
      reason: "The Codex continuation action cutoff is invalid",
    };
  let pendingNativeObservation;
  if (
    !coldKind &&
    isInterruptedResume &&
    !readCodexNativeInterruptedObservation(id, expectedTurnId, observedAtMs)
  ) {
    pendingNativeObservation = pendingCodexNativeInterruptedObservation(
      id,
      expectedTurnId,
      observedAtMs,
    );
    if (!pendingNativeObservation)
      return {
        started: false,
        reason: "The interrupted Codex turn is no longer current",
      };
  }
  if (
    !coldKind &&
    requireNativeObservation &&
    !isInterruptedResume &&
    !readCodexNativeUsageLimitObservation(
      id,
      expectedTurnId,
      model,
      observedAtMs,
    )
  ) {
    pendingNativeObservation = pendingCodexNativeUsageLimitObservation(
      id,
      expectedTurnId,
      model,
      observedAtMs,
    );
    if (!pendingNativeObservation)
      return {
        started: false,
        reason:
          "This Codex renderer does not have the usage-limit interruption",
      };
  }
  if (
    coldKind &&
    !state.getCodexNativeLoadableRecoveryReceipt?.(
      id,
      expectedTurnId,
      observedAtMs,
      coldKind,
    )
  ) {
    pendingNativeObservation = pendingCodexNativeLoadableObservation(
      id,
      expectedTurnId,
      observedAtMs,
      coldKind,
    );
    if (!pendingNativeObservation)
      return {
        started: false,
        reason: "This Codex renderer does not have a current loadable chat",
      };
  }
  const existing = state.codexContinuationJobs[token];
  if (existing && existing.threadId !== id)
    return {
      started: false,
      reason: "The recovery id belongs to a different Codex thread",
    };
  if (
    existing &&
    (existing.expectedModel !== model ||
      existing.observedAtMs !== observedAtMs ||
      (existing.actionCutoffMs ?? existing.observedAtMs) !== actionCutoffMs ||
      existing.coldKind !== coldKind ||
      (existing.intent || codexContinuationIntents.AutoRecovery) !== intent ||
      ((isAutomatic || isInterruptedResume) &&
        (existing.expectedBaseTurnId ?? null) !== expectedTurnId) ||
      (isUsageLimitResume &&
        (existing.expectedBaseTurnId !== expectedTurnId ||
          existing.requireNativeObservation !== requireNativeObservation ||
          (existing.allowMissingProxyModel === true) !==
            isTrustedProxyModel)) ||
      (intent === codexContinuationIntents.OwnerContinue &&
        existing.ownerViewReference !== ownerViewReference))
  )
    return {
      started: false,
      reason: "The recovery id belongs to a different interrupted request",
    };
  if (
    [
      "pending",
      "awaitingLoad",
      "prepared",
      "confirming",
      "confirmed",
      "submitting",
    ].includes(existing?.status) ||
    existing?.loadRequested === true ||
    codexContinuationMutationAttempted(existing)
  ) {
    return { started: true, jobId: token };
  }
  const binding = {
    threadId: id,
    expectedModel: model,
    observedAtMs,
    actionCutoffMs,
    intent,
    runtimeGeneration: state.runtimeGeneration,
    ...(intent === codexContinuationIntents.OwnerContinue
      ? { ownerViewReference, expectedBaseTurnId: ownerTarget.latestTurnId }
      : {}),
    ...(isUsageLimitResume || isInterruptedResume
      ? {
          expectedBaseTurnId: expectedTurnId,
          requireNativeObservation,
          allowMissingProxyModel: isTrustedProxyModel,
        }
      : {}),
    ...(isAutomatic
      ? {
          expectedBaseTurnId: expectedTurnId,
          automaticHead: {
            turnId: expectedTurnId ?? existing?.automaticHead?.turnId ?? null,
          },
        }
      : {}),
  };
  const job = {
    ...binding,
    status: "pending",
    submitted: false,
    mutationAttempted: false,
    coldKind,
  };
  state.codexContinuationJobs[token] = job;
  const waitForLoadAuthorization = () =>
    new Promise((resolve) => {
      if (
        state.codexContinuationJobs[token] !== job ||
        job.status !== "pending" ||
        job.runtimeGeneration !== state.runtimeGeneration
      ) {
        resolve(false);
        return;
      }
      const timer = setTimeout(() => settle(false), 5000);
      const settle = (authorized) => {
        clearTimeout(timer);
        delete job.load;
        if (job.status === "awaitingLoad") job.status = "pending";
        resolve(authorized);
      };
      Object.defineProperty(job, "load", {
        value: settle,
        configurable: true,
      });
      job.baseTurnId = expectedTurnId;
      job.status = "awaitingLoad";
    });
  void prepareCodexContinuation(
    id,
    token,
    model,
    observedAtMs,
    intent,
    ownerTarget,
    ownerViewReference,
    expectedTurnId,
    requireNativeObservation,
    isTrustedProxyModel,
    pendingNativeObservation,
    job.automaticHead,
    coldKind,
    waitForLoadAuthorization,
    actionCutoffMs,
  ).then(
    (result) => {
      if (
        state.codexContinuationJobs[token] !== job ||
        job.status !== "pending"
      )
        return;
      if (
        result.prepared &&
        typeof result.confirm === "function" &&
        typeof result.commit === "function"
      ) {
        // Functions stay outside the serialized job view. Every native
        // dispatcher confirms its final read before native authorization.
        Object.defineProperty(job, "confirm", {
          value: result.confirm,
          configurable: true,
        });
        // Only the legacy direct automatic API may combine read and send.
        // Starting explicit confirmation removes that legacy sender.
        if (intent === codexContinuationIntents.AutoRecovery)
          Object.defineProperty(job, "commit", {
            value: result.commit,
            configurable: true,
          });
        job.baseTurnId = result.baseTurnId;
        job.status = "prepared";
      } else
        Object.assign(job, { mutationAttempted: false }, result, {
          status: "completed",
        });
    },
    (error) => {
      if (
        state.codexContinuationJobs[token] !== job ||
        job.status !== "pending"
      )
        return;
      Object.assign(job, {
        submitted: false,
        mutationAttempted: false,
        usageLimitDeferred: isUsageLimitResume,
        status: "completed",
        reason:
          intent === codexContinuationIntents.OwnerContinue
            ? "The owner Codex thread could not be prepared"
            : codexContinuationReadFailure(error),
      });
    },
  );
  return { started: true, jobId: token };
};
// Four-argument automatic callers remain supported; native can bind the
// candidate's exact terminal turn when it is known.
state.startCodexContinuation = (
  threadId,
  recoveryId,
  expectedModel,
  observedAtMs,
  expectedTurnId,
) =>
  startCodexContinuationJob(
    threadId,
    recoveryId,
    expectedModel,
    observedAtMs,
    codexContinuationIntents.AutoRecovery,
    null,
    null,
    expectedTurnId,
  );
state.startCodexUsageLimitContinuation = (
  threadId,
  recoveryId,
  expectedModel,
  observedAtMs,
  expectedTurnId,
  requireNativeObservation,
  allowMissingProxyModel,
) =>
  startCodexContinuationJob(
    threadId,
    recoveryId,
    expectedModel,
    observedAtMs,
    codexContinuationIntents.UsageLimitResume,
    null,
    null,
    expectedTurnId,
    requireNativeObservation === true,
    allowMissingProxyModel === true,
  );
state.startCodexInterruptedContinuation = (
  threadId,
  recoveryId,
  observedAtMs,
  expectedTurnId,
) =>
  startCodexContinuationJob(
    threadId,
    recoveryId,
    null,
    observedAtMs,
    codexContinuationIntents.InterruptedResume,
    null,
    null,
    expectedTurnId,
    true,
    true,
  );
state.startCodexLoadableContinuation = (
  threadId,
  recoveryId,
  observedAtMs,
  expectedTurnId,
  kind,
  loadRequired = true,
  actionCutoffMs = observedAtMs,
) => {
  if (kind !== "interrupted" && kind !== "usageLimit")
    return {
      started: false,
      reason: "The Codex continuation intent is invalid",
    };
  return startCodexContinuationJob(
    threadId,
    recoveryId,
    null,
    observedAtMs,
    kind === "usageLimit"
      ? codexContinuationIntents.UsageLimitResume
      : codexContinuationIntents.InterruptedResume,
    null,
    null,
    expectedTurnId,
    true,
    false,
    loadRequired ? kind : undefined,
    actionCutoffMs,
  );
};
state.loadCodexContinuation = (jobId) => {
  const id = String(jobId || "");
  const job = state.codexContinuationJobs[id];
  const load = job && Object.getOwnPropertyDescriptor(job, "load")?.value;
  if (
    !job?.coldKind ||
    job.status !== "awaitingLoad" ||
    job.runtimeGeneration !== state.runtimeGeneration ||
    typeof load !== "function"
  )
    return {
      started: false,
      reason: "The recoverable chat is not awaiting load",
    };
  job.loadRequested = true;
  load(true);
  return { started: true, jobId: id };
};
// This prepares only. A future native owner dispatcher must authenticate and
// reauthorize its canonical transaction before using the shared commit bridge.
// Browser-supplied bindings/prompts/RPC are not accepted by this operation.
state.startCodexOwnerContinuation = (viewReference, operationId) => {
  if (
    typeof viewReference !== "string" ||
    !viewReference ||
    viewReference.length > 256 ||
    typeof operationId !== "string" ||
    !/^[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}$/.test(operationId) ||
    typeof resolveCodexOwnerRemoteViewReference !== "function" ||
    typeof codexOwnerRemoteViewReferenceIsCurrent !== "function"
  )
    return {
      started: false,
      reason: "An exact owner view and operation id are required",
    };
  const binding = resolveCodexOwnerRemoteViewReference(viewReference);
  if (
    !binding ||
    !codexOwnerRemoteViewReferenceIsCurrent(viewReference, binding) ||
    typeof binding.threadId !== "string" ||
    !binding.threadId ||
    typeof binding.latestTurnId !== "string" ||
    !binding.latestTurnId ||
    typeof binding.expectedModel !== "string" ||
    !binding.expectedModel ||
    binding.expectedModel.toLowerCase() === "unknown" ||
    typeof binding.expectedModelProvider !== "string" ||
    !binding.expectedModelProvider ||
    !Number.isFinite(binding.observedAtMs) ||
    binding.observedAtMs <= 0
  )
    return {
      started: false,
      reason: "The owner Codex view is no longer current",
    };
  return startCodexContinuationJob(
    binding.threadId,
    operationId,
    binding.expectedModel,
    binding.observedAtMs,
    codexContinuationIntents.OwnerContinue,
    binding,
    viewReference,
  );
};
// Finish all awaited owner reads before native session/scope authorization.
// This is preparation only: no attempted marker and no turn/start are written.
state.confirmCodexContinuation = (jobId) => {
  const id = typeof jobId === "string" ? jobId : "";
  const job = state.codexContinuationJobs[id];
  if (!job || !Object.values(codexContinuationIntents).includes(job.intent))
    return {
      started: false,
      reason: "An exact continuation is required",
    };
  if (["confirming", "confirmed"].includes(job.status))
    return { started: true, jobId: id };
  const confirm = Object.getOwnPropertyDescriptor(job, "confirm")?.value;
  if (
    job.status !== "prepared" ||
    typeof confirm !== "function" ||
    codexContinuationMutationAttempted(job)
  )
    return { started: false, reason: "Continuation is not prepared" };
  delete job.confirm;
  delete job.commit;
  job.status = "confirming";
  void confirm().then(
    (result) => {
      if (
        state.codexContinuationJobs[id] !== job ||
        job.status !== "confirming"
      )
        return;
      if (result.confirmed && typeof result.commit === "function") {
        Object.defineProperty(job, "commit", {
          value: result.commit,
          configurable: true,
        });
        job.status = "confirmed";
      } else
        Object.assign(job, { mutationAttempted: false }, result, {
          status: "completed",
        });
    },
    () => {
      if (
        state.codexContinuationJobs[id] !== job ||
        job.status !== "confirming"
      )
        return;
      Object.assign(job, {
        status: "completed",
        submitted: false,
        mutationAttempted: false,
        usageLimitDeferred:
          job.intent === codexContinuationIntents.UsageLimitResume,
        reason: "The Codex thread could not be confirmed",
      });
    },
  );
  return { started: true, jobId: id };
};
// Keep the owner-only adapter restricted while sharing one confirmation path.
state.confirmCodexOwnerContinuation = (jobId) => {
  if (
    typeof jobId !== "string" ||
    state.codexContinuationJobs[jobId]?.intent !==
      codexContinuationIntents.OwnerContinue
  )
    return {
      started: false,
      reason: "An exact owner continuation is required",
    };
  return state.confirmCodexContinuation(jobId);
};
state.cancelCodexContinuation = (jobId) => {
  const job = state.codexContinuationJobs[String(jobId || "")];
  if (!job)
    return { cancelled: true, notFound: true, mutationAttempted: false };
  if (codexContinuationMutationAttempted(job))
    return {
      cancelled: false,
      submitted: job.submitted === true,
      mutationAttempted: true,
    };
  Object.getOwnPropertyDescriptor(job, "load")?.value(false);
  delete job.confirm;
  delete job.commit;
  Object.assign(job, {
    status: "completed",
    submitted: false,
    mutationAttempted: false,
    reason: "Continuation authorization was revoked",
  });
  return { cancelled: true, mutationAttempted: false };
};
state.commitCodexContinuation = (jobId) => {
  const id = String(jobId || "");
  const job = state.codexContinuationJobs[id];
  if (codexContinuationMutationAttempted(job))
    return { started: true, jobId: id };
  const commit = job && Object.getOwnPropertyDescriptor(job, "commit")?.value;
  const isReady =
    job?.status === "confirmed" ||
    (job?.intent === codexContinuationIntents.AutoRecovery &&
      job.status === "prepared");
  if (!isReady || typeof commit !== "function")
    return {
      started: false,
      mutationAttempted: false,
      // A vanished job never reached its sender in this commit. Keep this
      // distinct from a refusal by a job that still has a semantic outcome.
      ...(job ? {} : { status: "missingPreparation" }),
      reason: "Continuation is not prepared and confirmed",
    };
  delete job.confirm;
  delete job.commit;
  job.status = "submitting";
  job.mutationAttempted = true;
  void commit().then(
    (result) => {
      if (state.codexContinuationJobs[id] !== job) return;
      Object.assign(job, result, { status: "completed" });
    },
    (error) => {
      if (state.codexContinuationJobs[id] !== job) return;
      Object.assign(job, {
        submitted: false,
        mutationAttempted: true,
        status: "completed",
        reason:
          job.intent === codexContinuationIntents.OwnerContinue
            ? "The owner continuation result is uncertain"
            : String(error?.message || error),
      });
    },
  );
  return { started: true, jobId: id };
};
state.readCodexContinuationJob = (jobId) => {
  const job = state.codexContinuationJobs[String(jobId || "")];
  if (!job || typeof job !== "object") return null;
  // Native reservation/acknowledgement checks consume only inert canonical
  // evidence. Never spread a retained job: that can invoke unrelated getters,
  // serialize a private view capability, or expose a commit closure.
  const projected = {};
  for (const key of [
    "status",
    "threadId",
    "expectedModel",
    "observedAtMs",
    "intent",
    "runtimeGeneration",
    "expectedBaseTurnId",
    "baseTurnId",
    "turnId",
    "reason",
  ]) {
    const descriptor = Object.getOwnPropertyDescriptor(job, key);
    if (!descriptor || !("value" in descriptor)) continue;
    const value = descriptor.value;
    if (
      typeof value === "string" ||
      (typeof value === "number" && Number.isFinite(value))
    )
      projected[key] = value;
  }
  let invalidEvidence = false;
  for (const key of [
    "submitted",
    "mutationAttempted",
    "loadRequested",
    "interruptedRendererMiss",
    "usageLimitDeferred",
    "usageLimitReadUnavailable",
  ]) {
    const descriptor = Object.getOwnPropertyDescriptor(job, key);
    if (!descriptor) continue;
    if (!("value" in descriptor) || typeof descriptor.value !== "boolean") {
      invalidEvidence = true;
      continue;
    }
    projected[key] = descriptor.value;
  }
  projected.mutationAttempted =
    invalidEvidence || codexContinuationMutationAttempted(projected);
  return projected;
};
