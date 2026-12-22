import { PathPoint } from "@/types/people";

const PERSON_COLORS = [
  "#38bdf8",
  "#fb923c",
  "#a78bfa",
  "#4ade80",
  "#f472b6",
  "#facc15",
];
const UNKNOWN_COLOR = "#cbd5e1";

export function personColor(name: string | null | undefined): string {
  if (!name) return UNKNOWN_COLOR;
  let hash = 0;
  for (const char of name) {
    hash = (hash * 31 + char.codePointAt(0)!) >>> 0;
  }
  return PERSON_COLORS[hash % PERSON_COLORS.length];
}

export type DwellCell = { x: number; y: number; seconds: number };

export const DWELL_COLUMNS = 32;
export const DWELL_ROWS = 18;

/** Seconds spent in each cell of the picture, from paths of [point, time]. */
export function dwellCells(
  paths: { path: PathPoint[]; end: number }[],
): DwellCell[] {
  const cells = new Map<number, number>();
  for (const { path, end } of paths) {
    path.forEach(([[x, y], time], i) => {
      const seconds = (path[i + 1]?.[1] ?? end) - time;
      if (seconds <= 0) return;
      const column = Math.min(Math.floor(x * DWELL_COLUMNS), DWELL_COLUMNS - 1);
      const row = Math.min(Math.floor(y * DWELL_ROWS), DWELL_ROWS - 1);
      const cell = row * DWELL_COLUMNS + column;
      cells.set(cell, (cells.get(cell) ?? 0) + seconds);
    });
  }
  return [...cells].map(([cell, seconds]) => ({
    x: cell % DWELL_COLUMNS,
    y: Math.floor(cell / DWELL_COLUMNS),
    seconds,
  }));
}
