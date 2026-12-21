import {
  LuArrowUpRight,
  LuBell,
  LuChevronDown,
  LuClapperboard,
  LuLayoutDashboard,
  LuVideo,
} from "react-icons/lu";
import { useFrigateReviews } from "@/api/ws";
import ViewHeading from "@/components/ViewHeading";
import { Link } from "react-router-dom";
import { CameraGroupSelector } from "@/components/filter/CameraGroupSelector";
import { LiveGridIcon, LiveListIcon } from "@/components/icons/LiveIcons";
import { AnimatedEventCard } from "@/components/card/AnimatedEventCard";
import BirdseyeLivePlayer from "@/components/player/BirdseyeLivePlayer";
import LivePlayer from "@/components/player/LivePlayer";
import { Button } from "@/components/ui/button";
import { ScrollArea, ScrollBar } from "@/components/ui/scroll-area";
import {
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import { useAllowedCameras } from "@/hooks/use-allowed-cameras";
import { useUserPersistence } from "@/hooks/use-user-persistence";
import {
  AllGroupsStreamingSettings,
  CameraConfig,
  FrigateConfig,
} from "@/types/frigateConfig";
import { ReviewSegment } from "@/types/review";
import {
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  isDesktop,
  isMobile,
  isMobileOnly,
  isTablet,
} from "react-device-detect";
import useSWR from "swr";
import DraggableGridLayout from "./DraggableGridLayout";
import { IoClose } from "react-icons/io5";
import { cn } from "@/lib/utils";
import {
  AudioState,
  LivePlayerError,
  LivePlayerMode,
  StatsState,
  VolumeState,
} from "@/types/live";
import { FaCompress, FaExpand } from "react-icons/fa";
import useCameraLiveMode from "@/hooks/use-camera-live-mode";
import { useResizeObserver } from "@/hooks/resize-observer";
import LiveContextMenu from "@/components/menu/LiveContextMenu";
import { useStreamingSettings } from "@/context/streaming-settings-provider";
import { useTranslation } from "react-i18next";
import { EmptyCard } from "@/components/card/EmptyCard";
import { BsFillCameraVideoOffFill } from "react-icons/bs";
import { AuthContext } from "@/context/auth-context";
import { useIsAdmin } from "@/hooks/use-is-admin";

type LiveDashboardViewProps = {
  cameras: CameraConfig[];
  cameraGroup: string;
  includeBirdseye: boolean;
  onSelectCamera: (camera: string) => void;
  fullscreen: boolean;
  toggleFullscreen: () => void;
};
export default function LiveDashboardView({
  cameras,
  cameraGroup,
  includeBirdseye,
  onSelectCamera,
  fullscreen,
  toggleFullscreen,
}: LiveDashboardViewProps) {
  const { t } = useTranslation(["views/live"]);

  const { data: config } = useSWR<FrigateConfig>("config");

  const [layoutMode, setLayoutMode] = useUserPersistence<"grid" | "list">(
    "live-layout",
    isDesktop ? "grid" : "list",
  );

  const [showAlerts, setShowAlerts] = useUserPersistence(
    "live-show-alerts",
    true,
  );
  const [isEditMode, setIsEditMode] = useState<boolean>(false);
  const containerRef = useRef<HTMLDivElement>(null);
  const birdseyeContainerRef = useRef<HTMLDivElement>(null);

  const eventUpdate = useFrigateReviews();
  const allowedCameras = useAllowedCameras();

  const alertCameras = useMemo(() => {
    if (!config) {
      return null;
    }

    if (cameraGroup == "default") {
      return Object.values(config.cameras)
        .filter((cam) => cam.ui.dashboard && allowedCameras.includes(cam.name))
        .map((cam) => cam.name)
        .join(",");
    }

    if (includeBirdseye && cameras.length == 0) {
      return Object.values(config.cameras)
        .filter(
          (cam) => cam.birdseye.enabled && allowedCameras.includes(cam.name),
        )
        .map((cam) => cam.name)
        .join(",");
    }

    return cameras
      .map((cam) => cam.name)
      .filter((cam) => config.camera_groups[cameraGroup]?.cameras.includes(cam))
      .join(",");
  }, [cameras, cameraGroup, config, includeBirdseye, allowedCameras]);

  const { data: allEvents, mutate: updateEvents } = useSWR<ReviewSegment[]>([
    "review",
    {
      limit: 10,
      severity: "alert",
      reviewed: 0,
      cameras: alertCameras,
    },
  ]);

  useEffect(() => {
    if (!eventUpdate) {
      return;
    }

    if (eventUpdate.after.severity == "alert") {
      if (
        eventUpdate.type == "end" ||
        eventUpdate.type == "new" ||
        eventUpdate.type == "genai"
      ) {
        setTimeout(
          () => updateEvents(),
          eventUpdate.type == "end" ? 1000 : 6000,
        );
      } else if (
        eventUpdate.before.data.objects.length <
        eventUpdate.after.data.objects.length
      ) {
        setTimeout(() => updateEvents(), 5000);
      }

      return;
    }
  }, [eventUpdate, updateEvents]);

  const events = useMemo(() => {
    if (!allEvents) {
      return [];
    }

    const date = new Date();
    date.setHours(date.getHours() - 1);
    const cutoff = date.getTime() / 1000;
    return allEvents.filter((event) => event.start_time > cutoff);
  }, [allEvents]);

  const [{ height: containerHeight }] = useResizeObserver(containerRef);

  const hasScrollbar = useMemo(() => {
    if (containerHeight && containerRef.current) {
      return (
        containerRef.current.offsetHeight < containerRef.current.scrollHeight
      );
    }
  }, [containerRef, containerHeight]);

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

  const [visibleCameras, setVisibleCameras] = useState<string[]>([]);
  const visibleCameraObserver = useRef<IntersectionObserver | null>(null);
  useEffect(() => {
    const visibleCameras = new Set<string>();
    visibleCameraObserver.current = new IntersectionObserver(
      (entries) => {
        entries.forEach((entry) => {
          const camera = (entry.target as HTMLElement).dataset.camera;

          if (!camera) {
            return;
          }

          if (entry.isIntersecting) {
            visibleCameras.add(camera);
          } else {
            visibleCameras.delete(camera);
          }

          setVisibleCameras([...visibleCameras]);
        });
      },
      { threshold: 0.5 },
    );

    return () => {
      visibleCameraObserver.current?.disconnect();
    };
  }, []);

  const [globalAutoLive] = useUserPersistence("autoLiveView", true);
  const [displayCameraNames] = useUserPersistence("displayCameraNames", false);

  const { allGroupsStreamingSettings, setAllGroupsStreamingSettings } =
    useStreamingSettings();

  const currentGroupStreamingSettings = useMemo(() => {
    if (cameraGroup && cameraGroup != "default" && allGroupsStreamingSettings) {
      return allGroupsStreamingSettings[cameraGroup];
    }
  }, [allGroupsStreamingSettings, cameraGroup]);

  const cameraRef = useCallback(
    (node: HTMLElement | null) => {
      if (!visibleCameraObserver.current) {
        return;
      }

      try {
        if (node) visibleCameraObserver.current.observe(node);
      } catch {
        // no op
      }
    },
    // we need to listen on the value of the ref
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [visibleCameraObserver.current],
  );

  const activeStreams = useMemo(() => {
    const streams: { [cameraName: string]: string } = {};
    cameras.forEach((camera) => {
      const availableStreams = camera.live.streams || {};
      const streamNameFromSettings =
        currentGroupStreamingSettings?.[camera.name]?.streamName || "";
      const streamExists =
        streamNameFromSettings &&
        Object.values(availableStreams).includes(streamNameFromSettings);

      const streamName = streamExists
        ? streamNameFromSettings
        : Object.values(availableStreams)[0] || "";

      streams[camera.name] = streamName;
    });
    return streams;
  }, [cameras, currentGroupStreamingSettings]);

  // Per-camera streaming-technology choice from the camera group settings.
  const preferredModes = useMemo(() => {
    const modes: { [cameraName: string]: LivePlayerMode | undefined } = {};
    cameras.forEach((camera) => {
      modes[camera.name] =
        currentGroupStreamingSettings?.[camera.name]?.playerMode;
    });
    return modes;
  }, [cameras, currentGroupStreamingSettings]);

  const {
    preferredLiveModes,
    setPreferredLiveModes,
    resetPreferredLiveMode: resolvePreferredLiveMode,
    isRestreamedStates,
    supportsAudioOutputStates,
    streamMetadata,
    webRTCUsableStates,
  } = useCameraLiveMode(cameras, windowVisible, activeStreams, preferredModes);

  const birdseyeConfig = useMemo(() => config?.birdseye, [config]);

  // Remember failed modes per stream to prevent loops between WebRTC and MSE.
  const failedModes = useRef(
    new Map<string, { stream: string; modes: Set<LivePlayerMode> }>(),
  );

  const resetPreferredLiveMode = useCallback(
    (cameraName: string) => {
      failedModes.current.delete(cameraName);
      resolvePreferredLiveMode(cameraName);
    },
    [resolvePreferredLiveMode],
  );

  const handleError = useCallback(
    (cameraName: string, error: LivePlayerError) => {
      const current = preferredLiveModes[cameraName] ?? "mse";
      const stream = activeStreams[cameraName] ?? "";
      const entry = failedModes.current.get(cameraName);
      const failed =
        entry?.stream === stream ? entry.modes : new Set<LivePlayerMode>();
      failed.add(current);
      failedModes.current.set(cameraName, { stream, modes: failed });

      const mseSupported =
        "MediaSource" in window || "ManagedMediaSource" in window;
      let next: LivePlayerMode = "jsmpeg";
      if (
        (error === "mse-decode" || error === "mse-codec") &&
        webRTCUsableStates[cameraName] &&
        !failed.has("webrtc")
      ) {
        next = "webrtc";
      } else if (
        current === "webrtc" &&
        isRestreamedStates[cameraName] &&
        mseSupported &&
        !failed.has("mse")
      ) {
        next = "mse";
      }

      setPreferredLiveModes((prevModes) => ({
        ...prevModes,
        [cameraName]: next,
      }));
    },
    [
      preferredLiveModes,
      setPreferredLiveModes,
      webRTCUsableStates,
      isRestreamedStates,
      activeStreams,
    ],
  );

  const [audioStates, setAudioStates] = useState<AudioState>({});
  const [volumeStates, setVolumeStates] = useState<VolumeState>({});
  const [statsStates, setStatsStates] = useState<StatsState>({});

  const toggleStats = (cameraName: string): void => {
    setStatsStates((prev) => ({
      ...prev,
      [cameraName]: !prev[cameraName],
    }));
  };

  useEffect(() => {
    const initialAudioStates: AudioState = {};
    const initialVolumeStates: VolumeState = {};

    Object.entries(currentGroupStreamingSettings ?? {}).forEach(
      ([camera, cameraSettings]) => {
        initialAudioStates[camera] = cameraSettings.playAudio ?? false;
        initialVolumeStates[camera] = cameraSettings.volume ?? 1;
      },
    );

    setAudioStates(initialAudioStates);
    setVolumeStates(initialVolumeStates);
  }, [currentGroupStreamingSettings, cameraGroup]);

  const toggleAudio = (cameraName: string): void => {
    setAudioStates((prev) => ({
      ...prev,
      [cameraName]: !prev[cameraName],
    }));
  };

  const onSaveMuting = useCallback(
    (playAudio: boolean) => {
      if (
        !cameraGroup ||
        !allGroupsStreamingSettings ||
        cameraGroup == "default"
      ) {
        return;
      }

      const existingGroupSettings =
        allGroupsStreamingSettings[cameraGroup] || {};

      const updatedSettings: AllGroupsStreamingSettings = {
        ...Object.fromEntries(
          Object.entries(allGroupsStreamingSettings || {}).filter(
            ([key]) => key !== cameraGroup,
          ),
        ),
        [cameraGroup]: {
          ...existingGroupSettings,
          ...Object.fromEntries(
            Object.entries(existingGroupSettings).map(
              ([cameraName, settings]) => [
                cameraName,
                {
                  ...settings,
                  playAudio: playAudio,
                },
              ],
            ),
          ),
        },
      };

      setAllGroupsStreamingSettings?.(updatedSettings);
    },
    [cameraGroup, allGroupsStreamingSettings, setAllGroupsStreamingSettings],
  );

  const muteAll = (): void => {
    const updatedStates: Record<string, boolean> = {};
    visibleCameras.forEach((cameraName) => {
      updatedStates[cameraName] = false;
    });
    setAudioStates(updatedStates);
    onSaveMuting(false);
  };

  const unmuteAll = (): void => {
    const updatedStates: Record<string, boolean> = {};
    visibleCameras.forEach((cameraName) => {
      updatedStates[cameraName] = true;
    });
    setAudioStates(updatedStates);
    onSaveMuting(true);
  };

  const tileCount =
    cameras.length + Number(includeBirdseye && !!birdseyeConfig?.enabled);
  const featureFirst =
    layoutMode === "grid" &&
    isDesktop &&
    !includeBirdseye &&
    cameras.length === 3 &&
    cameras.every(({ detect }) => {
      const ratio = detect.width / detect.height;
      return ratio >= 1 && ratio <= 2;
    });

  return (
    <div
      className="scrollbar-container size-full scrollbar-gutter-stable overflow-y-auto px-1 pt-2 select-none md:p-2"
      ref={containerRef}
    >
      {!fullscreen && (
        <header className="mb-3 flex flex-wrap items-center gap-2 border-b border-secondary-highlight px-1 pb-3 md:px-2 md:pt-1">
          {isMobile ? (
            <div className="mr-auto max-w-[42%] min-w-0">
              <CameraGroupSelector />
            </div>
          ) : (
            <div className="mr-auto flex min-w-0 items-center gap-4">
              <ViewHeading
                icon={LuVideo}
                title={t("menu.live.title", { ns: "common" })}
                count={tileCount}
              />
              {cameraGroup !== "default" && (
                <span className="truncate border-l border-secondary-highlight pl-4 text-sm text-muted-foreground smart-capitalize">
                  {cameraGroup.replaceAll("_", " ")}
                </span>
              )}
            </div>
          )}
          {events.length > 0 && (
            <Button
              size="sm"
              className="gap-2 rounded-xl"
              aria-expanded={showAlerts}
              aria-label={t("dashboard.recent")}
              onClick={() => setShowAlerts(!showAlerts)}
            >
              <LuBell className="size-4 text-severity_alert" />
              <span className="hidden sm:inline">{t("dashboard.recent")}</span>
              {events.length}
              <LuChevronDown
                className={cn("size-4", showAlerts && "rotate-180")}
              />
            </Button>
          )}
          <Button
            asChild
            size="sm"
            variant="ghost"
            className="gap-1 rounded-xl"
          >
            <Link
              aria-label={t("menu.review", { ns: "common" })}
              to={
                cameraGroup !== "default" && alertCameras
                  ? `/review?cameras=${encodeURIComponent(alertCameras)}`
                  : "/review"
              }
            >
              <span className="hidden sm:inline">
                {t("menu.review", { ns: "common" })}
              </span>
              <LuArrowUpRight className="hidden size-4 sm:block" />
              <LuClapperboard className="size-5 sm:hidden" />
            </Link>
          </Button>
          {(!cameraGroup || cameraGroup == "default" || isMobileOnly) && (
            <div className="flex gap-1 rounded-xl border border-secondary-highlight bg-background_alt p-1">
              {(["grid", "list"] as const).map((layout) => (
                <Button
                  key={layout}
                  size="icon"
                  variant="ghost"
                  className="size-8 rounded-lg aria-pressed:bg-secondary"
                  aria-pressed={layoutMode === layout}
                  aria-label={
                    layout === "grid"
                      ? t("dashboard.grid")
                      : t("dashboard.list")
                  }
                  onClick={() => setLayoutMode(layout)}
                >
                  <div className="size-5">
                    {layout === "grid" ? (
                      <LiveGridIcon layout={layoutMode} />
                    ) : (
                      <LiveListIcon layout={layoutMode} />
                    )}
                  </div>
                </Button>
              ))}
            </div>
          )}
          {cameraGroup && cameraGroup !== "default" && isTablet && (
            <div className="flex items-center gap-1">
              <Button
                className={cn(
                  isEditMode
                    ? "bg-selected text-primary"
                    : "bg-secondary text-secondary-foreground",
                )}
                aria-label={t("dashboard.edit")}
                aria-pressed={isEditMode}
                size="sm"
                onClick={() =>
                  setIsEditMode((prevIsEditMode) => !prevIsEditMode)
                }
              >
                {isEditMode ? (
                  <IoClose className="size-5" />
                ) : (
                  <LuLayoutDashboard className="size-5" />
                )}
              </Button>
            </div>
          )}
        </header>
      )}

      {cameras.length == 0 && !includeBirdseye ? (
        <NoCameraView cameraGroup={cameraGroup} />
      ) : (
        <>
          {!fullscreen && showAlerts && events.length > 0 && (
            <ScrollArea className="mx-1 mb-4 rounded-2xl border border-secondary-highlight bg-background_alt p-2">
              <TooltipProvider>
                <div className="flex items-center gap-2 px-1">
                  {events.map((event) => {
                    return (
                      <AnimatedEventCard
                        key={event.id}
                        event={event}
                        selectedGroup={cameraGroup}
                        updateEvents={updateEvents}
                      />
                    );
                  })}
                </div>
              </TooltipProvider>
              <ScrollBar orientation="horizontal" />
            </ScrollArea>
          )}

          {!cameraGroup || cameraGroup == "default" || isMobileOnly ? (
            <>
              <div
                className={cn(
                  "grid grid-cols-1 gap-2 px-2 md:gap-3",
                  layoutMode === "list" && "mx-auto max-w-6xl",
                  layoutMode === "grid" && tileCount > 1 && "grid-cols-2",
                  layoutMode === "grid" &&
                    tileCount > 4 &&
                    "xl:grid-cols-3 3xl:grid-cols-4",
                  featureFirst &&
                    "lg:grid-cols-3 lg:*:first:col-span-2 lg:*:first:row-span-2",
                  isMobile && "px-0",
                )}
              >
                {includeBirdseye && birdseyeConfig?.enabled && (
                  <div
                    className={(() => {
                      const aspectRatio =
                        birdseyeConfig.width / birdseyeConfig.height;
                      if (aspectRatio > 2) {
                        return `${layoutMode == "grid" && tileCount > 1 && "col-span-2"} aspect-wide`;
                      } else if (aspectRatio < 1) {
                        return `${layoutMode == "grid" && "row-span-2 h-full"} aspect-tall`;
                      } else {
                        return "aspect-video";
                      }
                    })()}
                    ref={birdseyeContainerRef}
                  >
                    <BirdseyeLivePlayer
                      birdseyeConfig={birdseyeConfig}
                      liveMode={birdseyeConfig.restream ? "mse" : "jsmpeg"}
                      onClick={() => onSelectCamera("birdseye")}
                      containerRef={birdseyeContainerRef}
                    />
                  </div>
                )}
                {cameras.map((camera) => {
                  let grow;
                  const aspectRatio =
                    camera.detect.width / camera.detect.height;
                  if (aspectRatio > 2) {
                    grow = `${layoutMode == "grid" && tileCount > 1 && "col-span-2"} aspect-wide`;
                  } else if (aspectRatio < 1) {
                    grow = `${layoutMode == "grid" && "row-span-2 h-full"} aspect-tall`;
                  } else {
                    grow = "aspect-video";
                  }
                  const availableStreams = camera.live.streams || {};
                  const firstStreamEntry =
                    Object.values(availableStreams)[0] || "";

                  const streamNameFromSettings =
                    currentGroupStreamingSettings?.[camera.name]?.streamName ||
                    "";
                  const streamExists =
                    streamNameFromSettings &&
                    Object.values(availableStreams).includes(
                      streamNameFromSettings,
                    );

                  const streamName = streamExists
                    ? streamNameFromSettings
                    : firstStreamEntry;
                  const streamType =
                    currentGroupStreamingSettings?.[camera.name]?.streamType;
                  const autoLive =
                    streamType !== undefined
                      ? streamType !== "no-streaming"
                      : undefined;
                  const showStillWithoutActivity =
                    currentGroupStreamingSettings?.[camera.name]?.streamType !==
                    "continuous";
                  const useWebGL =
                    currentGroupStreamingSettings?.[camera.name]
                      ?.compatibilityMode || false;
                  return (
                    <LiveContextMenu
                      className={grow}
                      key={camera.name}
                      camera={camera.name}
                      cameraGroup={cameraGroup}
                      streamName={streamName}
                      preferredLiveMode={
                        preferredLiveModes[camera.name] ?? "mse"
                      }
                      isRestreamed={isRestreamedStates[camera.name]}
                      supportsAudio={
                        supportsAudioOutputStates[streamName]?.supportsAudio ??
                        false
                      }
                      audioState={audioStates[camera.name]}
                      toggleAudio={() => toggleAudio(camera.name)}
                      statsState={statsStates[camera.name]}
                      toggleStats={() => toggleStats(camera.name)}
                      volumeState={volumeStates[camera.name] ?? 1}
                      setVolumeState={(value) =>
                        setVolumeStates((prev) => ({
                          ...prev,
                          [camera.name]: value,
                        }))
                      }
                      muteAll={muteAll}
                      unmuteAll={unmuteAll}
                      resetPreferredLiveMode={() =>
                        resetPreferredLiveMode(camera.name)
                      }
                      config={config}
                      streamMetadata={streamMetadata}
                    >
                      <LivePlayer
                        cameraRef={cameraRef}
                        key={camera.name}
                        className={`${grow} bg-black`}
                        windowVisible={
                          windowVisible && visibleCameras.includes(camera.name)
                        }
                        cameraConfig={camera}
                        preferredLiveMode={
                          preferredLiveModes[camera.name] ?? "mse"
                        }
                        autoLive={autoLive ?? globalAutoLive}
                        showStillWithoutActivity={
                          showStillWithoutActivity ?? true
                        }
                        alwaysShowCameraName={displayCameraNames}
                        useWebGL={useWebGL}
                        playInBackground={false}
                        showStats={statsStates[camera.name]}
                        streamName={streamName}
                        onClick={() => onSelectCamera(camera.name)}
                        onError={(e) => handleError(camera.name, e)}
                        onResetLiveMode={() =>
                          resetPreferredLiveMode(camera.name)
                        }
                        playAudio={audioStates[camera.name] ?? false}
                        volume={volumeStates[camera.name] ?? 1}
                      />
                    </LiveContextMenu>
                  );
                })}
              </div>
              {isDesktop && (
                <div
                  className={cn(
                    "fixed",
                    isDesktop && "bottom-12 lg:bottom-9",
                    isMobile && "bottom-12 lg:bottom-16",
                    hasScrollbar && isDesktop ? "right-6" : "right-3",
                    "z-50 flex flex-row gap-2",
                  )}
                >
                  <Tooltip>
                    <TooltipTrigger asChild>
                      <div
                        className="cursor-pointer rounded-lg bg-secondary text-secondary-foreground opacity-60 transition-all duration-300 hover:bg-muted hover:opacity-100"
                        onClick={toggleFullscreen}
                      >
                        {fullscreen ? (
                          <FaCompress className="size-5 md:m-[6px]" />
                        ) : (
                          <FaExpand className="size-5 md:m-[6px]" />
                        )}
                      </div>
                    </TooltipTrigger>
                    <TooltipContent>
                      {fullscreen
                        ? t("button.exitFullscreen", { ns: "common" })
                        : t("button.fullscreen", { ns: "common" })}
                    </TooltipContent>
                  </Tooltip>
                </div>
              )}
            </>
          ) : (
            <DraggableGridLayout
              cameras={cameras}
              cameraGroup={cameraGroup}
              containerRef={containerRef}
              cameraRef={cameraRef}
              includeBirdseye={includeBirdseye}
              onSelectCamera={onSelectCamera}
              windowVisible={windowVisible}
              visibleCameras={visibleCameras}
              isEditMode={isEditMode}
              setIsEditMode={setIsEditMode}
              fullscreen={fullscreen}
              toggleFullscreen={toggleFullscreen}
              preferredLiveModes={preferredLiveModes}
              handleError={handleError}
              resetPreferredLiveMode={resetPreferredLiveMode}
              isRestreamedStates={isRestreamedStates}
              supportsAudioOutputStates={supportsAudioOutputStates}
              streamMetadata={streamMetadata}
            />
          )}
        </>
      )}
    </div>
  );
}

function NoCameraView({ cameraGroup }: { cameraGroup?: string }) {
  const { t } = useTranslation(["views/live"]);
  const { auth } = useContext(AuthContext);
  const isAdmin = useIsAdmin();

  const isDefault = cameraGroup === "default";
  const isRestricted = !isAdmin && auth.isAuthenticated;

  let type: "default" | "group" | "restricted";
  if (isRestricted) {
    type = "restricted";
  } else if (isDefault) {
    type = "default";
  } else {
    type = "group";
  }

  return (
    <div className="flex size-full items-center justify-center">
      <EmptyCard
        icon={<BsFillCameraVideoOffFill className="size-8" />}
        title={t(`noCameras.${type}.title`)}
        description={t(`noCameras.${type}.description`)}
        buttonText={
          type !== "restricted" && isDefault
            ? t("noCameras.default.buttonText")
            : undefined
        }
        link={
          type !== "restricted" && isDefault
            ? "/settings?page=cameraManagement"
            : undefined
        }
      />
    </div>
  );
}
