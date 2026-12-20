import { useQuery, useMutation, useQueryClient } from "@tanstack/react-query";
import { failoverApi } from "@/lib/api/failover";
import { toast } from "sonner";
import { useTranslation } from "react-i18next";
import { extractErrorMessage } from "@/utils/errorUtils";
import { proxyKeys } from "@/lib/query/proxy";
import { refreshCodexProviderWriteViews } from "@/lib/query/orchestration";
import type { ProviderHealth } from "@/types/proxy";

const providerHealthKey = (appType: string) =>
  ["providerHealth", appType] as const;

const healthByProvider = (health: ProviderHealth[]) =>
  new Map(health.map((row) => [row.provider_id, row]));

// ========== 熔断器 Hooks ==========

/** Read one snapshot for the visible provider group. */
export function useProviderHealth(appType: string, enabled = true) {
  return useQuery({
    queryKey: providerHealthKey(appType),
    queryFn: () => failoverApi.getProviderHealth(appType),
    select: healthByProvider,
    enabled: enabled && !!appType,
    refetchInterval: 5000, // 每 5 秒刷新一次
    retry: false,
  });
}

/**
 * 重置熔断器
 *
 * 重置后后端会检查是否应该切回优先级更高的供应商，
 * 因此需要同时刷新供应商列表和代理状态。
 */
export function useResetCircuitBreaker() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: ({
      providerId,
      appType,
    }: {
      providerId: string;
      appType: string;
    }) => failoverApi.resetCircuitBreaker(providerId, appType),
    onSuccess: async (_, variables) => {
      // 刷新健康状态
      queryClient.invalidateQueries({
        queryKey: providerHealthKey(variables.appType),
      });
      // 刷新供应商列表（因为可能发生了自动恢复切换）
      if (variables.appType === "codex") {
        await refreshCodexProviderWriteViews(queryClient);
      } else {
        await queryClient.invalidateQueries({
          queryKey: ["providers", variables.appType],
        });
      }
      // 刷新代理状态（更新 active_targets）
      queryClient.invalidateQueries({
        queryKey: proxyKeys.status,
      });
    },
  });
}

/**
 * 获取熔断器配置
 */
export function useCircuitBreakerConfig() {
  return useQuery({
    queryKey: ["circuitBreakerConfig"],
    queryFn: () => failoverApi.getCircuitBreakerConfig(),
  });
}

/**
 * 更新熔断器配置
 */
export function useUpdateCircuitBreakerConfig() {
  const queryClient = useQueryClient();

  return useMutation({
    mutationFn: failoverApi.updateCircuitBreakerConfig,
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["circuitBreakerConfig"] });
    },
  });
}

/**
 * 获取熔断器统计信息
 */
export function useCircuitBreakerStats(providerId: string, appType: string) {
  return useQuery({
    queryKey: ["circuitBreakerStats", providerId, appType],
    queryFn: () => failoverApi.getCircuitBreakerStats(providerId, appType),
    enabled: !!providerId && !!appType,
    refetchInterval: 5000, // 每 5 秒刷新一次
  });
}

// ========== 故障转移队列 Hooks（新） ==========

/**
 * 获取故障转移队列
 */
export function useFailoverQueue(appType: string, enabled = true) {
  return useQuery({
    queryKey: ["failoverQueue", appType],
    queryFn: () => failoverApi.getFailoverQueue(appType),
    enabled: enabled && !!appType,
    retry: false,
  });
}

/**
 * 获取可添加到队列的供应商
 */
export function useAvailableProvidersForFailover(appType: string) {
  return useQuery({
    queryKey: ["availableProvidersForFailover", appType],
    queryFn: () => failoverApi.getAvailableProvidersForFailover(appType),
    enabled: !!appType,
    retry: false,
  });
}

function useFailoverQueueMutation(action: "add" | "remove") {
  const queryClient = useQueryClient();
  const { t } = useTranslation();
  const adding = action === "add";

  return useMutation({
    mutationKey: [adding ? "addToFailoverQueue" : "removeFromFailoverQueue"],
    scope: { id: "failoverQueue" },
    mutationFn: ({
      appType,
      providerId,
    }: {
      appType: string;
      providerId: string;
    }) =>
      adding
        ? failoverApi.addToFailoverQueue(appType, providerId)
        : failoverApi.removeFromFailoverQueue(appType, providerId),
    onError: (error) => {
      if (extractErrorMessage(error) === "failover.last_provider") {
        toast.error(
          t("proxy.failoverQueue.lastProvider", {
            defaultValue:
              "请先添加其他供应商到队列或关闭自动故障转移，再移除最后一个供应商。",
          }),
        );
        return;
      }
      toast.error(
        adding
          ? t("proxy.failoverQueue.addFailed", "添加失败")
          : t("proxy.failoverQueue.removeFailed", "移除失败"),
      );
    },
    onSuccess: async (_, variables) => {
      queryClient.invalidateQueries({
        queryKey: ["failoverQueue", variables.appType],
      });
      queryClient.invalidateQueries({
        queryKey: ["availableProvidersForFailover", variables.appType],
      });
      if (variables.appType === "codex") {
        await refreshCodexProviderWriteViews(queryClient);
      } else {
        await queryClient.invalidateQueries({
          queryKey: ["providers", variables.appType],
        });
      }
      if (adding) return;
      // 清除该供应商的健康状态缓存（退出队列后不再需要健康监控）
      queryClient.invalidateQueries({
        queryKey: providerHealthKey(variables.appType),
      });
      // 清除该供应商的熔断器统计缓存
      queryClient.invalidateQueries({
        queryKey: [
          "circuitBreakerStats",
          variables.providerId,
          variables.appType,
        ],
      });
    },
  });
}

export function useAddToFailoverQueue() {
  return useFailoverQueueMutation("add");
}

export function useRemoveFromFailoverQueue() {
  return useFailoverQueueMutation("remove");
}

// ========== 自动故障转移开关 Hooks ==========

/**
 * 获取指定应用的自动故障转移开关状态
 */
export function useAutoFailoverEnabled(appType: string, enabled = true) {
  return useQuery({
    queryKey: ["autoFailoverEnabled", appType],
    queryFn: () => failoverApi.getAutoFailoverEnabled(appType),
    enabled: enabled && !!appType,
    // 默认值为 false（与后端保持一致）
    placeholderData: false,
    retry: false,
  });
}

/**
 * 设置指定应用的自动故障转移开关状态
 */
export function useSetAutoFailoverEnabled() {
  const queryClient = useQueryClient();
  const { t } = useTranslation();

  return useMutation({
    mutationFn: ({ appType, enabled }: { appType: string; enabled: boolean }) =>
      failoverApi.setAutoFailoverEnabled(appType, enabled),

    // 乐观更新
    onMutate: async ({ appType, enabled }) => {
      await queryClient.cancelQueries({
        queryKey: ["autoFailoverEnabled", appType],
      });
      const previousValue = queryClient.getQueryData<boolean>([
        "autoFailoverEnabled",
        appType,
      ]);

      queryClient.setQueryData(["autoFailoverEnabled", appType], enabled);

      return { previousValue, appType };
    },

    onSuccess: (_data, variables) => {
      const appLabel =
        variables.appType === "claude"
          ? "Claude"
          : variables.appType === "codex"
            ? "Codex"
            : variables.appType === "grokbuild"
              ? "Grok Build"
              : "Gemini";

      toast.success(
        variables.enabled
          ? t("failover.enabled", {
              app: appLabel,
              defaultValue: `${appLabel} 故障转移已启用`,
            })
          : t("failover.disabled", {
              app: appLabel,
              defaultValue: `${appLabel} 故障转移已关闭`,
            }),
        { closeButton: true },
      );
    },

    // 错误时回滚
    onError: (error: Error, _variables, context) => {
      if (context?.previousValue !== undefined) {
        queryClient.setQueryData(
          ["autoFailoverEnabled", context.appType],
          context.previousValue,
        );
      }

      const detail =
        extractErrorMessage(error) ||
        t("common.unknown", { defaultValue: "未知错误" });
      toast.error(
        t("failover.toggleFailed", {
          detail,
          defaultValue: `操作失败: ${detail}`,
        }),
      );
    },

    onSettled: async (_, error, { appType, enabled }) => {
      await Promise.all([
        queryClient.invalidateQueries({
          queryKey: ["autoFailoverEnabled", appType],
        }),
        queryClient.invalidateQueries({
          queryKey: proxyKeys.appConfig(appType),
        }),
      ]);
      if (!enabled) return;

      // Enabling can seed the queue and switch to its first provider.
      queryClient.invalidateQueries({
        queryKey: ["failoverQueue", appType],
      });
      queryClient.invalidateQueries({
        queryKey: ["availableProvidersForFailover", appType],
      });
      queryClient.invalidateQueries({
        queryKey: proxyKeys.status,
      });

      // The provider-switched event refreshes the list after success. A failed
      // enable can still leave a provider switch or queue update to reconcile.
      if (error) {
        if (appType === "codex") {
          await refreshCodexProviderWriteViews(queryClient);
        } else {
          await queryClient.invalidateQueries({
            queryKey: ["providers", appType],
          });
        }
      }
    },
  });
}
