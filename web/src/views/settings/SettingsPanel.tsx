import { useState } from "react";
import { Link, useLocation, useNavigate } from "react-router-dom";
import { useTranslation } from "react-i18next";
import type { IconType } from "react-icons";
import { LuChevronRight, LuFileCode, LuSearch } from "react-icons/lu";
import { Input } from "@/components/ui/input";
import { useIsAdmin } from "@/hooks/use-is-admin";
import useSystemSections, { systemUrl } from "@/hooks/use-system-sections";
import { cn } from "@/lib/utils";
import {
  canOpenSetting,
  settingsPages,
  settingsTopics,
  settingUrl,
  topicNames,
  type SettingsTopic,
  type SettingsType,
} from "@/types/settings";
import { topicIcons } from "./topicIcons";
import { useSettingsLocation } from "./use-settings-location";

function PanelLink({
  to,
  label,
  selected,
  Icon,
  ariaLabel,
  modified,
}: {
  to: string;
  label: string;
  selected: boolean;
  Icon?: IconType;
  ariaLabel?: string;
  modified?: string;
}) {
  return (
    <Link
      to={to}
      aria-label={ariaLabel}
      aria-current={selected ? "page" : undefined}
      data-state={selected ? "on" : "off"}
      className={cn(
        "flex items-center gap-2.5 rounded-lg px-2.5 py-1.5 text-sm",
        selected
          ? "bg-selected/15 font-medium text-primary"
          : "text-primary-variant hover:bg-secondary hover:text-primary",
      )}
    >
      {Icon && (
        <Icon className={cn("size-4 shrink-0", selected && "text-selected")} />
      )}
      <span className="min-w-0 flex-1 truncate">{label}</span>
      {modified && (
        <span
          role="img"
          aria-label={modified}
          title={modified}
          className="size-2 shrink-0 rounded-full bg-unsaved"
        />
      )}
    </Link>
  );
}

export default function SettingsPanel({
  pending,
}: {
  pending: Set<SettingsType>;
}) {
  const { t } = useTranslation(["views/settings", "views/system", "common"]);
  const navigate = useNavigate();
  const { pathname } = useLocation();
  const isAdmin = useIsAdmin();
  const { page, topic, query, camera } = useSettingsLocation();
  const { visible, current } = useSystemSections();
  const [toggled, setToggled] = useState<{
    topic?: SettingsTopic;
    from?: SettingsTopic;
  }>();
  const openTopic = toggled && toggled.from === topic ? toggled.topic : topic;
  const unsaved = t("menuDot.unsaved");
  const title = t("menu.settings", { ns: "common" });

  return (
    <nav
      aria-label={title}
      className="flex h-full w-72 shrink-0 flex-col border-r border-secondary bg-background_alt"
    >
      <div className="space-y-3 px-3 pt-4 pb-3">
        <div className="px-1 text-lg font-semibold tracking-tight">{title}</div>
        <div className="relative">
          <LuSearch className="pointer-events-none absolute top-1/2 left-3 size-4 -translate-y-1/2 text-muted-foreground" />
          <Input
            type="search"
            className="h-9 rounded-lg pl-9"
            aria-label={t("directory.search")}
            placeholder={t("directory.search")}
            value={query}
            onChange={(event) => {
              const next = new URLSearchParams();
              if (camera) next.set("camera", camera);
              if (event.target.value) next.set("q", event.target.value);
              navigate("/settings?" + next, { replace: !!query });
            }}
          />
        </div>
      </div>
      <div className="space-y-0.5 scrollbar-container min-h-0 flex-1 overflow-y-auto px-3 pb-4">
        {!isAdmin &&
          settingsPages
            .filter(({ key }) => canOpenSetting(key, false))
            .map(({ key, topic: id }) => (
              <PanelLink
                key={key}
                to={settingUrl(key)}
                label={t("menu." + key)}
                selected={page?.key === key}
                Icon={topicIcons[id]}
              />
            ))}
        {isAdmin &&
          topicNames.map((id) => {
            const Icon = topicIcons[id];
            const open = id === openTopic;
            const modified = settingsPages.some(
              (item) => item.topic === id && pending.has(item.key),
            );
            return (
              <div key={id}>
                <button
                  type="button"
                  aria-expanded={open}
                  onClick={() =>
                    setToggled({ from: topic, topic: open ? undefined : id })
                  }
                  className={cn(
                    "flex w-full items-center gap-2.5 rounded-lg px-2.5 py-2 text-left text-sm font-medium hover:bg-secondary",
                    id === topic ? "text-primary" : "text-primary-variant",
                  )}
                >
                  <Icon
                    className={cn(
                      "size-4 shrink-0",
                      id === topic && "text-selected",
                    )}
                  />
                  <span className="min-w-0 flex-1 truncate">
                    {t("directory." + id + ".title")}
                  </span>
                  {modified && !open && (
                    <span
                      role="img"
                      aria-label={unsaved}
                      title={unsaved}
                      className="size-2 shrink-0 rounded-full bg-unsaved"
                    />
                  )}
                  <LuChevronRight
                    className={cn(
                      "size-4 shrink-0 text-muted-foreground transition-transform",
                      open && "rotate-90",
                    )}
                  />
                </button>
                {open && (
                  <div className="my-0.5 space-y-0.5 ml-4 border-l border-secondary pl-2">
                    {settingsTopics[id].map((row) => {
                      const key =
                        (page?.level === "camera" && row.camera) ||
                        row.global ||
                        row.camera;
                      if (!key) return null;
                      return (
                        <PanelLink
                          key={key}
                          to={settingUrl(key, camera)}
                          label={t("menu." + key)}
                          selected={page?.row === row}
                          modified={
                            (row.global && pending.has(row.global)) ||
                            (row.camera && pending.has(row.camera))
                              ? unsaved
                              : undefined
                          }
                        />
                      );
                    })}
                  </div>
                )}
              </div>
            );
          })}
        {isAdmin && (
          <div className="space-y-0.5 mt-3 border-t border-secondary pt-3">
            <div className="px-2.5 pb-1 text-xs font-medium text-muted-foreground">
              {t("menu.system", { ns: "common" })}
            </div>
            {visible.map(([id, Icon]) => {
              const label =
                id === "logs"
                  ? t("menu.systemLogs", { ns: "common" })
                  : t(id + ".title", { ns: "views/system" });
              return (
                <PanelLink
                  key={id}
                  to={systemUrl(id)}
                  label={label}
                  ariaLabel={t("selectItem", { ns: "common", item: label })}
                  selected={current === id}
                  Icon={Icon}
                />
              );
            })}
            <PanelLink
              to="/config"
              label={t("menu.configurationEditor", { ns: "common" })}
              selected={pathname.startsWith("/config")}
              Icon={LuFileCode}
            />
          </div>
        )}
      </div>
    </nav>
  );
}
