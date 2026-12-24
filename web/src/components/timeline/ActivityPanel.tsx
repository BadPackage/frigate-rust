import ActivityLanes from "@/components/timeline/ActivityLanes";
import { Button } from "@/components/ui/button";
import { useUserPersistence } from "@/hooks/use-user-persistence";
import { cn } from "@/lib/utils";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { LuChevronDown, LuPlay } from "react-icons/lu";

type ActivityPanelProps = {
  cameras: string[];
  timeRange: { after: number; before: number };
  playhead?: number;
  activeCamera?: string;
  dense?: boolean;
  className?: string;
  onSelect: (camera: string, time: number) => void;
};

function timeOfDay(value: string, before: number, after: number) {
  const [hours, minutes] = value.split(":").map(Number);
  if (Number.isNaN(hours) || Number.isNaN(minutes)) return undefined;
  const date = new Date(Math.min(before, Date.now() / 1000) * 1000);
  date.setHours(hours, minutes, 0, 0);
  let ts = date.getTime() / 1000;
  if (ts > before) ts -= 86400;
  return Math.max(ts, after);
}

export default function ActivityPanel({
  cameras,
  timeRange,
  playhead,
  activeCamera,
  dense,
  className,
  onSelect,
}: ActivityPanelProps) {
  const { t } = useTranslation(["views/events"]);
  const [open, setOpen] = useUserPersistence("activity-lanes-open", true);
  const [jumpTime, setJumpTime] = useState("");

  if (cameras.length === 0) {
    return null;
  }

  const jump = () => {
    const ts = timeOfDay(jumpTime, timeRange.before, timeRange.after);
    if (ts !== undefined) onSelect(activeCamera ?? cameras[0], ts);
  };

  return (
    <section
      className={cn(
        "shrink-0 rounded-xl border border-secondary-highlight bg-background_alt px-3 py-2",
        className,
      )}
      aria-label={t("lanes.title")}
    >
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <button
          type="button"
          className="flex items-center gap-1.5 text-sm font-semibold"
          aria-expanded={open}
          onClick={() => setOpen(!open)}
        >
          <LuChevronDown
            className={cn("size-4 transition-transform", !open && "-rotate-90")}
          />
          {t("lanes.title")}
        </button>
        {!dense && (
          <span className="hidden text-xs text-muted-foreground md:inline">
            {t("lanes.hint")}
          </span>
        )}
        <form
          className="ml-auto flex items-center gap-1"
          onSubmit={(e) => {
            e.preventDefault();
            jump();
          }}
        >
          <label className="sr-only" htmlFor="activity-jump-time">
            {t("lanes.jump")}
          </label>
          <input
            id="activity-jump-time"
            type="time"
            value={jumpTime}
            onChange={(e) => setJumpTime(e.target.value)}
            className="h-8 rounded-lg border border-secondary-highlight bg-background px-2 text-sm tabular-nums"
          />
          <Button
            type="submit"
            size="sm"
            variant="select"
            className="h-8 gap-1 rounded-lg"
            disabled={!jumpTime}
            aria-label={t("lanes.jump")}
          >
            <LuPlay className="size-3.5" />
            <span className="hidden sm:inline">{t("lanes.play_short")}</span>
          </Button>
        </form>
      </div>
      {open && (
        <div className="mt-2 scrollbar-container max-h-56 overflow-y-auto pt-5">
          <ActivityLanes
            cameras={cameras}
            timeRange={timeRange}
            playhead={playhead}
            activeCamera={activeCamera}
            dense={dense}
            onSelect={onSelect}
          />
        </div>
      )}
    </section>
  );
}
