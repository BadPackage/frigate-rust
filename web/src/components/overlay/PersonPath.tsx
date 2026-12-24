import { PathPoint } from "@/types/people";

type PersonPathProps = {
  path: PathPoint[];
  color: string;
  dashed?: boolean;
  opacity?: number;
  width?: number;
};

/** A movement path, for an svg whose viewBox is "0 0 1 1". */
export default function PersonPath({
  path,
  color,
  dashed = false,
  opacity = 1,
  width = 2.5,
}: PersonPathProps) {
  if (path.length < 2) return null;
  return (
    <polyline
      points={path.map(([[x, y]]) => `${x},${y}`).join(" ")}
      fill="none"
      stroke={color}
      strokeWidth={width}
      strokeLinecap="round"
      strokeLinejoin="round"
      strokeDasharray={dashed ? "2 6" : undefined}
      opacity={opacity}
      vectorEffect="non-scaling-stroke"
    />
  );
}
