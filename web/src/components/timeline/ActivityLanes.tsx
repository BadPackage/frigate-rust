import { useResizeObserver } from "@/hooks/resize-observer";
import { resolveCameraName } from "@/hooks/use-camera-friendly-name";
import { use24HourTime, useTimezone } from "@/hooks/use-date-utils";
import { useDateLocale } from "@/hooks/use-date-locale";
import { cn } from "@/lib/utils";
import { FrigateConfig } from "@/types/frigateConfig";
import { MotionData, ReviewSegment } from "@/types/review";
import { formatUnixTimestampToDateTime } from "@/utils/dateUtil";
import { useCallback, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuPlay } from "react-icons/lu";
import useSWR from "swr";

type ActivityLanesProps = {
  cameras: string[];
  timeRange: { after: number; before: number };
  playhead?: number;
  activeCamera?: string;
  dense?: boolean;
  className?: string;
  onSelect: (camera: string, time: number) => void;
};

const TICK_STEPS = [0.25, 0.5, 1, 2, 3, 4, 6, 12].map((h) => h * 3600);

export default function ActivityLanes({
  cameras,
  timeRange,
  playhead,
  activeCamera,
  dense = false,
  className,
  onSelect,
}: ActivityLanesProps) {
  const { t } = useTranslation(["views/events"]);
  const { data: config } = useSWR<FrigateConfig>("config");
  const timezone = useTimezone(config);
  const hour24 = use24HourTime(config);
  const locale = useDateLocale();

  const { after, before } = timeRange;
  const span = Math.max(before - after, 60);
  const scale = Math.max(60, Math.round(span / 480 / 60) * 60);
  const camerasParam = cameras.join(",");

  const { data: motion } = useSWR<MotionData[]>(
    cameras.length
      ? [
          "review/activity/motion",
          { after, before, scale, cameras: camerasParam },
        ]
      : null,
  );
  const { data: reviews } = useSWR<ReviewSegment[]>(
    cameras.length
      ? ["review", { after, before, cameras: camerasParam }]
      : null,
  );

  const lanes = useMemo(() => {
    const byCamera: Record<
      string,
      { motion: [number, number][]; reviews: ReviewSegment[] }
    > = {};
    cameras.forEach((cam) => (byCamera[cam] = { motion: [], reviews: [] }));

    const peak: Record<string, number> = {};
    (motion ?? []).forEach((m) => {
      if (!m.motion) return;
      m.camera.split(",").forEach((raw) => {
        const cam = raw.trim();
        if (!byCamera[cam]) return;
        byCamera[cam].motion.push([m.start_time, m.motion!]);
        peak[cam] = Math.max(peak[cam] ?? 0, m.motion!);
      });
    });
    Object.entries(byCamera).forEach(([cam, lane]) => {
      const max = peak[cam] || 1;
      lane.motion = lane.motion.map(([ts, v]) => [
        ts,
        Math.max(0.12, Math.sqrt(v / max)),
      ]);
    });

    (reviews ?? []).forEach((r) => {
      if (r.severity !== "significant_motion" && byCamera[r.camera]) {
        byCamera[r.camera].reviews.push(r);
      }
    });
    return byCamera;
  }, [cameras, motion, reviews]);

  const trackRef = useRef<HTMLDivElement>(null);
  const [{ width: trackWidth }] = useResizeObserver(trackRef);

  const format = useCallback(
    (ts: number, withMinutes: boolean) =>
      formatUnixTimestampToDateTime(ts, {
        timezone,
        locale,
        date_format: hour24 ? "HH:mm" : withMinutes ? "h:mm a" : "h a",
      }),
    [timezone, locale, hour24],
  );

  const ticks = useMemo(() => {
    const maxTicks = Math.max(2, Math.floor((trackWidth || 600) / 72));
    const step =
      TICK_STEPS.find((s) => span / s <= maxTicks) ?? TICK_STEPS.at(-1)!;
    const result: number[] = [];
    for (
      let ts = Math.ceil(after / step) * step;
      ts < before - span * 0.03;
      ts += step
    ) {
      result.push(ts);
    }
    return { list: result, minutes: step < 3600 };
  }, [after, before, span, trackWidth]);

  const pct = useCallback(
    (ts: number) => `${(((ts - after) / span) * 100).toFixed(3)}%`,
    [after, span],
  );

  const [hover, setHover] = useState<{ time: number; camera?: string }>();

  const timeAt = useCallback(
    (clientX: number) => {
      const rect = trackRef.current?.getBoundingClientRect();
      if (!rect || rect.width === 0) return undefined;
      const ratio = Math.min(
        1,
        Math.max(0, (clientX - rect.left) / rect.width),
      );
      return Math.min(after + ratio * span, Date.now() / 1000 - 10);
    },
    [after, span],
  );

  const laneHeight = dense ? "h-5" : "h-7";

  return (
    <div
      className={cn("flex min-w-0 flex-col gap-1 select-none", className)}
      onMouseLeave={() => setHover(undefined)}
    >
      <div className="flex">
        <div className={cn("shrink-0", dense ? "w-16" : "w-28")} />
        <div className="relative h-4 min-w-0 flex-1">
          {ticks.list.map((ts) => (
            <span
              key={ts}
              className="absolute -translate-x-1/2 text-[10px] whitespace-nowrap text-muted-foreground tabular-nums"
              style={{ left: pct(ts) }}
            >
              {format(ts, ticks.minutes)}
            </span>
          ))}
        </div>
      </div>
      <div className="flex">
        <div
          className={cn(
            "flex shrink-0 flex-col gap-1 pr-2",
            dense ? "w-16" : "w-28",
          )}
        >
          {cameras.map((cam) => (
            <div
              key={cam}
              className={cn(
                "flex items-center truncate text-xs smart-capitalize",
                laneHeight,
                cam === activeCamera
                  ? "font-semibold text-primary"
                  : "text-muted-foreground",
              )}
            >
              <span className="truncate">{resolveCameraName(config, cam)}</span>
            </div>
          ))}
        </div>
        <div
          ref={trackRef}
          className="relative flex min-w-0 flex-1 flex-col gap-1"
          onMouseMove={(e) => {
            const time = timeAt(e.clientX);
            if (time !== undefined) setHover((h) => ({ ...h, time }));
          }}
        >
          {ticks.list.map((ts) => (
            <div
              key={ts}
              className="pointer-events-none absolute inset-y-0 w-px bg-secondary-highlight/70"
              style={{ left: pct(ts) }}
            />
          ))}
          {cameras.map((cam) => (
            <button
              key={cam}
              type="button"
              aria-label={t("lanes.play", {
                camera: resolveCameraName(config, cam),
              })}
              className={cn(
                "group/lane relative w-full cursor-pointer overflow-hidden rounded-md bg-secondary/70 transition-colors hover:bg-secondary focus-visible:ring-2 focus-visible:ring-selected focus-visible:outline-none",
                laneHeight,
                cam === activeCamera && "ring-1 ring-selected/60",
              )}
              onMouseEnter={() =>
                setHover((h) => ({ time: h?.time ?? 0, camera: cam }))
              }
              onClick={(e) => {
                const time =
                  e.detail === 0
                    ? (playhead ?? before - 60)
                    : timeAt(e.clientX);
                if (time !== undefined) onSelect(cam, time);
              }}
            >
              <svg
                className="absolute inset-0 size-full text-muted-foreground/35"
                viewBox="0 0 1000 100"
                preserveAspectRatio="none"
                aria-hidden
              >
                {lanes[cam]?.motion.map(([ts, v]) => (
                  <rect
                    key={ts}
                    x={((ts - after) / span) * 1000}
                    width={Math.max((scale / span) * 1000, 1)}
                    y={100 - v * 100}
                    height={v * 100}
                    fill="currentColor"
                  />
                ))}
              </svg>
              {lanes[cam]?.reviews.map((r) => {
                const end = r.end_time ?? before;
                return (
                  <span
                    key={r.id}
                    className={cn(
                      "absolute inset-y-1 min-w-[3px] rounded-[3px]",
                      r.severity === "alert"
                        ? "bg-severity_alert"
                        : "bg-severity_detection",
                      r.has_been_reviewed && "opacity-45",
                    )}
                    style={{
                      left: pct(Math.max(r.start_time, after)),
                      width: `${(((Math.min(end, before) - Math.max(r.start_time, after)) / span) * 100).toFixed(3)}%`,
                    }}
                  />
                );
              })}
            </button>
          ))}
          {playhead !== undefined &&
            playhead >= after &&
            playhead <= before && (
              <div
                className="pointer-events-none absolute -inset-y-1 z-10 w-0.5 -translate-x-1/2 rounded-full bg-selected shadow-[0_0_0_2px_hsl(var(--background))]"
                style={{ left: pct(playhead) }}
              />
            )}
          {hover?.time ? (
            <div
              className="pointer-events-none absolute -inset-y-1 z-20 w-px bg-primary/70"
              style={{ left: pct(hover.time) }}
            >
              <span className="absolute -top-6 left-1/2 flex -translate-x-1/2 items-center gap-1 rounded-md bg-primary px-1.5 py-0.5 text-[11px] font-medium whitespace-nowrap text-primary-foreground tabular-nums shadow-md">
                <LuPlay className="size-3" />
                {format(hover.time, true)}
              </span>
            </div>
          ) : null}
        </div>
      </div>
    </div>
  );
}
