import { useEffect, useState } from "react";

// Keep the exiting element mounted for the CSS animation, even if the
// browser suppresses animation events in a background tab.
export function useAnimatedPresence(open: boolean, duration: number) {
  const [present, setPresent] = useState(open);
  useEffect(() => {
    if (open) {
      setPresent(true);
      return;
    }
    if (!present) return;
    const timer = window.setTimeout(() => setPresent(false), duration);
    return () => clearTimeout(timer);
  }, [open, present, duration]);
  return open || present;
}
