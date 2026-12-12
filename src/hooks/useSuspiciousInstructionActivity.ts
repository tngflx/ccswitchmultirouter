import { useEffect, useSyncExternalStore } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { SuspiciousInstructionActivity } from "@/types/proxy";

const EVENT_NAME = "suspicious-instruction-activity";
const MAX_ACTIVITY_ITEMS = 50;

let snapshot: SuspiciousInstructionActivity[] = [];
const subscribers = new Set<() => void>();

function isActivity(value: unknown): value is SuspiciousInstructionActivity {
  if (!value || typeof value !== "object") return false;
  const activity = value as Partial<SuspiciousInstructionActivity>;
  return (
    typeof activity.timestamp === "string" &&
    typeof activity.providerId === "string" &&
    typeof activity.model === "string" &&
    Number.isSafeInteger(activity.flags) &&
    (activity.flags ?? -1) > 0
  );
}

function publish(activity: SuspiciousInstructionActivity) {
  snapshot = [activity, ...snapshot].slice(0, MAX_ACTIVITY_ITEMS);
  subscribers.forEach((subscriber) => subscriber());
}

function subscribe(subscriber: () => void) {
  subscribers.add(subscriber);
  return () => subscribers.delete(subscriber);
}

function getSnapshot() {
  return snapshot;
}

/** Live, bounded feed of sanitized instruction-tripwire hits. */
export function useSuspiciousInstructionActivity(): SuspiciousInstructionActivity[] {
  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;

    void listen<unknown>(EVENT_NAME, ({ payload }) => {
      if (!disposed && isActivity(payload)) publish(payload);
    })
      .then((off) => {
        if (disposed) {
          off();
        } else {
          unlisten = off;
        }
      })
      .catch((error) => {
        console.debug(
          "[suspicious-instruction-activity] Failed to subscribe",
          error,
        );
      });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
