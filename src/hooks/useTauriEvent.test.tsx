import { act, renderHook } from "@testing-library/react";
import { listen, type Event } from "@tauri-apps/api/event";
import { expect, it, vi } from "vitest";
import { useTauriEvent } from "./useTauriEvent";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));

it("ignores events from a disposed listener during asynchronous registration", async () => {
  const eventName = "test-event";
  const handler = vi.fn();
  const unlisten = vi.fn();
  let publish: (event: Event<unknown>) => void = () => {};
  let resolveRegistration: (off: () => void) => void = () => {};
  vi.mocked(listen).mockImplementationOnce((_event, callback) => {
    publish = callback;
    return new Promise((resolve) => {
      resolveRegistration = resolve;
    });
  });

  const { unmount } = renderHook(() => useTauriEvent(eventName, handler));
  publish({ event: eventName, id: 1, payload: "active" });
  unmount();
  publish({ event: eventName, id: 1, payload: "disposed" });
  await act(async () => resolveRegistration(unlisten));

  expect(handler.mock.calls).toEqual([["active"]]);
  expect(unlisten).toHaveBeenCalledOnce();
});
