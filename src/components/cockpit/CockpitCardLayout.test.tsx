import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  COCKPIT_CARD_ORDER_KEY,
  CockpitCardLayout,
  type CockpitCardItem,
} from "./CockpitCardLayout";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, values?: { card?: string }) =>
      key === "cockpitDashboard.moveCard" ? `Move ${values?.card}` : key,
  }),
}));

const cards: CockpitCardItem[] = [
  { id: "throughput", label: "Throughput", content: <h4>Throughput</h4> },
  { id: "effort", label: "Effort", content: <h4>Effort</h4>, width: "full" },
  { id: "findings", label: "Findings", content: <h4>Findings</h4> },
];

function cardNames() {
  const layout = within(
    screen.getByRole("region", { name: "cockpitDashboard.cards" }),
  );
  return layout
    .getAllByRole("listitem")
    .map((card) => within(card).getByRole("heading").textContent);
}

describe("Cockpit card layout", () => {
  afterEach(() => {
    localStorage.removeItem(COCKPIT_CARD_ORDER_KEY);
    vi.restoreAllMocks();
  });

  it("keeps saved positions for cards that are temporarily unavailable and resets to the default order", () => {
    localStorage.setItem(
      COCKPIT_CARD_ORDER_KEY,
      JSON.stringify(["findings", "effort", "findings", "retired-card", null]),
    );
    const view = render(
      <CockpitCardLayout
        items={cards.map((card) =>
          card.id === "effort" ? { ...card, content: null } : card,
        )}
      />,
    );
    expect(cardNames()).toEqual(["Findings", "Throughput"]);

    view.rerender(<CockpitCardLayout items={cards} />);
    expect(cardNames()).toEqual(["Findings", "Effort", "Throughput"]);
    fireEvent.click(
      screen.getByRole("button", { name: "cockpitDashboard.resetCardOrder" }),
    );
    expect(cardNames()).toEqual(["Throughput", "Effort", "Findings"]);
    expect(localStorage.getItem(COCKPIT_CARD_ORDER_KEY)).toBeNull();
  });

  it("maps merged card aliases to one group at the first saved position", () => {
    localStorage.setItem(
      COCKPIT_CARD_ORDER_KEY,
      JSON.stringify([
        "timeline",
        "openai-status",
        "request-log",
        "requests",
        "responses-contract",
        "throughput",
      ]),
    );
    render(
      <CockpitCardLayout
        items={[
          {
            id: "throughput",
            label: "Throughput",
            content: <h4>Throughput</h4>,
          },
          {
            id: "request-log",
            legacyIds: ["timeline", "requests"],
            label: "Requests",
            content: <h4>Requests</h4>,
          },
          {
            id: "codex-compatibility",
            legacyIds: ["openai-status", "responses-contract"],
            label: "Compatibility",
            content: <h4>Compatibility</h4>,
          },
        ]}
      />,
    );
    expect(cardNames()).toEqual(["Requests", "Compatibility", "Throughput"]);
  });

  it("allows moving a focused card with the keyboard and keeps the result on remount", async () => {
    const originalMeasure = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(
      function (this: HTMLElement) {
        if (this.getAttribute("role") !== "listitem" || !this.parentElement) {
          return originalMeasure.call(this);
        }
        const index = Array.from(this.parentElement.children).indexOf(this);
        return new DOMRect(12, 12 + index * 80, 300, 72);
      },
    );

    const view = render(<CockpitCardLayout items={cards} />);
    const handle = screen.getByRole("button", { name: "Move Throughput" });
    handle.focus();
    fireEvent.keyDown(handle, { key: " ", code: "Space" });
    expect(handle).toHaveAttribute("aria-pressed", "true");
    // dnd-kit attaches the native move listener in the next turn.
    await act(async () => {
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
    });
    fireEvent.keyDown(handle, { key: "ArrowDown", code: "ArrowDown" });
    fireEvent.keyDown(handle, { key: " ", code: "Space" });

    expect(cardNames()).toEqual(["Effort", "Throughput", "Findings"]);
    view.unmount();
    render(<CockpitCardLayout items={cards} />);
    expect(cardNames()).toEqual(["Effort", "Throughput", "Findings"]);
  });
});
