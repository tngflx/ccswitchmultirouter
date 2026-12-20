import {
  DndContext,
  KeyboardSensor,
  PointerSensor,
  closestCenter,
  pointerWithin,
  rectIntersection,
  useSensor,
  useSensors,
  type CollisionDetection,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  arrayMove,
  rectSortingStrategy,
  sortableKeyboardCoordinates,
  useSortable,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { GripVertical, RotateCcw } from "lucide-react";
import { useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { Button } from "@/components/ui/button";
import { cn } from "@/lib/utils";

export const COCKPIT_CARD_ORDER_KEY = "ccswitchmulti.cockpit.card-order.v1";

export interface CockpitCardItem {
  id: string;
  label: string;
  content: ReactNode;
  width?: "wide" | "full";
  placeFirstIfNew?: boolean;
  legacyIds?: readonly string[];
}

const collisionDetection: CollisionDetection = (args) => {
  if (!args.pointerCoordinates) return closestCenter(args);
  const withinPointer = pointerWithin(args);
  return withinPointer.length ? withinPointer : rectIntersection(args);
};

function readStoredOrder(items: CockpitCardItem[]) {
  const ids = items.map(({ id }) => id);
  try {
    const stored: unknown = JSON.parse(
      window.localStorage.getItem(COCKPIT_CARD_ORDER_KEY) ?? "null",
    );
    if (!Array.isArray(stored)) return ids;
    const canonicalIds = new Map(
      items.flatMap(({ id, legacyIds = [] }) =>
        [id, ...legacyIds].map((alias) => [alias, id] as const),
      ),
    );
    const valid = new Set(
      stored.flatMap((id) => {
        const canonical =
          typeof id === "string" ? canonicalIds.get(id) : undefined;
        return canonical ? [canonical] : [];
      }),
    );
    const missing = items.filter(({ id }) => !valid.has(id));
    return [
      ...missing.filter((item) => item.placeFirstIfNew).map(({ id }) => id),
      ...valid,
      ...missing.filter((item) => !item.placeFirstIfNew).map(({ id }) => id),
    ];
  } catch {
    return ids;
  }
}

function saveOrder(order: string[] | null) {
  try {
    if (order)
      window.localStorage.setItem(
        COCKPIT_CARD_ORDER_KEY,
        JSON.stringify(order),
      );
    else window.localStorage.removeItem(COCKPIT_CARD_ORDER_KEY);
  } catch {
    // A disabled storage backend still supports reordering until reload.
  }
}

function SortableCard({ item }: { item: CockpitCardItem }) {
  const { t } = useTranslation();
  const {
    attributes,
    listeners,
    setNodeRef,
    setActivatorNodeRef,
    transform,
    transition,
    isDragging,
  } = useSortable({ id: item.id });
  const style = {
    transform: CSS.Translate.toString(transform),
    transition,
  };

  return (
    <div
      ref={setNodeRef}
      style={style}
      className={cn(
        "relative flex min-w-0 items-start gap-1",
        item.width === "wide" && "xl:col-span-2",
        item.width === "full" && "col-span-full",
        isDragging && "z-10 opacity-80",
      )}
      role="listitem"
    >
      <Button
        ref={setActivatorNodeRef}
        type="button"
        variant="ghost"
        size="icon"
        className="mt-2 size-8 shrink-0 touch-none cursor-grab text-muted-foreground active:cursor-grabbing"
        aria-label={t("cockpitDashboard.moveCard", { card: item.label })}
        title={t("cockpitDashboard.moveCard", { card: item.label })}
        {...attributes}
        {...listeners}
      >
        <GripVertical className="size-4" aria-hidden="true" />
      </Button>
      <div className="min-w-0 flex-1 self-stretch [&>*]:h-full">
        {item.content}
      </div>
    </div>
  );
}

export function CockpitCardLayout({ items }: { items: CockpitCardItem[] }) {
  const { t } = useTranslation();
  const ids = items.map(({ id }) => id);
  const [order, setOrder] = useState(() => readStoredOrder(items));
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 6 } }),
    useSensor(KeyboardSensor, {
      coordinateGetter: sortableKeyboardCoordinates,
    }),
  );

  const itemsById = new Map(items.map((item) => [item.id, item]));
  const visibleItems = order.flatMap((id) => {
    const item = itemsById.get(id);
    return item?.content ? [item] : [];
  });
  const visibleIds = visibleItems.map(({ id }) => id);

  function handleDragEnd({ active, over }: DragEndEvent) {
    if (!over || active.id === over.id) return;
    const oldIndex = order.indexOf(String(active.id));
    const newIndex = order.indexOf(String(over.id));
    if (oldIndex === -1 || newIndex === -1) return;
    const next = arrayMove(order, oldIndex, newIndex);
    setOrder(next);
    saveOrder(next);
  }

  function resetOrder() {
    setOrder(ids);
    saveOrder(null);
  }

  function positionMessage(key: string, cardId: string, positionId: string) {
    return t(key, {
      card: itemsById.get(cardId)?.label,
      position: visibleIds.indexOf(positionId) + 1,
      count: visibleIds.length,
    });
  }

  return (
    <section aria-label={t("cockpitDashboard.cards")} className="space-y-3">
      <div className="flex items-center justify-end">
        <Button
          type="button"
          size="sm"
          variant="ghost"
          className="gap-1.5"
          onClick={resetOrder}
        >
          <RotateCcw className="size-3.5" aria-hidden="true" />
          {t("cockpitDashboard.resetCardOrder")}
        </Button>
      </div>
      <DndContext
        sensors={sensors}
        collisionDetection={collisionDetection}
        onDragEnd={handleDragEnd}
        accessibility={{
          screenReaderInstructions: {
            draggable: t("cockpitDashboard.cardDragInstructions"),
          },
          announcements: {
            onDragStart: ({ active }) =>
              t("cockpitDashboard.cardPickedUp", {
                card: itemsById.get(String(active.id))?.label,
              }),
            onDragOver: ({ active, over }) =>
              over
                ? positionMessage(
                    "cockpitDashboard.cardPosition",
                    String(active.id),
                    String(over.id),
                  )
                : undefined,
            onDragEnd: ({ active, over }) =>
              over
                ? positionMessage(
                    "cockpitDashboard.cardDropped",
                    String(active.id),
                    String(over.id),
                  )
                : t("cockpitDashboard.cardMoveCancelled", {
                    card: itemsById.get(String(active.id))?.label,
                  }),
            onDragCancel: ({ active }) =>
              t("cockpitDashboard.cardMoveCancelled", {
                card: itemsById.get(String(active.id))?.label,
              }),
          },
        }}
      >
        <SortableContext items={visibleIds} strategy={rectSortingStrategy}>
          <div
            className="grid items-stretch gap-3 md:grid-cols-2 xl:grid-cols-3"
            role="list"
          >
            {visibleItems.map((item) => (
              <SortableCard key={item.id} item={item} />
            ))}
          </div>
        </SortableContext>
      </DndContext>
    </section>
  );
}
