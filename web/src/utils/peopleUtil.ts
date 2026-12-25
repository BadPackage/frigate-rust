import type { Event } from "@/types/event";
import type { PathPoint } from "@/types/people";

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

export const HEAT_COLUMNS = 96;
export const HEAT_ROWS = 54;
const WALKING_SECONDS = 5;
const BLUR_RADIUS = 2;

/**
 * How much time was spent around each cell of the picture, 0 to 1 on a log
 * scale so hours in bed do not hide the way to the door.
 */
export function heatmap(
  paths: { path: PathPoint[]; end: number }[],
): Float32Array {
  let cells = new Float32Array(HEAT_COLUMNS * HEAT_ROWS);
  const add = (x: number, y: number, seconds: number) => {
    const column = Math.min(
      Math.max(Math.floor(x * HEAT_COLUMNS), 0),
      HEAT_COLUMNS - 1,
    );
    const row = Math.min(Math.max(Math.floor(y * HEAT_ROWS), 0), HEAT_ROWS - 1);
    cells[row * HEAT_COLUMNS + column] += seconds;
  };

  for (const { path, end } of paths) {
    path.forEach(([[x, y], time], i) => {
      const next = path[i + 1];
      const seconds = (next?.[1] ?? end) - time;
      if (seconds <= 0) return;
      if (!next || seconds > WALKING_SECONDS) {
        add(x, y, seconds);
        return;
      }
      const [nextX, nextY] = next[0];
      const steps =
        Math.ceil(
          Math.hypot((nextX - x) * HEAT_COLUMNS, (nextY - y) * HEAT_ROWS),
        ) || 1;
      for (let step = 0; step < steps; step++) {
        const at = step / steps;
        add(x + (nextX - x) * at, y + (nextY - y) * at, seconds / steps);
      }
    });
  }

  for (let pass = 0; pass < 2; pass++) {
    cells = blur(blur(cells, 1, 0), 0, 1);
  }
  const most = Math.log1p(cells.reduce((a, b) => Math.max(a, b), 0));
  return most > 0 ? cells.map((value) => Math.log1p(value) / most) : cells;
}

function blur(cells: Float32Array, dx: number, dy: number) {
  const result = new Float32Array(cells.length);
  for (let y = 0; y < HEAT_ROWS; y++) {
    for (let x = 0; x < HEAT_COLUMNS; x++) {
      let sum = 0;
      for (let k = -BLUR_RADIUS; k <= BLUR_RADIUS; k++) {
        const column = x + k * dx;
        const row = y + k * dy;
        if (column < 0 || column >= HEAT_COLUMNS || row < 0 || row >= HEAT_ROWS)
          continue;
        sum += cells[row * HEAT_COLUMNS + column];
      }
      result[y * HEAT_COLUMNS + x] = sum / (2 * BLUR_RADIUS + 1);
    }
  }
  return result;
}

const median = (values: number[]) =>
  values.sort((a, b) => a - b)[Math.floor(values.length / 2)];

/** Drops the spikes a box makes when it briefly changes height, then rounds corners. */
export function smoothPath(path: PathPoint[]): PathPoint[] {
  let points = path.map((point, i): PathPoint => {
    const around = path.slice(Math.max(i - 1, 0), i + 2);
    if (around.length < 3) return point;
    return [
      [median(around.map(([p]) => p[0])), median(around.map(([p]) => p[1]))],
      point[1],
    ];
  });
  for (let pass = 0; pass < 2 && points.length > 2; pass++) {
    const cut: PathPoint[] = [points[0]];
    for (let i = 0; i < points.length - 1; i++) {
      const [[[ax, ay], at], [[bx, by], bt]] = [points[i], points[i + 1]];
      for (const share of [0.25, 0.75]) {
        cut.push([
          [ax + (bx - ax) * share, ay + (by - ay) * share],
          at + (bt - at) * share,
        ]);
      }
    }
    cut.push(points[points.length - 1]);
    points = cut;
  }
  return points;
}

export type PersonVisit = {
  id: string;
  name: string | undefined;
  start: number;
  end: number;
  score: number | undefined;
  paths: { path: PathPoint[]; end: number }[];
};

const SAME_VISIT_SECONDS = 300;

/**
 * The tracker splits one stay into several events, so join them again. Nothing
 * says two unknown people are the same, so those stay separate.
 */
export function mergeVisits(events: Event[], now: number): PersonVisit[] {
  const visits: PersonVisit[] = [];
  const latest = new Map<string, PersonVisit>();
  for (const event of [...events].sort((a, b) => a.start_time - b.start_time)) {
    const name = event.sub_label || undefined;
    const end = event.end_time ?? now;
    const path = (event.data.path_data ?? []) as PathPoint[];
    const score = name ? event.data.sub_label_score : undefined;
    const visit = name ? latest.get(name) : undefined;
    if (visit && event.start_time - visit.end <= SAME_VISIT_SECONDS) {
      visit.end = Math.max(visit.end, end);
      visit.paths.push({ path, end });
      if (score != null) visit.score = Math.max(visit.score ?? 0, score);
      continue;
    }
    const started = {
      id: event.id,
      name,
      start: event.start_time,
      end,
      score,
      paths: [{ path, end }],
    };
    if (name) latest.set(name, started);
    visits.push(started);
  }
  return visits.reverse();
}
