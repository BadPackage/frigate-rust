import { resolveCameraName } from "@/hooks/use-camera-friendly-name";
import TimeAgo from "../dynamic/TimeAgo";
import { Tooltip, TooltipContent, TooltipTrigger } from "../ui/tooltip";
import { useCallback, useEffect, useMemo, useState } from "react";
import useSWR from "swr";
import { FrigateConfig } from "@/types/frigateConfig";
import { REVIEW_PADDING, ReviewSegment } from "@/types/review";
import { useNavigate } from "react-router-dom";
import { RecordingStartingPoint } from "@/types/record";
import apiClient from "@/api/client";
import { isCurrentHour } from "@/utils/dateUtil";
import { useCameraPreviews } from "@/hooks/use-camera-previews";
import { baseUrl } from "@/api/baseUrl";
import { VideoPreview } from "../preview/ScrubbablePreview";
import { useApiHost } from "@/api";
import { isSafari } from "@/utils/device";
import { useUserPersistence } from "@/hooks/use-user-persistence";
import { Skeleton } from "../ui/skeleton";
import { Button } from "../ui/button";
import { FaCircleCheck } from "react-icons/fa6";
import { FaExclamationTriangle } from "react-icons/fa";
import { MdOutlinePersonSearch } from "react-icons/md";
import { ThreatLevel } from "@/types/review";
import { cn } from "@/lib/utils";
import { useTranslation } from "react-i18next";
import { getTranslatedLabel } from "@/utils/i18n";
import { formatList } from "@/utils/stringUtil";

type AnimatedEventCardProps = {
  event: ReviewSegment;
  selectedGroup?: string;
  updateEvents: () => void;
};
export function AnimatedEventCard({
  event,
  selectedGroup,
  updateEvents,
}: AnimatedEventCardProps) {
  const { t } = useTranslation(["views/events"]);
  const { data: config } = useSWR<FrigateConfig>("config");
  const apiHost = useApiHost();

  const currentHour = useMemo(() => isCurrentHour(event.start_time), [event]);

  const initialTimeRange = useMemo(() => {
    return {
      after: Math.round(event.start_time),
      before: Math.round(event.end_time || event.start_time + 20),
    };
  }, [event]);

  const previews = useCameraPreviews(initialTimeRange, {
    camera: event.camera,
    fetchPreviews: !currentHour,
  });

  const getEventType = useCallback(
    (text: string) => {
      if (event.data.sub_labels?.includes(text)) return "manual";
      if (event.data.audio.includes(text)) return "audio";
      return "object";
    },
    [event],
  );

  const tooltipText = useMemo(() => {
    if (event?.data?.metadata?.title) {
      return event.data.metadata.title;
    }

    return (
      `${formatList(
        [
          ...new Set([
            ...(event.data.objects || []),
            ...(event.data.sub_labels || []),
            ...(event.data.audio || []),
          ]),
        ]
          .filter((item) => item !== undefined && !item.includes("-verified"))
          .map((text) => getTranslatedLabel(text, getEventType(text)))
          .sort(),
      )} ` + t("detected")
    );
  }, [event, getEventType, t]);

  const [windowVisible, setWindowVisible] = useState(true);
  const visibilityListener = useCallback(() => {
    setWindowVisible(document.visibilityState == "visible");
  }, []);

  useEffect(() => {
    addEventListener("visibilitychange", visibilityListener);

    return () => {
      removeEventListener("visibilitychange", visibilityListener);
    };
  }, [visibilityListener]);

  const [isLoaded, setIsLoaded] = useState(false);

  const navigate = useNavigate();
  const onOpenReview = useCallback(() => {
    const url =
      selectedGroup && selectedGroup != "default"
        ? `review?group=${selectedGroup}`
        : "review";
    navigate(url, {
      state: {
        severity: event.severity,
        recording: {
          camera: event.camera,
          startTime: event.start_time - REVIEW_PADDING,
          severity: event.severity,
        } as RecordingStartingPoint,
      },
    });
    apiClient.post(`reviews/viewed`, { ids: [event.id] });
  }, [navigate, selectedGroup, event]);

  const [alertVideos, _, alertVideosLoaded] = useUserPersistence(
    "alertVideos",
    true,
  );

  const threatLevel = useMemo<ThreatLevel>(
    () => (event.data.metadata?.potential_threat_level ?? 0) as ThreatLevel,
    [event],
  );

  const aspectRatio = useMemo(() => {
    if (
      !config ||
      !alertVideos ||
      !Object.keys(config.cameras).includes(event.camera)
    ) {
      return 16 / 9;
    }

    const detect = config.cameras[event.camera].detect;
    return detect.width / detect.height;
  }, [alertVideos, config, event]);

  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <div
          className="group relative h-24 shrink-0 overflow-hidden rounded-xl bg-secondary 4k:h-32"
          style={{
            aspectRatio: alertVideos ? aspectRatio : undefined,
          }}
        >
          <Tooltip>
            <TooltipTrigger asChild>
              <Button
                className={cn(
                  "absolute top-1 left-2 z-40 bg-gray-500 bg-linear-to-br from-gray-400 to-gray-500 transition-opacity",
                  threatLevel === ThreatLevel.SECURITY_CONCERN &&
                    "pointer-events-auto opacity-100",
                  threatLevel === ThreatLevel.NEEDS_REVIEW &&
                    "pointer-events-auto opacity-100",
                  threatLevel === ThreatLevel.NORMAL &&
                    "pointer-events-none opacity-0 group-hover:pointer-events-auto group-hover:opacity-100",
                )}
                size="xs"
                aria-label={t("markAsReviewed")}
                onClick={async () => {
                  await apiClient.post(`reviews/viewed`, { ids: [event.id] });
                  updateEvents();
                }}
              >
                {threatLevel === ThreatLevel.SECURITY_CONCERN ? (
                  <FaExclamationTriangle className="size-3 text-white" />
                ) : threatLevel === ThreatLevel.NEEDS_REVIEW ? (
                  <MdOutlinePersonSearch className="size-3 text-white" />
                ) : (
                  <FaCircleCheck className="size-3 text-white" />
                )}
              </Button>
            </TooltipTrigger>
            <TooltipContent>{t("markAsReviewed")}</TooltipContent>
          </Tooltip>
          {previews != undefined && alertVideosLoaded && (
            <div
              role="button"
              tabIndex={0}
              aria-label={`${resolveCameraName(config, event.camera)} · ${tooltipText}`}
              className="size-full cursor-pointer rounded-xl focus-visible:ring-2 focus-visible:ring-selected focus-visible:ring-inset"
              onKeyDown={(e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  onOpenReview();
                }
              }}
              onClick={onOpenReview}
              onAuxClick={(e) => {
                if (e.button === 1) {
                  window
                    .open(`${baseUrl}review?id=${event.id}`, "_blank")
                    ?.focus();
                }
              }}
            >
              {!alertVideos ? (
                <img
                  className={cn(
                    "h-full w-auto min-w-10 object-contain select-none",
                    isSafari && !isLoaded ? "hidden" : "visible",
                  )}
                  src={`${apiHost}${event.thumb_path.replace("/media/frigate/", "")}`}
                  loading={isSafari ? "eager" : "lazy"}
                  onLoad={() => setIsLoaded(true)}
                />
              ) : (
                <>
                  {previews.length ? (
                    <VideoPreview
                      relevantPreview={previews[previews.length - 1]}
                      startTime={event.start_time}
                      endTime={event.end_time}
                      loop
                      showProgress={false}
                      setReviewed={() => {}}
                      setIgnoreClick={() => {}}
                      isPlayingBack={() => {}}
                      onTimeUpdate={() => {
                        if (!isLoaded) {
                          setIsLoaded(true);
                        }
                      }}
                      windowVisible={windowVisible}
                    />
                  ) : (
                    <video
                      preload="auto"
                      autoPlay
                      playsInline
                      muted
                      disableRemotePlayback
                      disablePictureInPicture
                      loop
                      onTimeUpdate={() => {
                        if (!isLoaded) {
                          setIsLoaded(true);
                        }
                      }}
                    >
                      <source
                        src={`${baseUrl}api/review/${event.id}/preview?format=mp4`}
                        type="video/mp4"
                      />
                    </video>
                  )}
                </>
              )}
            </div>
          )}
          <div className="pointer-events-none absolute inset-x-0 bottom-0 z-10 flex items-end justify-between gap-1 bg-linear-to-t from-black/85 to-transparent px-2 pt-6 pb-1.5 text-xs text-white">
            <span className="truncate font-medium smart-capitalize">
              {resolveCameraName(config, event.camera)}
            </span>
            <span className="shrink-0">
              <TimeAgo time={event.start_time * 1000} dense />
            </span>
          </div>
          {!isLoaded && (
            <Skeleton
              style={{
                aspectRatio: alertVideos ? aspectRatio : 16 / 9,
              }}
              className="size-full"
            />
          )}
        </div>
      </TooltipTrigger>
      <TooltipContent>{tooltipText}</TooltipContent>
    </Tooltip>
  );
}
