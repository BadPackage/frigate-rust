import { cn } from "@/lib/utils";
import { useTranslation } from "react-i18next";

export function Progress({
  className,
  value,
}: {
  className?: string;
  value: number;
}) {
  const { t } = useTranslation("common");
  const percent = Math.max(0, Math.min(100, value));
  return (
    <div
      role="progressbar"
      aria-label={t("time.inProgress")}
      aria-valuenow={percent}
      className={cn(
        "relative h-4 w-full overflow-hidden rounded-full bg-secondary",
        className,
      )}
    >
      <div
        className="h-full w-full bg-primary transition-transform"
        style={{ transform: `translateX(${percent - 100}%)` }}
      />
    </div>
  );
}
