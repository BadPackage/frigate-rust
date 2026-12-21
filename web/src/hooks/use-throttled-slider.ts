import { useEffect, useMemo } from "react";

// Apply the first drag immediately and keep only the latest pending value.
export function useThrottledSlider(
  apply: (value: number) => void,
  interval: number,
) {
  const update = useMemo(() => {
    let last = -Infinity;
    let timer: ReturnType<typeof setTimeout> | undefined;
    function cancel() {
      clearTimeout(timer);
      last = -Infinity;
    }
    function change(value: number) {
      clearTimeout(timer);
      const run = () => {
        last = performance.now();
        apply(value);
      };
      const wait = interval - (performance.now() - last);
      if (wait <= 0) run();
      else timer = setTimeout(run, wait);
    }
    return Object.assign(change, { cancel });
  }, [apply, interval]);
  useEffect(() => update.cancel, [update]);
  return update;
}
