import { createContext, useContext } from "react";
import type { useSettingsChanges } from "./use-settings-changes";

export const SettingsChangesContext = createContext<
  ReturnType<typeof useSettingsChanges> | undefined
>(undefined);

export function useSharedSettingsChanges() {
  const changes = useContext(SettingsChangesContext);
  if (!changes) throw new Error("Settings must be rendered inside Manage");
  return changes;
}
