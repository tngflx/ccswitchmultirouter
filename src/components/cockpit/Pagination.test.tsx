import { fireEvent, render, screen } from "@testing-library/react";
import { I18nextProvider } from "react-i18next";
import { describe, expect, it } from "vitest";
import { createLocalizedTestI18n } from "../../../tests/utils/localizedTestI18n";
import { PaginationControls, usePaginatedItems } from "./Pagination";

function Harness() {
  const pages = usePaginatedItems(
    Array.from({ length: 20 }, (_, index) => index),
    5,
  );
  return (
    <div>
      <div data-testid="items">{pages.pageItems.join(",")}</div>
      <PaginationControls
        page={pages.page}
        pageCount={pages.pageCount}
        range={pages.range}
        onPrev={pages.prev}
        onNext={pages.next}
      />
    </div>
  );
}

describe("Cockpit pagination", () => {
  it.each([
    ["en", "Previous page", "Next page", "1–5 / 20", "6–10 / 20", "2 / 4"],
    [
      "ja",
      "前のページ",
      "次のページ",
      "20 件中 1–5 件",
      "20 件中 6–10 件",
      "4 ページ中 2 ページ目",
    ],
    [
      "zh",
      "上一页",
      "下一页",
      "第 1–5 项，共 20 项",
      "第 6–10 项，共 20 项",
      "第 2 页，共 4 页",
    ],
    [
      "zh-TW",
      "上一頁",
      "下一頁",
      "第 1–5 項，共 20 項",
      "第 6–10 項，共 20 項",
      "第 2 頁，共 4 頁",
    ],
  ])(
    "renders and navigates with the %s locale",
    async (language, previous, next, firstRange, secondRange, secondPage) => {
      const locale = await createLocalizedTestI18n(language);
      render(
        <I18nextProvider i18n={locale}>
          <Harness />
        </I18nextProvider>,
      );

      expect(screen.getByTestId("items")).toHaveTextContent("0,1,2,3,4");
      expect(screen.getByText(firstRange)).toBeVisible();

      fireEvent.click(screen.getByRole("button", { name: next }));
      expect(screen.getByTestId("items")).toHaveTextContent("5,6,7,8,9");
      expect(screen.getByText(secondRange)).toBeVisible();
      expect(screen.getByText(secondPage)).toBeVisible();

      fireEvent.click(screen.getByRole("button", { name: previous }));
      expect(screen.getByTestId("items")).toHaveTextContent("0,1,2,3,4");
    },
  );
});
