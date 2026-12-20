import { useCallback, useEffect, useState } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";

type PageRange = { start: number; end: number; total: number };

export interface Paginated<T> {
  pageItems: T[];
  page: number;
  pageCount: number;
  range: PageRange;
  next: () => void;
  prev: () => void;
}

export function usePaginatedItems<T>(
  items: readonly T[],
  pageSize: number,
): Paginated<T> {
  const [page, setPage] = useState(0);
  const safePageSize = Math.max(1, pageSize);
  const pageCount = Math.max(1, Math.ceil(items.length / safePageSize));

  useEffect(() => {
    if (page >= pageCount) setPage(pageCount - 1);
  }, [page, pageCount]);

  const next = useCallback(() => {
    setPage((current) => Math.min(current + 1, pageCount - 1));
  }, [pageCount]);
  const prev = useCallback(() => {
    setPage((current) => Math.max(current - 1, 0));
  }, []);

  const start = page * safePageSize;
  const pageItems = items.slice(start, start + safePageSize);
  const range = {
    start: items.length > 0 ? start + 1 : 0,
    end: start + pageItems.length,
    total: items.length,
  };

  return { pageItems, page, pageCount, range, next, prev };
}

export function PaginationControls({
  page,
  pageCount,
  range,
  onPrev,
  onNext,
  compact = false,
}: {
  page: number;
  pageCount: number;
  range: PageRange;
  onPrev: () => void;
  onNext: () => void;
  compact?: boolean;
}) {
  const { i18n, t } = useTranslation();
  if (pageCount <= 1) return null;
  const number = new Intl.NumberFormat(i18n?.resolvedLanguage);
  return (
    <div
      className={`flex items-center justify-end gap-2 ${
        compact ? "pt-1" : "pt-2"
      }`}
    >
      <span className="text-[11px] text-muted-foreground">
        {t("cockpitPagination.range", {
          start: number.format(range.start),
          end: number.format(range.end),
          total: number.format(range.total),
        })}
      </span>
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={page === 0}
        onClick={onPrev}
        aria-label={t("cockpitPagination.previous")}
      >
        <ChevronLeft className="size-3.5" aria-hidden="true" />
      </Button>
      <span className="text-[11px] tabular-nums text-muted-foreground">
        {t("cockpitPagination.page", {
          page: number.format(page + 1),
          pages: number.format(pageCount),
        })}
      </span>
      <Button
        type="button"
        size="sm"
        variant="outline"
        disabled={page >= pageCount - 1}
        onClick={onNext}
        aria-label={t("cockpitPagination.next")}
      >
        <ChevronRight className="size-3.5" aria-hidden="true" />
      </Button>
    </div>
  );
}
