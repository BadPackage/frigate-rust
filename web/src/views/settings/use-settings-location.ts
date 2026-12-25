import { useLocation, useSearchParams } from "react-router-dom";
import { useIsAdmin } from "@/hooks/use-is-admin";
import { canOpenSetting, settingsPages, topicNames } from "@/types/settings";
import { useSidePanel } from "@/utils/device";

export function useSettingsLocation() {
  const isAdmin = useIsAdmin();
  const sidePanel = useSidePanel();
  const { pathname } = useLocation();
  const [params] = useSearchParams();
  const active = pathname.replace(/\/$/, "") === "/settings";
  const query = active ? (params.get("q") ?? "") : "";
  const requestedTopic = topicNames.find(
    (id) => id === params.get("topic") && isAdmin,
  );
  const landing =
    sidePanel && !query && !requestedTopic ? "uiSettings" : undefined;
  const page = active
    ? (settingsPages.find(
        ({ key }) => key === params.get("page") && canOpenSetting(key, isAdmin),
      ) ?? settingsPages.find(({ key }) => key === landing))
    : undefined;
  return {
    page,
    topic: page?.topic ?? (active ? requestedTopic : undefined),
    query,
    camera: active ? (params.get("camera") ?? undefined) : undefined,
  };
}
