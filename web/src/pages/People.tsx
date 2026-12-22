import { CSSProperties, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router-dom";
import useSWR from "swr";
import { baseUrl } from "@/api/baseUrl";
import { CameraNameLabel } from "@/components/camera/FriendlyNameLabel";
import TimeAgo from "@/components/dynamic/TimeAgo";
import ActivityIndicator from "@/components/indicators/activity-indicator";
import MovementHeatmap from "@/components/overlay/MovementHeatmap";
import PersonPath from "@/components/overlay/PersonPath";
import { GenericVideoPlayer } from "@/components/player/GenericVideoPlayer";
import { Button } from "@/components/ui/button";
import Heading from "@/components/ui/heading";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
} from "@/components/ui/select";
import { useAllowedCameras } from "@/hooks/use-allowed-cameras";
import { useCameraPeople } from "@/hooks/use-camera-people";
import { useFormattedTimestamp, useTimeFormat } from "@/hooks/use-date-utils";
import { useUserPersistence } from "@/hooks/use-user-persistence";
import { cn } from "@/lib/utils";
import { LuExternalLink, LuMap, LuPlay, LuRoute } from "react-icons/lu";
import { Event } from "@/types/event";
import { FrigateConfig } from "@/types/frigateConfig";
import { PersonCandidate } from "@/types/people";
import { REVIEW_PADDING } from "@/types/review";
import {
  heatmap,
  mergeVisits,
  personColor,
  PersonVisit,
  smoothPath,
} from "@/utils/peopleUtil";

const RANGES = { hour: 3600, day: 86400, week: 604800 };
type Range = keyof typeof RANGES;
const RANGE_KEYS = Object.keys(RANGES) as Range[];
const UNKNOWN = "";
const EVENT_LIMIT = 500;
const VISIT_LIMIT = 50;
const REFRESH_MS = 60000;

export default function People() {
  const { t } = useTranslation(["views/people"]);
  const { data: config } = useSWR<FrigateConfig>("config", {
    revalidateOnFocus: false,
  });
  const allowedCameras = useAllowedCameras();
  const cameras = useMemo(
    () =>
      allowedCameras
        .filter((name) =>
          config?.cameras[name]?.objects.track.includes("person"),
        )
        .sort(
          (a, b) =>
            Number(config!.cameras[b].face_recognition.enabled) -
              Number(config!.cameras[a].face_recognition.enabled) ||
            config!.cameras[a].ui.order - config!.cameras[b].ui.order,
        ),
    [allowedCameras, config],
  );

  const [selectedCamera, setSelectedCamera] = useState<string>();
  const camera = selectedCamera ?? cameras[0];
  const [range, setRange] = useState<Range>("day");
  const [person, setPerson] = useState<string>();
  const [playing, setPlaying] = useState<PersonVisit>();
  const [showPath, setShowPath] = useUserPersistence("people-show-path", false);
  const stageRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    document.title = t("documentTitle");
  }, [t]);

  const [now, setNow] = useState(() => Math.floor(Date.now() / 1000));
  useEffect(() => {
    const timer = setInterval(
      () => setNow(Math.floor(Date.now() / 1000)),
      REFRESH_MS,
    );
    return () => clearInterval(timer);
  }, []);

  const { data: events } = useSWR<Event[]>(
    camera
      ? [
          "events",
          {
            cameras: camera,
            labels: "person",
            after: now - RANGES[range],
            include_thumbnails: 0,
            limit: EVENT_LIMIT,
          },
        ]
      : null,
    { keepPreviousData: true },
  );

  const visits = useMemo(
    () =>
      mergeVisits(
        (events ?? []).filter((event) => event.camera === camera),
        now,
      ),
    [events, camera, now],
  );
  const names = useMemo(
    () =>
      [...new Set(visits.map((visit) => visit.name ?? UNKNOWN))].sort(
        (a, b) => Number(!a) - Number(!b) || a.localeCompare(b),
      ),
    [visits],
  );
  const shown = useMemo(
    () =>
      visits.filter(
        (visit) => person === undefined || (visit.name ?? UNKNOWN) === person,
      ),
    [visits, person],
  );
  const heat = useMemo(
    () =>
      heatmap(
        shown.flatMap((visit) =>
          visit.paths.map((path, i) => ({
            path,
            end: visit.paths[i + 1]?.[0]?.[1] ?? visit.end,
          })),
        ),
      ),
    [shown],
  );

  if (!config) {
    return (
      <ActivityIndicator className="absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2" />
    );
  }

  if (!camera) {
    return (
      <div className="flex size-full items-center justify-center text-muted-foreground">
        {t("noCameras")}
      </div>
    );
  }

  const { width, height } = config.cameras[camera].detect;

  return (
    <div className="scrollbar-container flex size-full flex-col gap-3 overflow-y-auto p-2 md:p-4 lg:overflow-hidden">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <Heading as="h3" className="my-0">
          {t("title")}
        </Heading>
        <div className="flex flex-wrap items-center gap-2">
          <Select
            value={camera}
            onValueChange={(value) => {
              setSelectedCamera(value);
              setPerson(undefined);
              setPlaying(undefined);
            }}
          >
            <SelectTrigger className="w-44" aria-label={t("camera")}>
              <CameraNameLabel camera={camera} />
            </SelectTrigger>
            <SelectContent>
              {cameras.map((name) => (
                <SelectItem key={name} value={name}>
                  <CameraNameLabel camera={name} />
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          {RANGE_KEYS.map((key) => (
            <Button
              key={key}
              size="sm"
              variant={range === key ? "select" : "default"}
              aria-pressed={range === key}
              onClick={() => setRange(key)}
            >
              {t(`range.${key}`)}
            </Button>
          ))}
          <Button size="sm" asChild>
            <Link to={`/#${camera}`}>{t("openLive")}</Link>
          </Button>
        </div>
      </div>

      <div className="flex flex-col gap-3 lg:min-h-0 lg:flex-1 lg:flex-row lg:gap-4">
        <div className="flex min-w-0 flex-col gap-2 lg:flex-1">
          <div
            ref={stageRef}
            className="flex items-center justify-center lg:[container-type:size] lg:min-h-0 lg:flex-1"
            style={
              { "--ratio": (width || 16) / (height || 9) } as CSSProperties
            }
          >
            <div
              className="relative aspect-(--ratio) w-[min(100%,calc(50dvh*var(--ratio)))] overflow-hidden rounded-lg bg-black md:rounded-2xl lg:w-[min(100cqw,calc(100cqh*var(--ratio)))]"
              data-testid="people-stage"
            >
              {playing ? (
                <VisitPlayer
                  key={playing.id}
                  camera={camera}
                  visit={playing}
                  showPath={showPath ?? false}
                />
              ) : (
                <>
                  <img
                    className="absolute inset-0 size-full"
                    src={`${baseUrl}api/${camera}/latest.jpg?h=720&t=${now}`}
                    alt=""
                  />
                  <MovementHeatmap cells={heat} />
                </>
              )}
            </div>
          </div>
          <div className="flex min-h-9 shrink-0 flex-wrap items-center gap-2 text-sm">
            {playing ? (
              <>
                <VisitLabel visit={playing} config={config} />
                <Button
                  size="sm"
                  className="ml-auto gap-2"
                  variant={showPath ? "select" : "default"}
                  aria-pressed={showPath ?? false}
                  onClick={() => setShowPath(!showPath)}
                >
                  <LuRoute className="size-4" />
                  {t("showPath")}
                </Button>
                <Button
                  size="sm"
                  className="gap-2"
                  onClick={() => setPlaying(undefined)}
                >
                  <LuMap className="size-4" />
                  {t("backToMap")}
                </Button>
              </>
            ) : (
              <p className="text-muted-foreground">{t("mapHint")}</p>
            )}
          </div>
        </div>

        <div className="flex w-full flex-col gap-3 lg:min-h-0 lg:w-96">
          <section className="flex flex-col gap-2 lg:max-h-[40%] lg:shrink-0">
            <Heading as="h4" className="my-0">
              {t("now")}
            </Heading>
            <div className="scrollbar-container flex flex-col gap-2 lg:min-h-0 lg:overflow-y-auto">
              <PeopleNow camera={camera} />
            </div>
          </section>
          <section className="flex flex-col gap-2 lg:min-h-0 lg:flex-1">
            <Heading as="h4" className="my-0">
              {t("visits")}
            </Heading>
            <div className="flex flex-wrap gap-2">
              <Button
                size="sm"
                variant={person === undefined ? "select" : "default"}
                onClick={() => setPerson(undefined)}
              >
                {t("everyone")}
              </Button>
              {names.map((name) => (
                <Button
                  key={name}
                  size="sm"
                  className="gap-2"
                  variant={person === name ? "select" : "default"}
                  onClick={() => setPerson(name)}
                >
                  <span
                    className="size-2.5 rounded-full"
                    style={{ backgroundColor: personColor(name) }}
                  />
                  {name || t("unknown")}
                </Button>
              ))}
            </div>
            {events && shown.length === 0 && (
              <p className="text-sm text-muted-foreground">{t("noVisits")}</p>
            )}
            <div
              className="scrollbar-container flex flex-col gap-1.5 p-0.5 lg:min-h-0 lg:flex-1 lg:overflow-y-auto"
              data-testid="visit-list"
            >
              {shown.slice(0, VISIT_LIMIT).map((visit) => (
                <Visit
                  key={visit.id}
                  visit={visit}
                  config={config}
                  selected={visit.id === playing?.id}
                  onSelect={() => {
                    setPlaying(visit);
                    stageRef.current?.scrollIntoView({ block: "nearest" });
                  }}
                />
              ))}
            </div>
          </section>
        </div>
      </div>
    </div>
  );
}

type VisitPlayerProps = {
  camera: string;
  visit: PersonVisit;
  showPath: boolean;
};

function VisitPlayer({ camera, visit, showPath }: VisitPlayerProps) {
  const paths = useMemo(() => visit.paths.map(smoothPath), [visit]);
  const start = visit.start - REVIEW_PADDING;
  const end = visit.end + REVIEW_PADDING;
  return (
    <GenericVideoPlayer
      source={`${baseUrl}vod/${camera}/start/${start}/end/${end}/index.m3u8`}
    >
      {showPath && (
        <svg
          className="pointer-events-none absolute inset-0 z-10 size-full"
          viewBox="0 0 1 1"
          preserveAspectRatio="none"
          data-testid="visit-path"
        >
          {paths.map((path, i) => (
            <PersonPath key={i} path={path} color="black" width={5} />
          ))}
          {paths.map((path, i) => (
            <PersonPath key={i} path={path} color={personColor(visit.name)} />
          ))}
        </svg>
      )}
    </GenericVideoPlayer>
  );
}

// polls on its own, so that the map is not drawn again every time
function PeopleNow({ camera }: { camera: string }) {
  const { t } = useTranslation(["views/people"]);
  const { data: live, error: liveError } = useCameraPeople(camera, true, 2000);
  return (
    <>
      {liveError && (
        <p className="text-sm text-muted-foreground">{t("unavailable")}</p>
      )}
      {live && live.people.length + live.remembered.length === 0 && (
        <p className="text-sm text-muted-foreground">{t("nobody")}</p>
      )}
      {live?.people.map((entry) => (
        <PersonCard
          key={entry.id}
          name={entry.name}
          likelihood={entry.confidence}
          detail={entry.source ? t(`source.${entry.source}`) : undefined}
          candidates={entry.candidates.filter(
            (candidate) => candidate.name !== entry.name,
          )}
          timeLabel={entry.last_face_time == null ? undefined : t("faceSeen")}
          time={entry.last_face_time ?? undefined}
        />
      ))}
      {live?.remembered.map((entry) => (
        <PersonCard
          key={entry.id}
          name={entry.name}
          likelihood={entry.confidence}
          detail={t("outOfSight")}
          candidates={[]}
          timeLabel={t("lastSeenHere")}
          time={entry.last_seen}
          faded
        />
      ))}
    </>
  );
}

type PersonCardProps = {
  name: string | null;
  likelihood: number | null;
  detail?: string;
  candidates: PersonCandidate[];
  timeLabel?: string;
  time?: number;
  faded?: boolean;
};

function PersonCard({
  name,
  likelihood,
  detail,
  candidates,
  timeLabel,
  time,
  faded = false,
}: PersonCardProps) {
  const { t } = useTranslation(["views/people"]);
  return (
    <div
      className={cn(
        "flex flex-col gap-1.5 rounded-lg bg-secondary p-2 text-sm",
        faded && "opacity-70",
      )}
    >
      <div className="flex justify-between font-medium">
        <span>{name ?? t("unknown")}</span>
        {likelihood != null && <span>{Math.round(likelihood * 100)}%</span>}
      </div>
      {likelihood != null && (
        <Likelihood value={likelihood} color={personColor(name)} />
      )}
      {(detail || time != undefined) && (
        <div className="flex flex-wrap justify-between gap-x-2 text-muted-foreground">
          {detail && <span>{detail}</span>}
          {time != undefined && (
            <span>
              {timeLabel} <TimeAgo time={time * 1000} dense />
            </span>
          )}
        </div>
      )}
      {candidates.map((candidate) => (
        <div key={candidate.name} className="flex flex-col gap-1">
          <span className="text-muted-foreground">
            {t("maybe", {
              name: candidate.name,
              percent: Math.round(candidate.likelihood * 100),
            })}
          </span>
          <Likelihood
            value={candidate.likelihood}
            color={personColor(candidate.name)}
          />
        </div>
      ))}
    </div>
  );
}

function Likelihood({ value, color }: { value: number; color: string }) {
  return (
    <div className="h-1.5 overflow-hidden rounded-full bg-background">
      <div
        className="h-full rounded-full"
        style={{
          width: `${Math.min(Math.max(value, 0), 1) * 100}%`,
          backgroundColor: color,
        }}
      />
    </div>
  );
}

function VisitLabel({
  visit,
  config,
}: {
  visit: PersonVisit;
  config: FrigateConfig;
}) {
  const { t } = useTranslation(["views/people", "common"]);
  const timeFormat = useTimeFormat(config);
  const time = useFormattedTimestamp(
    visit.start,
    t(`time.formattedTimestampMonthDayHourMinute.${timeFormat}`, {
      ns: "common",
    }),
    config.ui.timezone,
  );
  const minutes = Math.max(Math.round((visit.end - visit.start) / 60), 1);

  return (
    <>
      <span
        className="size-2.5 shrink-0 rounded-full"
        style={{ backgroundColor: personColor(visit.name) }}
      />
      <span className="truncate font-medium">{visit.name ?? t("unknown")}</span>
      {visit.score != null && (
        <span className="text-muted-foreground">
          {Math.round(visit.score * 100)}%
        </span>
      )}
      <span className="whitespace-nowrap text-muted-foreground">
        {time} · {t("minutes", { minutes })}
      </span>
    </>
  );
}

function Visit({
  visit,
  config,
  selected,
  onSelect,
}: {
  visit: PersonVisit;
  config: FrigateConfig;
  selected: boolean;
  onSelect: () => void;
}) {
  const { t } = useTranslation(["views/people"]);
  return (
    <div
      className={cn(
        "flex shrink-0 items-center rounded-lg bg-secondary text-sm",
        selected && "outline-2 outline-selected",
      )}
    >
      <button
        type="button"
        className="flex min-w-0 flex-1 items-center gap-2 p-2 text-left"
        aria-pressed={selected}
        onClick={onSelect}
      >
        <LuPlay className="size-4 shrink-0 text-muted-foreground" />
        <VisitLabel visit={visit} config={config} />
      </button>
      <Link
        to={`/explore?event_id=${visit.id}`}
        aria-label={t("openInExplore")}
        className="p-2 text-muted-foreground hover:text-primary"
      >
        <LuExternalLink className="size-4" />
      </Link>
    </div>
  );
}
