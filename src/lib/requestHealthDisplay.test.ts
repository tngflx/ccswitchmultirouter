import { describe, expect, it } from "vitest";

import {
  isRequestHealthOverviewFresh,
  REQUEST_HEALTH_OVERVIEW_MAX_AGE_MS,
} from "./requestHealthDisplay";

const nowMs = Date.parse("2026-12-07T02:00:00Z");

describe("isRequestHealthOverviewFresh", () => {
  it("accepts a recent capture", () => {
    expect(
      isRequestHealthOverviewFresh(
        "2026-12-07T01:59:30Z",
        nowMs,
        REQUEST_HEALTH_OVERVIEW_MAX_AGE_MS,
      ),
    ).toBe(true);
  });

  it("rejects a capture whose triage window would exclude newer findings", () => {
    expect(
      isRequestHealthOverviewFresh(
        "2026-12-06T01:00:00Z",
        nowMs,
        REQUEST_HEALTH_OVERVIEW_MAX_AGE_MS,
      ),
    ).toBe(false);
  });

  it("rejects missing, malformed and future captures", () => {
    expect(isRequestHealthOverviewFresh(undefined, nowMs)).toBe(false);
    expect(isRequestHealthOverviewFresh("not-a-date", nowMs)).toBe(false);
    expect(isRequestHealthOverviewFresh("2026-12-07T03:00:00Z", nowMs)).toBe(
      false,
    );
  });
});
