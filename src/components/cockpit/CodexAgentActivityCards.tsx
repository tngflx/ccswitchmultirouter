import { useId, type ReactNode } from "react";
import {
  useMutation,
  useQuery,
  useQueryClient,
  type UseQueryResult,
} from "@tanstack/react-query";
import { ListChecks, Users } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Switch } from "@/components/ui/switch";
import {
  codexAgentActivityApi,
  type CodexAgentActivityStatus,
} from "@/lib/api/codexAgentActivity";
import { PaginationControls, usePaginatedItems } from "./Pagination";
import type { RequestHealthOverview } from "@/types/proxy";

const activityKey = ["codex-agent-activity"] as const;

export type CodexAgentActivityQuery = Pick<
  UseQueryResult<CodexAgentActivityStatus>,
  "data" | "isPending" | "isError" | "isFetching"
>;

export function useCodexAgentActivity() {
  return useQuery({
    queryKey: activityKey,
    queryFn: ({ signal }) => {
      signal.throwIfAborted();
      return codexAgentActivityApi.getStatus();
    },
    networkMode: "always",
    retry: false,
    refetchOnWindowFocus: false,
    refetchInterval: 60_000,
  });
}

function activityState({ data, isPending, isError }: CodexAgentActivityQuery) {
  if (isPending) return "cockpitDashboard.agentActivity.loading";
  if (isError || !data) return "cockpitDashboard.agentActivity.unavailable";
  if (!data.enabled) return "cockpitDashboard.agentActivity.disabled";
  if (!data.hooksConfigured)
    return "cockpitDashboard.agentActivity.notConfigured";
  return null;
}

function useActivityFormat() {
  const { i18n } = useTranslation();
  const locale = i18n?.resolvedLanguage || i18n?.language;
  return {
    number: new Intl.NumberFormat(locale),
    time: new Intl.DateTimeFormat(locale, {
      dateStyle: "medium",
      timeStyle: "short",
    }),
  };
}

function ActivityMetrics({
  values,
  format,
}: {
  values: readonly (readonly [label: string, value: number])[];
  format: Intl.NumberFormat;
}) {
  return (
    <dl className="grid grid-cols-2 gap-2">
      {values.map(([label, value]) => (
        <div key={label} className="min-w-0 rounded-md bg-muted/60 px-3 py-2">
          <dt className="text-xs text-muted-foreground">{label}</dt>
          <dd className="mt-0.5 text-sm font-semibold tabular-nums">
            {format.format(value)}
          </dd>
        </div>
      ))}
    </dl>
  );
}

function ActivityTextMetrics({
  values,
}: {
  values: readonly (readonly [label: string, value: ReactNode])[];
}) {
  return (
    <dl className="grid grid-cols-2 gap-2">
      {values.map(([label, value]) => (
        <div key={label} className="min-w-0 rounded-md bg-muted/60 px-3 py-2">
          <dt className="text-xs text-muted-foreground">{label}</dt>
          <dd className="mt-0.5 text-sm font-semibold tabular-nums">{value}</dd>
        </div>
      ))}
    </dl>
  );
}

export function CodexSubAgentActivityCard({
  activity,
  overview,
  children,
}: {
  activity: CodexAgentActivityQuery;
  overview?: RequestHealthOverview;
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const { number, time } = useActivityFormat();
  const headingId = useId();
  const client = useQueryClient();
  const toggle = useMutation({
    mutationFn: codexAgentActivityApi.setEnabled,
    networkMode: "always",
    retry: false,
    onSuccess: async (data) => {
      await client.cancelQueries({ queryKey: activityKey, exact: true });
      client.setQueryData(activityKey, data);
    },
  });
  const { data } = activity;
  const subAgentCohort = overview?.runtime?.cohorts.subAgent;
  const contextIntegrity = overview?.contextIntegrity;
  const hasTransportMetrics = subAgentCohort?.requests != null;
  const hasContextMetrics =
    contextIntegrity != null && (contextIntegrity.markedChildren ?? 0) > 0;
  const metric = (value: number | null | undefined) =>
    value == null
      ? t("cockpitDashboard.metricUnavailable")
      : number.format(value);
  const agentPages = usePaginatedItems(data?.recentAgents ?? [], 6);
  const state = activityState(activity);
  const observedLifecycle =
    data &&
    (data.agentsStarted > 0 ||
      data.agentsWithStop > 0 ||
      data.recentAgents.length > 0);

  return (
    <section
      aria-labelledby={headingId}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0 space-y-1">
          <h4
            id={headingId}
            className="flex items-center gap-2 text-sm font-semibold"
          >
            <Users
              aria-hidden="true"
              className="size-4 shrink-0 text-primary"
            />
            {t("cockpitDashboard.agentActivity.title")}
          </h4>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.agentActivity.description")}
          </p>
        </div>
        <Switch
          checked={data?.enabled ?? false}
          disabled={!data || activity.isFetching || toggle.isPending}
          aria-label={t("cockpitDashboard.agentActivity.toggle")}
          onCheckedChange={(enabled) => toggle.mutate(enabled)}
        />
      </div>

      {toggle.isError ? (
        <p role="alert" className="text-xs text-destructive">
          {t("cockpitDashboard.agentActivity.toggleFailed")}
        </p>
      ) : null}
      {state ? (
        <p className="text-xs text-muted-foreground">{t(state)}</p>
      ) : null}
      {overview?.runtime && (
        <div className="space-y-1 text-xs text-muted-foreground">
          <p>
            {t("cockpitDashboard.agentActivity.runtimeWindow", {
              time:
                overview.runtime.startedAt == null
                  ? t("cockpitDashboard.metricUnavailable")
                  : time.format(Date.parse(overview.runtime.startedAt)),
              count: number.format(overview.runtime.retainedRequests),
            })}
          </p>
          {overview.runtime.sampleCapped && (
            <p>
              {t("cockpitDashboard.agentActivity.runtimeCapped", {
                limit: number.format(overview.runtime.limit),
              })}
            </p>
          )}
          {!overview.runtime.diagnosticsEnabled && (
            <p>{t("cockpitDashboard.agentActivity.diagnosticsOff")}</p>
          )}
        </div>
      )}
      <div className="grid min-w-0 gap-3 sm:grid-cols-2">
        <div className="space-y-2">
          <h5 className="text-xs font-medium">
            {t("cockpitDashboard.agentActivity.transport")}
          </h5>
          {hasTransportMetrics && subAgentCohort ? (
            <ActivityTextMetrics
              values={[
                [
                  t("cockpitDashboard.agentActivity.requests"),
                  metric(subAgentCohort.requests),
                ],
                [
                  t("cockpitDashboard.agentActivity.upstreamSuccesses"),
                  metric(subAgentCohort.upstreamSuccesses),
                ],
                [
                  t("cockpitDashboard.agentActivity.observedRateLimited"),
                  subAgentCohort.upstreamResponses != null &&
                  subAgentCohort.upstreamResponses > 0
                    ? `${number.format(subAgentCohort.upstream429s ?? 0)} / ${number.format(subAgentCohort.upstreamResponses)}`
                    : t("cockpitDashboard.metricUnavailable"),
                ],
                [
                  t("cockpitDashboard.agentActivity.capacityEvents"),
                  metric(subAgentCohort.capacityEvents),
                ],
                [
                  t("cockpitDashboard.agentActivity.queueWaitP95"),
                  subAgentCohort.queueWaitP95Ms == null
                    ? t("cockpitDashboard.metricUnavailable")
                    : t("cockpitDashboard.milliseconds", {
                        value: number.format(subAgentCohort.queueWaitP95Ms),
                      }),
                ],
                [
                  t("cockpitDashboard.agentActivity.admissionAcquisitions"),
                  metric(subAgentCohort.admissionAcquisitions),
                ],
                [
                  t("cockpitDashboard.agentActivity.admissionReacquisitions"),
                  metric(subAgentCohort.admissionReacquisitions),
                ],
              ]}
            />
          ) : (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.agentActivity.transportUnavailable")}
            </p>
          )}
        </div>
        <div className="space-y-2">
          <h5 className="text-xs font-medium">
            {t("cockpitDashboard.agentActivity.contextIntegrity")}
          </h5>
          {hasContextMetrics && contextIntegrity ? (
            <ActivityTextMetrics
              values={[
                [
                  t("cockpitDashboard.agentActivity.markedChildren"),
                  metric(contextIntegrity.markedChildren),
                ],
                [
                  t("cockpitDashboard.agentActivity.scopeObservedRequests"),
                  metric(contextIntegrity.scopeObservedRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.ownThreadRequests"),
                  metric(contextIntegrity.ownThreadRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.legacyScopeRequests"),
                  metric(contextIntegrity.legacyScopeRequests),
                ],
                [
                  t(
                    "cockpitDashboard.agentActivity.missingOrAmbiguousRequests",
                  ),
                  metric(contextIntegrity.missingOrAmbiguousRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.historyObservedRequests"),
                  metric(contextIntegrity.historyObservedRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.restoredItems"),
                  metric(contextIntegrity.restoredItems),
                ],
                [
                  t("cockpitDashboard.agentActivity.enrichedItems"),
                  metric(contextIntegrity.enrichedItems),
                ],
                [
                  t("cockpitDashboard.agentActivity.duplicateObservedRequests"),
                  metric(contextIntegrity.duplicateObservedRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.exactDuplicatesDropped"),
                  metric(contextIntegrity.exactDuplicatesDropped),
                ],
                [
                  t("cockpitDashboard.agentActivity.taskObservedRequests"),
                  metric(contextIntegrity.taskObservedRequests),
                ],
                [
                  t("cockpitDashboard.agentActivity.tasksForwarded"),
                  metric(contextIntegrity.tasksForwarded),
                ],
              ]}
            />
          ) : (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.agentActivity.contextUnavailable")}
            </p>
          )}
        </div>
      </div>
      {data && !state ? (
        <>
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.agentActivity.trust")}
          </p>
          {data.lastHookAt !== null ? (
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.agentActivity.lastHook", {
                time: time.format(data.lastHookAt * 1000),
              })}
            </p>
          ) : null}
          {observedLifecycle ? (
            <>
              <p className="text-xs text-muted-foreground">
                {t("cockpitDashboard.agentActivity.window", {
                  hours: data.windowHours,
                })}
              </p>
              <ActivityMetrics
                values={[
                  [
                    t("cockpitDashboard.agentActivity.started"),
                    data.agentsStarted,
                  ],
                  [
                    t("cockpitDashboard.agentActivity.stopped"),
                    data.agentsWithStop,
                  ],
                ]}
                format={number}
              />
              {data.recentAgents.length > 0 ? (
                <div className="space-y-1">
                  <h5 className="text-xs font-medium">
                    {t("cockpitDashboard.agentActivity.recent")}
                  </h5>
                  <ul className="divide-y divide-border text-xs">
                    {agentPages.pageItems.map((agent) => (
                      <li key={agent.id} className="space-y-1 py-2">
                        <div className="flex flex-wrap items-baseline gap-x-2">
                          {agent.role ? <span>{agent.role}</span> : null}
                          <span className="break-all font-mono text-muted-foreground">
                            {agent.id}
                          </span>
                        </div>
                        <div className="flex flex-wrap gap-x-3 text-muted-foreground">
                          <span>
                            {agent.startedAt === null
                              ? t("cockpitDashboard.agentActivity.startMissing")
                              : t("cockpitDashboard.agentActivity.startedAt", {
                                  time: time.format(agent.startedAt * 1000),
                                })}
                          </span>
                          <span>
                            {agent.stoppedAt === null
                              ? t("cockpitDashboard.agentActivity.stopMissing")
                              : t("cockpitDashboard.agentActivity.stoppedAt", {
                                  time: time.format(agent.stoppedAt * 1000),
                                })}
                          </span>
                        </div>
                      </li>
                    ))}
                  </ul>
                  <PaginationControls
                    page={agentPages.page}
                    pageCount={agentPages.pageCount}
                    range={agentPages.range}
                    onPrev={agentPages.prev}
                    onNext={agentPages.next}
                    compact
                  />
                </div>
              ) : null}
            </>
          ) : (
            <p className="text-xs text-muted-foreground">
              {t(
                data.lastHookAt === null
                  ? "cockpitDashboard.agentActivity.noEvidence"
                  : "cockpitDashboard.agentActivity.lifecycleUnobserved",
                { hours: data.windowHours },
              )}
            </p>
          )}
        </>
      ) : null}
      {children}
    </section>
  );
}

export function CodexGuidelineSignalsCard({
  activity,
}: {
  activity: CodexAgentActivityQuery;
}) {
  const { t } = useTranslation();
  const { number, time } = useActivityFormat();
  const headingId = useId();
  const { data } = activity;
  const flagPages = usePaginatedItems(data?.recentFlags ?? [], 6);
  const state = activityState(activity);
  const observedToolRequests =
    data &&
    (data.spawnCalls > 0 ||
      data.historyForkRequests > 0 ||
      data.appBuildRequests > 0 ||
      data.sharedCleanupRequests > 0 ||
      data.recentFlags.length > 0);
  const flagLabels = {
    historyFork: t("cockpitDashboard.guidelineSignals.historyFork"),
    appBuild: t("cockpitDashboard.guidelineSignals.appBuild"),
    sharedCleanup: t("cockpitDashboard.guidelineSignals.sharedCleanup"),
  };

  return (
    <section
      aria-labelledby={headingId}
      className="min-w-0 space-y-3 rounded-lg border border-border bg-card p-4"
    >
      <div className="space-y-1">
        <h4
          id={headingId}
          className="flex items-center gap-2 text-sm font-semibold"
        >
          <ListChecks
            aria-hidden="true"
            className="size-4 shrink-0 text-primary"
          />
          {t("cockpitDashboard.guidelineSignals.title")}
        </h4>
        <p className="text-xs text-muted-foreground">
          {t("cockpitDashboard.guidelineSignals.description")}
        </p>
      </div>

      {state ? (
        <p className="text-xs text-muted-foreground">{t(state)}</p>
      ) : null}
      {data && !state ? (
        observedToolRequests ? (
          <>
            <p className="text-xs text-muted-foreground">
              {t("cockpitDashboard.agentActivity.window", {
                hours: data.windowHours,
              })}
            </p>
            <ActivityMetrics
              values={[
                [
                  t("cockpitDashboard.guidelineSignals.spawnCalls"),
                  data.spawnCalls,
                ],
                [flagLabels.historyFork, data.historyForkRequests],
                [flagLabels.appBuild, data.appBuildRequests],
                [flagLabels.sharedCleanup, data.sharedCleanupRequests],
              ]}
              format={number}
            />
            {data.recentFlags.length > 0 ? (
              <div className="space-y-1">
                <h5 className="text-xs font-medium">
                  {t("cockpitDashboard.guidelineSignals.recent")}
                </h5>
                <ul className="divide-y divide-border text-xs">
                  {flagPages.pageItems.map((flag, index) => (
                    <li
                      key={`${flag.session}:${flag.at}:${flag.kind}:${index}`}
                      className="flex flex-wrap items-baseline gap-x-2 py-2"
                    >
                      <span>{flagLabels[flag.kind]}</span>
                      <span className="text-muted-foreground">
                        {time.format(flag.at * 1000)}
                      </span>
                      <span className="break-all font-mono text-muted-foreground">
                        {flag.session}
                      </span>
                    </li>
                  ))}
                </ul>
                <PaginationControls
                  page={flagPages.page}
                  pageCount={flagPages.pageCount}
                  range={flagPages.range}
                  onPrev={flagPages.prev}
                  onNext={flagPages.next}
                  compact
                />
              </div>
            ) : null}
          </>
        ) : (
          <p className="text-xs text-muted-foreground">
            {t("cockpitDashboard.guidelineSignals.toolUnobserved", {
              hours: data.windowHours,
            })}
          </p>
        )
      ) : null}
    </section>
  );
}
