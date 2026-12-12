import { renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import type { SessionMeta } from "@/types";
import { useSessionSearch } from "./useSessionSearch";

const sessions: SessionMeta[] = [
  {
    providerId: "codex",
    sessionId: "older",
    title: "Older session",
    summary: "A short summary",
    lastActiveAt: 10,
  },
  {
    providerId: "claude",
    sessionId: "newer",
    title: "Newer session",
    summary: "A different summary",
    lastActiveAt: 20,
  },
];

describe("useSessionSearch", () => {
  it("searches session metadata within the selected provider", () => {
    const { result } = renderHook(() =>
      useSessionSearch({ sessions, providerFilter: "codex" }),
    );

    expect(result.current.search("summary")).toEqual([sessions[0]]);
    expect(result.current.search("newer")).toEqual([]);
  });

  it("returns provider-filtered sessions in recent-first order without a query", () => {
    const { result } = renderHook(() =>
      useSessionSearch({ sessions, providerFilter: "all" }),
    );

    expect(result.current.search(" ")).toEqual([sessions[1], sessions[0]]);
  });
});
