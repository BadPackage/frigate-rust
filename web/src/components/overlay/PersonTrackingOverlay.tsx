import { useTranslation } from "react-i18next";
import TimeAgo from "@/components/dynamic/TimeAgo";
import { useCameraPeople } from "@/hooks/use-camera-people";
import { cn } from "@/lib/utils";
import { RememberedPerson, TrackedPerson } from "@/types/people";
import { personColor } from "@/utils/peopleUtil";
import PersonPath from "./PersonPath";

type PersonTrackingOverlayProps = {
  camera: string;
};

/** Who is in the picture, how likely that is and where they have been. */
export default function PersonTrackingOverlay({
  camera,
}: PersonTrackingOverlayProps) {
  const { t } = useTranslation(["views/people"]);
  const { data, error } = useCameraPeople(camera, true, 500);

  if (error) {
    return (
      <div className="absolute top-2 left-2 rounded-md bg-black/70 px-2 py-1 text-xs text-white">
        {t("unavailable")}
      </div>
    );
  }
  if (!data) return null;

  return (
    <div className="absolute inset-0" data-testid="person-tracking-overlay">
      <svg
        className="absolute inset-0 size-full"
        viewBox="0 0 1 1"
        preserveAspectRatio="none"
      >
        {data.remembered.map((person) => (
          <PersonPath
            key={person.id}
            path={person.path}
            color={personColor(person.name)}
            opacity={0.4}
            dashed
          />
        ))}
        {data.people.map((person) => (
          <PersonPath
            key={person.id}
            path={person.path}
            color={personColor(person.name)}
          />
        ))}
      </svg>
      {data.remembered.map((person) => (
        <RememberedBox key={person.id} person={person} />
      ))}
      {data.people.map((person) => (
        <PersonBox key={person.id} person={person} />
      ))}
    </div>
  );
}

function boxStyle([x1, y1, x2, y2]: TrackedPerson["box"], color: string) {
  return {
    left: `${x1 * 100}%`,
    top: `${y1 * 100}%`,
    width: `${(x2 - x1) * 100}%`,
    height: `${(y2 - y1) * 100}%`,
    borderColor: color,
  };
}

function PersonBox({ person }: { person: TrackedPerson }) {
  const { t } = useTranslation(["views/people"]);
  const color = personColor(person.name);
  const guesses = person.candidates.filter(
    (candidate) => candidate.name !== person.name && candidate.likelihood > 0,
  );

  return (
    <div
      className={cn(
        "absolute rounded-md border-2 transition-all duration-500 ease-linear",
        person.source === "memory" && "border-dashed",
      )}
      style={boxStyle(person.box, color)}
    >
      <div className="absolute top-1 left-1 w-max max-w-56 rounded-sm bg-black/75 px-1.5 py-1 text-xs leading-tight text-white">
        <div className="font-semibold" style={{ color }}>
          {person.name ?? t("unknown")}
          {person.confidence != null &&
            ` ${Math.round(person.confidence * 100)}%`}
        </div>
        {person.source && <div>{t(`source.${person.source}`)}</div>}
        {person.last_face_time != null && (
          <div className="text-white/70">
            {t("faceSeen")}{" "}
            <TimeAgo time={person.last_face_time * 1000} dense />
          </div>
        )}
        {guesses.slice(0, 3).map((guess) => (
          <div key={guess.name} className="text-white/70">
            {t("maybe", {
              name: guess.name,
              percent: Math.round(guess.likelihood * 100),
            })}
          </div>
        ))}
      </div>
    </div>
  );
}

function RememberedBox({ person }: { person: RememberedPerson }) {
  const { t } = useTranslation(["views/people"]);
  const color = personColor(person.name);

  return (
    <div
      className="absolute rounded-md border-2 border-dotted opacity-70"
      style={boxStyle(person.box, color)}
    >
      <div className="absolute bottom-1 left-1 w-max max-w-56 rounded-sm bg-black/75 px-1.5 py-1 text-xs leading-tight text-white">
        <div className="font-semibold" style={{ color }}>
          {person.name}
        </div>
        <div className="text-white/70">
          {t("lastSeenHere")} <TimeAgo time={person.last_seen * 1000} dense />
        </div>
      </div>
    </div>
  );
}
