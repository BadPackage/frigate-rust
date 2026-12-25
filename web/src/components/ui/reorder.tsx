import {
  createContext,
  useContext,
  useRef,
  type ComponentProps,
  type ReactNode,
} from "react";

type Order = {
  values: string[];
  onReorder: (values: string[]) => void;
};

const OrderContext = createContext<Order | null>(null);

export function ReorderList({
  values,
  onReorder,
  children,
  className,
}: Order & {
  children: ReactNode;
  className: string;
}) {
  return (
    <OrderContext value={{ values, onReorder }}>
      <div className={className} data-reorder-list>
        {children}
      </div>
    </OrderContext>
  );
}

// Each direct child of the list represents one value. Keep the DOM stable
// during pointer capture and commit once on release.
export function ReorderHandle({
  value,
  ...props
}: ComponentProps<"button"> & { value: string }) {
  const order = useContext(OrderContext);
  const marker = useRef<Element | null>(null);
  if (!order) throw new Error("Missing reorder list");
  const { values, onReorder } = order;
  const from = values.indexOf(value);

  const move = (to: number) => {
    if (from < 0 || from === to || to < 0 || to >= values.length) return;
    const next = values.slice();
    next.splice(from, 1);
    next.splice(to, 0, value);
    onReorder(next);
  };
  const clearMarker = () => {
    marker.current?.removeAttribute("data-drop");
    marker.current = null;
  };
  return (
    <button
      {...props}
      type="button"
      aria-keyshortcuts="ArrowUp ArrowDown"
      onKeyDown={(event) => {
        if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
        event.preventDefault();
        const button = event.currentTarget;
        move(from + (event.key === "ArrowUp" ? -1 : 1));
        requestAnimationFrame(() => {
          button.focus({ preventScroll: true });
          button.scrollIntoView({ block: "nearest" });
        });
      }}
      onPointerDown={(event) => {
        if (event.button === 0 && event.isPrimary && !props.disabled)
          event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerMove={(event) => {
        if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
        const list = event.currentTarget.closest("[data-reorder-list]");
        if (!list) return;
        const rows = Array.from(list.children);
        const target = rows.findIndex(
          (row) => event.clientY <= row.getBoundingClientRect().bottom,
        );
        const to = target < 0 ? rows.length - 1 : target;
        clearMarker();
        if (to === from || !rows[to]) return;
        marker.current = rows[to];
        rows[to].setAttribute("data-drop", to < from ? "before" : "after");
        rows[to].scrollIntoView({ block: "nearest", inline: "nearest" });
      }}
      onPointerUp={(event) => {
        if (!event.currentTarget.hasPointerCapture(event.pointerId)) return;
        const list = event.currentTarget.closest("[data-reorder-list]");
        if (list && marker.current)
          move(Array.from(list.children).indexOf(marker.current));
        clearMarker();
      }}
      onLostPointerCapture={clearMarker}
      onPointerCancel={clearMarker}
    />
  );
}
