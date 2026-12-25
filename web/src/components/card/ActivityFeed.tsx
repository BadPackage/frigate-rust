import { baseUrl } from "@/api/baseUrl";
import { useFrigateReviews } from "@/api/ws";
import TimeAgo from "@/components/dynamic/TimeAgo";
import { resolveCameraName } from "@/hooks/use-camera-friendly-name";
import { useUserPersistence } from "@/hooks/use-user-persistence";
import { cn } from "@/lib/utils";
import { FrigateConfig } from "@/types/frigateConfig";
import { RecordingStartingPoint } from "@/types/record";
import { REVIEW_PADDING, ReviewSegment } from "@/types/review";
import { getTranslatedLabel } from "@/utils/i18n";
import apiClient from "@/api/client";
import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { LuArrowUpRight, LuCircleCheck } from "react-icons/lu";
import { Link, useNavigate } from "react-router-dom";
import useSWR from "swr";

type ActivityFeedProps = {
  cameras: string | null;
  selectedGroup?: string;
  className?: string;
};

export default function ActivityFeed({
  cameras,
  selectedGroup,
  className,
}: ActivityFeedProps) {
  const { t } = useTranslation(["views/live", "views/events", "common"]);
  const { data: config } = useSWR<FrigateConfig>("config");
  const navigate = useNavigate();
  const [scope, setScope] = useUserPersistence<"alert" | "all">(
    "live-activity-scope",
    "alert",
  );

  const [after] = useState(() => Math.floor(Date.now() / 1000 - 86400));
  const { data, mutate } = useSWR<ReviewSegment[]>(
    cameras
      ? [
          "review",
          {
            limit: 40,
            after,
            cameras,
            ...(scope === "alert" ? { severity: "alert" } : {}),
          },
        ]
      : null,
  );

  const update = useFrigateReviews();
  useEffect(() => {
    if (update?.type === "new" || update?.type === "end") {
      const timer = setTimeout(() => mutate(), 1500);
      return () => clearTimeout(timer);
    }
  }, [update, mutate]);

  const items = useMemo(
    () => (data ?? []).filter((item) => item.severity !== "significant_motion"),
    [data],
  );

  const open = (item: ReviewSegment) => {
    navigate(
      selectedGroup && selectedGroup !== "default"
        ? `review?group=${selectedGroup}`
        : "review",
      {
        state: {
          severity: item.severity,
          recording: {
            camera: item.camera,
            startTime: item.start_time - REVIEW_PADDING,
            severity: item.severity,
          } as RecordingStartingPoint,
        },
      },
    );
    apiClient.post("reviews/viewed", { ids: [item.id] });
  };

  return (
    <aside
      className={cn(
        "flex min-h-0 flex-col rounded-2xl border border-secondary-highlight bg-background_alt",
        className,
      )}
      aria-label={t("dashboard.activity")}
    >
      <div className="flex items-center gap-2 border-b border-secondary-highlight px-3 py-2.5">
        <h2 className="text-sm font-semibold">{t("dashboard.activity")}</h2>
        <div className="ml-auto flex rounded-lg bg-secondary p-0.5 text-xs">
          {(["alert", "all"] as const).map((value) => (
            <button
              key={value}
              type="button"
              aria-pressed={scope === value}
              className={cn(
                "rounded-md px-2 py-1 text-muted-foreground",
                scope === value && "bg-background text-primary shadow-sm",
              )}
              onClick={() => setScope(value)}
            >
              {value === "alert"
                ? t("alerts", { ns: "views/events" })
                : t("dashboard.all")}
            </button>
          ))}
        </div>
      </div>
      <ul className="space-y-1 scrollbar-container min-h-0 flex-1 overflow-y-auto p-1.5">
        {items.map((item) => {
          const labels = [...new Set(item.data.objects)]
            .map((label) => getTranslatedLabel(label.replace("-verified", "")))
            .concat(item.data.audio.map((a) => getTranslatedLabel(a, "audio")));
          return (
            <li key={item.id}>
              <button
                type="button"
                className="group flex w-full items-center gap-3 rounded-xl p-1.5 text-left transition-colors hover:bg-secondary focus-visible:ring-2 focus-visible:ring-selected focus-visible:outline-none"
                onClick={() => open(item)}
              >
                <div className="relative aspect-video w-24 shrink-0 overflow-hidden rounded-lg bg-secondary">
                  <img
                    className="size-full object-cover"
                    loading="lazy"
                    alt=""
                    src={`${baseUrl}${item.thumb_path.replace("/media/frigate/", "")}`}
                  />
                  <span
                    className={cn(
                      "absolute inset-y-0 left-0 w-1",
                      item.severity === "alert"
                        ? "bg-severity_alert"
                        : "bg-severity_detection",
                    )}
                  />
                </div>
                <div className="min-w-0 flex-1 text-xs">
                  <div className="flex items-center gap-1.5">
                    <span className="truncate text-sm font-medium smart-capitalize">
                      {resolveCameraName(config, item.camera)}
                    </span>
                    {!item.has_been_reviewed && (
                      <span
                        className="size-1.5 shrink-0 rounded-full bg-selected"
                        aria-label={t("needsReview", { ns: "views/events" })}
                      />
                    )}
                  </div>
                  <div className="truncate text-muted-foreground smart-capitalize">
                    {labels.join(", ")}
                  </div>
                  <div className="text-muted-foreground tabular-nums">
                    <TimeAgo time={item.start_time * 1000} dense />
                  </div>
                </div>
              </button>
            </li>
          );
        })}
        {data && items.length === 0 && (
          <li className="flex flex-col items-center gap-2 px-4 py-10 text-center text-sm text-muted-foreground">
            <LuCircleCheck className="size-6" />
            {t("dashboard.quiet")}
          </li>
        )}
      </ul>
      <Link
        to={
          selectedGroup && selectedGroup !== "default" && cameras
            ? `/review?cameras=${encodeURIComponent(cameras)}`
            : "/review"
        }
        className="flex items-center justify-center gap-1 border-t border-secondary-highlight px-3 py-2.5 text-sm font-medium text-selected hover:underline"
      >
        {t("dashboard.openTimeline")}
        <LuArrowUpRight className="size-4" />
      </Link>
    </aside>
  );
}
