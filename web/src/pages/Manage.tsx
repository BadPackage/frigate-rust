import { useMemo } from "react";
import { Outlet } from "react-router-dom";
import useSWR from "swr";
import { LazyPage } from "@/components/ErrorBoundaries";
import ActivityIndicator from "@/components/indicators/activity-indicator";
import type { FrigateConfig } from "@/types/frigateConfig";
import { useSidePanel } from "@/utils/device";
import SettingsPanel from "@/views/settings/SettingsPanel";
import { SettingsChangesContext } from "@/views/settings/settings-changes-context";
import {
  pendingPage,
  useSettingsChanges,
} from "@/views/settings/use-settings-changes";

export default function Manage() {
  const sidePanel = useSidePanel();
  const { data: config } = useSWR<FrigateConfig>("config");
  const profileNames = useMemo(
    () =>
      new Map(
        Object.entries(config?.profiles ?? {}).map(([name, profile]) => [
          name,
          profile.friendly_name,
        ]),
      ),
    [config?.profiles],
  );
  const changes = useSettingsChanges(config, profileNames);
  const pending = new Set(
    changes.pendingKeys.map(pendingPage).filter((key) => key !== undefined),
  );

  return (
    <div className="flex size-full">
      {sidePanel && <SettingsPanel pending={pending} />}
      <div className="relative h-full min-w-0 flex-1">
        <LazyPage
          fallback={
            <ActivityIndicator className="absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2" />
          }
        >
          <SettingsChangesContext value={changes}>
            <Outlet />
          </SettingsChangesContext>
        </LazyPage>
      </div>
    </div>
  );
}
