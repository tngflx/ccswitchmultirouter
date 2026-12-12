import { Children, cloneElement } from "react";
import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { RequestDetailPanel } from "@/components/usage/RequestDetailPanel";
import { RequestLogTable } from "@/components/usage/RequestLogTable";
import type { RequestLog, UsageRangeSelection } from "@/types/usage";

const useRequestLogsMock = vi.hoisted(() => vi.fn());
const useRequestDetailMock = vi.hoisted(() => vi.fn());

const routedRequest = {
  requestId: "routed-request",
  providerId: "sample-provider",
  providerName: "Sample provider",
  appType: "codex",
  model: "vendor/recorded-model",
  requestModel: "route-client-alias",
  pricingModel: "vendor/pricing-id",
  costMultiplier: "1",
  inputTokens: 1,
  outputTokens: 2,
  cacheReadTokens: 0,
  cacheCreationTokens: 0,
  inputCostUsd: "0.01",
  outputCostUsd: "0.02",
  cacheReadCostUsd: "0",
  cacheCreationCostUsd: "0",
  totalCostUsd: "0.03",
  isStreaming: false,
  latencyMs: 100,
  statusCode: 200,
  createdAt: 1_710_000_000,
  dataSource: "proxy",
} satisfies RequestLog;

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (
      key: string,
      options?: {
        defaultValue?: string;
      },
    ) => options?.defaultValue ?? key,
    i18n: {
      resolvedLanguage: "en",
      language: "en",
    },
  }),
}));

vi.mock("@/lib/query/usage", () => ({
  useRequestLogs: (args: unknown) => useRequestLogsMock(args),
  useRequestDetail: (id: string) => useRequestDetailMock(id),
}));

vi.mock("@/components/ui/dialog", () => ({
  Dialog: ({ children }: any) => <>{children}</>,
  DialogContent: ({ children }: any) => <div>{children}</div>,
  DialogHeader: ({ children }: any) => <div>{children}</div>,
  DialogTitle: ({ children }: any) => <h2>{children}</h2>,
}));

vi.mock("@/components/ui/button", () => ({
  Button: ({ children, ...props }: any) => (
    <button {...props}>{children}</button>
  ),
}));

vi.mock("@/components/ui/input", () => ({
  Input: (props: any) => <input {...props} />,
}));

vi.mock("@/components/ui/select", () => ({
  Select: ({ children, onValueChange }: any) => (
    <div>
      {Children.map(children, (child) =>
        cloneElement(child, { onValueChange }),
      )}
    </div>
  ),
  SelectTrigger: ({
    children,
    onValueChange: _onValueChange,
    ...props
  }: any) => (
    <button type="button" {...props}>
      {children}
    </button>
  ),
  SelectValue: ({ placeholder }: any) => <span>{placeholder ?? null}</span>,
  SelectContent: ({ children, onValueChange }: any) => (
    <div>
      {Children.map(children, (child) =>
        cloneElement(child, { onValueChange }),
      )}
    </div>
  ),
  SelectItem: ({ value, children, onValueChange }: any) => (
    <button type="button" onClick={() => onValueChange(value)}>
      {children}
    </button>
  ),
}));

vi.mock("@/components/ui/table", () => ({
  Table: ({ children }: any) => <table>{children}</table>,
  TableBody: ({ children }: any) => <tbody>{children}</tbody>,
  TableCell: ({ children, ...props }: any) => <td {...props}>{children}</td>,
  TableHead: ({ children, ...props }: any) => <th {...props}>{children}</th>,
  TableHeader: ({ children }: any) => <thead>{children}</thead>,
  TableRow: ({ children }: any) => <tr>{children}</tr>,
}));

describe("RequestLogTable", () => {
  beforeEach(() => {
    useRequestLogsMock.mockReset();
    useRequestLogsMock.mockImplementation(
      ({ page = 0, pageSize = 20 }: { page?: number; pageSize?: number }) => ({
        data: {
          data: [],
          total: 120,
          page,
          pageSize,
        },
        isLoading: false,
      }),
    );
  });

  it("shows the recorded model first and labels only a distinct client request", () => {
    const sessionModel = "session-recorded-model";
    useRequestLogsMock.mockReturnValue({
      data: {
        data: [
          routedRequest,
          {
            ...routedRequest,
            requestId: "session-request",
            model: sessionModel,
            requestModel: sessionModel,
            dataSource: "codex_session",
          },
        ],
        total: 2,
        page: 0,
        pageSize: 20,
      },
      isLoading: false,
    });

    render(
      <RequestLogTable
        range={{ preset: "today" }}
        rangeLabel="Today"
        refreshIntervalMs={0}
      />,
    );

    expect(
      screen.getByRole("columnheader", { name: "usage.recordedModel" }),
    ).toBeInTheDocument();
    const routedModelCell = screen.getByRole("cell", {
      name: "vendor/recorded-model usage.requestModel: route-client-alias",
    });
    expect(
      within(routedModelCell).getByTitle(routedRequest.model),
    ).toHaveTextContent(routedRequest.model);
    expect(
      within(routedModelCell).getByTitle(routedRequest.requestModel),
    ).toHaveTextContent("usage.requestModel: route-client-alias");
    expect(
      screen.getByRole("cell", { name: sessionModel }),
    ).toBeInTheDocument();
  });

  it("keeps the recorded, client-requested, and pricing models separate in details", () => {
    useRequestDetailMock.mockReturnValue({
      data: routedRequest,
      isLoading: false,
    });

    render(
      <RequestDetailPanel
        requestId={routedRequest.requestId}
        onClose={vi.fn()}
      />,
    );

    expect(
      screen.getByText("usage.recordedModel").nextElementSibling,
    ).toHaveTextContent(routedRequest.model);
    expect(
      screen.getByText("usage.requestModel").nextElementSibling,
    ).toHaveTextContent(routedRequest.requestModel);
    expect(
      screen.getByText("usage.pricingModel").nextElementSibling,
    ).toHaveTextContent(routedRequest.pricingModel);
  });

  it("shows missing usage for a successful request while preserving measured zeroes", () => {
    const zeroUsageRequest = {
      ...routedRequest,
      requestId: "measured-zero",
      model: "zero-model",
      requestModel: "zero-model",
      inputTokens: 0,
      outputTokens: 0,
      totalCostUsd: "0",
    };
    useRequestLogsMock.mockReturnValue({
      data: {
        data: [
          {
            ...zeroUsageRequest,
            requestId: "unknown-usage",
            model: "completed-model",
            requestModel: "completed-model",
            usageUnavailable: true,
            firstTokenMs: 200,
            latencyMs: 900,
          },
          zeroUsageRequest,
        ],
        total: 2,
        page: 0,
        pageSize: 20,
      },
      isLoading: false,
    });

    render(
      <RequestLogTable
        range={{ preset: "today" }}
        rangeLabel="Today"
        refreshIntervalMs={0}
      />,
    );

    const completedRow = within(
      screen.getByRole("row", { name: /completed-model/ }),
    );
    expect(completedRow.getByText("usage.unavailable")).toBeVisible();
    expect(
      completedRow.getAllByRole("cell", { name: "usage.unavailable" }),
    ).toHaveLength(3);
    expect(completedRow.getAllByText("—")).toHaveLength(2);
    expect(completedRow.getByRole("cell", { name: "200" })).toBeVisible();
    expect(completedRow.getByText("0.9s", { exact: false })).toBeVisible();
    expect(completedRow.getByText("/0.2s")).toBeVisible();
    const measuredRow = within(screen.getByRole("row", { name: /zero-model/ }));
    expect(measuredRow.getAllByRole("cell", { name: "0" })).toHaveLength(2);
    expect(measuredRow.queryByText("usage.unavailable")).toBeNull();
  });

  it("shows unavailable token and cost values alongside recorded request details", () => {
    useRequestDetailMock.mockReturnValue({
      data: { ...routedRequest, usageUnavailable: true, costMultiplier: "2" },
      isLoading: false,
    });

    render(
      <RequestDetailPanel
        requestId={routedRequest.requestId}
        onClose={vi.fn()}
      />,
    );

    expect(screen.getByText("usage.unavailable")).toBeVisible();
    expect(screen.getAllByText("—")).toHaveLength(10);
    expect(screen.queryByText("×2")).toBeNull();
    expect(screen.getByText("200")).toBeVisible();
    expect(screen.getByText("100ms")).toBeVisible();
  });

  it("resets pagination when the dashboard range changes", async () => {
    const initialRange: UsageRangeSelection = { preset: "today" };
    const nextRange: UsageRangeSelection = {
      preset: "custom",
      customStartDate: 1_710_000_000,
      customEndDate: 1_710_086_400,
    };

    const { rerender } = render(
      <RequestLogTable
        range={initialRange}
        rangeLabel="Today"
        appType="all"
        refreshIntervalMs={0}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "2" }));

    await waitFor(() => {
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          page: 1,
          range: initialRange,
        }),
      );
    });

    rerender(
      <RequestLogTable
        range={nextRange}
        rangeLabel="Custom"
        appType="all"
        refreshIntervalMs={0}
      />,
    );

    await waitFor(() => {
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          page: 0,
          range: nextRange,
        }),
      );
    });
  });

  it("resets pagination when the dashboard app filter changes", async () => {
    const range: UsageRangeSelection = { preset: "today" };
    const { rerender } = render(
      <RequestLogTable
        range={range}
        rangeLabel="Today"
        appType="all"
        refreshIntervalMs={0}
      />,
    );

    fireEvent.click(screen.getByRole("button", { name: "2" }));

    await waitFor(() => {
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          page: 1,
          range,
        }),
      );
    });

    rerender(
      <RequestLogTable
        range={range}
        rangeLabel="Today"
        appType="claude"
        refreshIntervalMs={0}
      />,
    );

    await waitFor(() => {
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          page: 0,
          range,
        }),
      );
    });
  });

  it("sends the other status group to the request log query", async () => {
    const range: UsageRangeSelection = { preset: "today" };

    render(
      <RequestLogTable
        range={range}
        rangeLabel="Today"
        appType="all"
        refreshIntervalMs={0}
      />,
    );

    fireEvent.click(
      screen.getByRole("button", { name: "usage.otherStatusCodes" }),
    );

    await waitFor(() => {
      expect(useRequestLogsMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          filters: expect.objectContaining({
            statusCode: undefined,
            statusGroup: "other",
          }),
        }),
      );
    });
  });
});
