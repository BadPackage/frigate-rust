import { IconType } from "react-icons";

export default function ViewHeading({
  icon: Icon,
  title,
  count,
}: {
  icon: IconType;
  title: string;
  count?: number;
}) {
  return (
    <h1 className="flex min-w-0 items-center gap-2.5 text-lg font-semibold tracking-tight md:text-xl">
      <span className="grid size-9 shrink-0 place-items-center rounded-xl bg-selected/10 text-selected">
        <Icon className="size-5" aria-hidden />
      </span>
      <span className="truncate">{title}</span>
      {count !== undefined && (
        <span className="rounded-full bg-secondary px-2 py-0.5 text-xs font-medium text-secondary-foreground tabular-nums">
          {count}
        </span>
      )}
    </h1>
  );
}
