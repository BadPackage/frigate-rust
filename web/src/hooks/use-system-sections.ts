import { useLocation } from "react-router-dom";
import useSWR from "swr";
import {
  LuActivity,
  LuHardDrive,
  LuHeartPulse,
  LuScrollText,
  LuSearchCode,
  LuVideo,
} from "react-icons/lu";
import type { FrigateConfig } from "@/types/frigateConfig";

const sections = [
  ["health", LuHeartPulse],
  ["general", LuActivity],
  ["cameras", LuVideo],
  ["storage", LuHardDrive],
  ["enrichments", LuSearchCode],
  ["logs", LuScrollText],
] as const;

export type SystemSection = (typeof sections)[number][0];

export function systemUrl(id: SystemSection) {
  return id === "logs" ? "/logs" : "/system#" + id;
}

export default function useSystemSections() {
  const { pathname, hash } = useLocation();
  const { data: config } = useSWR<FrigateConfig>("config", {
    revalidateOnFocus: false,
  });
  const path = pathname.replace(/\/$/, "");
  const visible = sections.filter(
    ([id]) =>
      id !== "enrichments" ||
      (!config && hash === "#enrichments") ||
      config?.semantic_search.enabled ||
      config?.lpr.enabled ||
      config?.face_recognition.enabled,
  );
  const current: SystemSection | undefined =
    path === "/logs"
      ? "logs"
      : path === "/system"
        ? (visible.find(([id]) => hash === "#" + id)?.[0] ?? "health")
        : undefined;
  return { visible, current };
}
