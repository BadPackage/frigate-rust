import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router-dom";
import useSWR from "swr";
import { baseUrl } from "@/api/baseUrl";
import { CameraNameLabel } from "@/components/camera/FriendlyNameLabel";
import TimeAgo from "@/components/dynamic/TimeAgo";
import ActivityIndicator from "@/components/indicators/activity-indicator";
import PersonPath from "@/components/overlay/PersonPath";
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
import { useFormattedRange, useTimeFormat } from "@/hooks/use-date-utils";
import { cn } from "@/lib/utils";
import { Event } from "@/types/event";
import { FrigateConfig } from "@/types/frigateConfig";
import { PathPoint, PersonCandidate } from "@/types/people";
import {
  DWELL_COLUMNS,
  DWELL_ROWS,
  dwellCells,
  personColor,
} from "@/utils/peopleUtil";

const RANGES = { hour: 3600, day: 86400, week: 604800 };
type Range = keyof typeof RANGES;
const RANGE_KEYS = Object.keys(RANGES) as Range[];
const UNKNOWN = "";
const EVENT_LIMIT = 500;
const VISIT_LIMIT = 50;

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

  useEffect(() => {
    document.title = t("documentTitle");
  }, [t]);

  const [now, setNow] = useState(() => Math.floor(Date.now() / 1000));
  useEffect(() => {
    const timer = setInterval(
      () => setNow(Math.floor(Date.now() / 1000)),
      30000,
    );
    return () => clearInterval(timer);
  }, []);

  const { data: live, error: liveError } = useCameraPeople(camera, true, 2000);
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
    () => (events ?? []).filter((event) => event.camera === camera),
    [events, camera],
  );
  const names = useMemo(
    () =>
      [...new Set(visits.map((event) => event.sub_label ?? UNKNOWN))].sort(
        (a, b) => Number(!a) - Number(!b) || a.localeCompare(b),
      ),
    [visits],
  );
  const shown = useMemo(
    () =>
      visits.filter(
        (event) =>
          person === undefined || (event.sub_label ?? UNKNOWN) === person,
      ),
    [visits, person],
  );
  const cells = useMemo(
    () =>
      dwellCells(
        shown.map((event) => ({
          path: (event.data.path_data ?? []) as PathPoint[],
          end: event.end_time ?? now,
        })),
      ),
    [shown, now],
  );
  const longest = Math.max(...cells.map((cell) => cell.seconds), 1);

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
    <div className="scrollbar-container flex size-full flex-col gap-4 overflow-y-auto p-2 md:p-4">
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

      <div className="flex flex-col gap-4 lg:flex-row">
        <div className="flex min-w-0 flex-1 flex-col gap-2">
          <div
            className="relative w-full overflow-hidden rounded-lg bg-black md:rounded-2xl"
            style={{ aspectRatio: `${width || 16} / ${height || 9}` }}
          >
            <img
              className="absolute inset-0 size-full"
              src={`${baseUrl}api/${camera}/latest.jpg?h=720&t=${now}`}
              alt=""
            />
            <svg
              className="absolute inset-0 size-full"
              viewBox="0 0 1 1"
              preserveAspectRatio="none"
              data-testid="movement-map"
            >
              {cells.map((cell) => (
                <rect
                  key={`${cell.x}-${cell.y}`}
                  x={cell.x / DWELL_COLUMNS}
                  y={cell.y / DWELL_ROWS}
                  width={1 / DWELL_COLUMNS}
                  height={1 / DWELL_ROWS}
                  fill="#ef4444"
                  opacity={0.1 + 0.5 * Math.sqrt(cell.seconds / longest)}
                />
              ))}
              {shown.map((event) => (
                <PersonPath
                  key={event.id}
                  path={(event.data.path_data ?? []) as PathPoint[]}
                  color={personColor(event.sub_label)}
                  opacity={0.7}
                />
              ))}
            </svg>
          </div>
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
          <p className="text-sm text-muted-foreground">{t("mapHint")}</p>
        </div>

        <div className="flex w-full flex-col gap-4 lg:w-96">
          <section className="flex flex-col gap-2">
            <Heading as="h4" className="my-0">
              {t("now")}
            </Heading>
            {liveError && (
              <p className="text-sm text-muted-foreground">
                {t("unavailable")}
              </p>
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
                timeLabel={
                  entry.last_face_time == null ? undefined : t("faceSeen")
                }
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
          </section>
          <section className="flex flex-col gap-2">
            <Heading as="h4" className="my-0">
              {t("visits")}
            </Heading>
            {events && shown.length === 0 && (
              <p className="text-sm text-muted-foreground">{t("noVisits")}</p>
            )}
            {shown.slice(0, VISIT_LIMIT).map((event) => (
              <Visit key={event.id} event={event} now={now} config={config} />
            ))}
          </section>
        </div>
      </div>
    </div>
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
        "flex flex-col gap-1.5 rounded-lg bg-secondary p-3 text-sm",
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
      {detail && <div className="text-muted-foreground">{detail}</div>}
      {time != undefined && (
        <div className="text-muted-foreground">
          {timeLabel} <TimeAgo time={time * 1000} dense />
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

function Visit({
  event,
  now,
  config,
}: {
  event: Event;
  now: number;
  config: FrigateConfig;
}) {
  const { t } = useTranslation(["views/people", "common"]);
  const timeFormat = useTimeFormat(config);
  const time = useFormattedRange(
    event.start_time,
    event.end_time ?? now,
    t(`time.formattedTimestampMonthDayHourMinute.${timeFormat}`, {
      ns: "common",
    }),
    config.ui.timezone,
  );
  const score = event.data.sub_label_score;

  return (
    <Link
      to={`/explore?event_id=${event.id}`}
      className="flex items-center gap-2 rounded-lg bg-secondary p-2 text-sm"
    >
      <span
        className="size-2.5 shrink-0 rounded-full"
        style={{ backgroundColor: personColor(event.sub_label) }}
      />
      <span className="font-medium">{event.sub_label ?? t("unknown")}</span>
      {event.sub_label && score != null && (
        <span className="text-muted-foreground">
          {Math.round(score * 100)}%
        </span>
      )}
      <span className="ml-auto text-right text-muted-foreground">{time}</span>
    </Link>
  );
}
