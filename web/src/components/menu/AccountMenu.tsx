import { type ReactNode, useState } from "react";
import { Link } from "react-router-dom";
import { useTranslation } from "react-i18next";
import useSWR from "swr";
import { toast } from "sonner";
import type { IconType } from "react-icons";
import {
  LuActivity,
  LuCheck,
  LuFileCode,
  LuGithub,
  LuKeyRound,
  LuLifeBuoy,
  LuLogOut,
  LuMenu,
  LuMessageSquare,
  LuMonitor,
  LuMoon,
  LuRotateCw,
  LuScanFace,
  LuSettings,
  LuSlidersHorizontal,
  LuSun,
} from "react-icons/lu";
import { PackageQuestionMark } from "lucide-react";
import apiClient from "@/api/client";
import { baseUrl } from "@/api/baseUrl";
import { useRestart } from "@/api/ws";
import RestartDialog from "@/components/overlay/dialog/RestartDialog";
import SetPasswordDialog from "@/components/overlay/SetPasswordDialog";
import {
  Drawer,
  DrawerClose,
  DrawerContent,
  DrawerDescription,
  DrawerTitle,
  DrawerTrigger,
} from "@/components/ui/drawer";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { useTheme } from "@/context/theme-provider";
import { useDocDomain } from "@/hooks/use-doc-domain";
import { useIsAdmin } from "@/hooks/use-is-admin";
import { cn } from "@/lib/utils";
import type { FrigateConfig } from "@/types/frigateConfig";
import type { ProfilesApiResponse } from "@/types/profile";
import { settingUrl } from "@/types/settings";
import { isDesktop } from "@/utils/device";
import { getProfileColor } from "@/utils/profileColors";

const themes = [
  ["light", LuSun, "menu.darkMode.light"],
  ["dark", LuMoon, "menu.darkMode.dark"],
  ["system", LuMonitor, "menu.withSystem"],
] as const;

const itemClass =
  "flex w-full cursor-pointer items-center gap-3 rounded-md px-2 text-left text-sm";

function Item({
  Icon,
  label,
  to,
  href,
  external,
  onSelect,
  children,
}: {
  Icon?: IconType | typeof PackageQuestionMark;
  label: string;
  to?: string;
  href?: string;
  external?: boolean;
  onSelect?: () => void;
  children?: ReactNode;
}) {
  const className = cn(itemClass, isDesktop ? "py-2" : "py-2.5");
  const content = children ?? (
    <>
      {Icon && <Icon className="size-4 shrink-0 text-primary-variant" />}
      <span className="truncate">{label}</span>
    </>
  );
  const element = to ? (
    <Link to={to}>{content}</Link>
  ) : href ? (
    <a
      href={href}
      target={external ? "_blank" : undefined}
      rel={external ? "noopener noreferrer" : undefined}
    >
      {content}
    </a>
  ) : (
    <button type="button">{content}</button>
  );
  return isDesktop ? (
    <DropdownMenuItem
      asChild
      aria-label={label}
      className={className}
      onSelect={onSelect}
    >
      {element}
    </DropdownMenuItem>
  ) : (
    <DrawerClose
      asChild
      aria-label={label}
      className={className}
      onClick={onSelect}
    >
      {element}
    </DrawerClose>
  );
}

function Group({ label, children }: { label?: string; children: ReactNode }) {
  return (
    <div
      role="group"
      aria-label={label}
      className="border-t border-primary/10 p-1.5"
    >
      {label && (
        <div className="px-2 pt-1 pb-1.5 text-xs font-medium text-muted-foreground">
          {label}
        </div>
      )}
      {children}
    </div>
  );
}

function ThemePicker() {
  const { t } = useTranslation(["common"]);
  const { theme, setTheme } = useTheme();
  return (
    <div className="grid grid-cols-3 gap-1 rounded-lg bg-primary/5 p-1">
      {themes.map(([id, Icon, key]) => {
        const button = (
          <button
            type="button"
            className={cn(
              "flex cursor-pointer items-center justify-center gap-1.5 rounded-md px-2 py-1.5 text-xs",
              theme === id
                ? "bg-selected font-medium text-selected-foreground focus:bg-selected focus:text-selected-foreground"
                : "text-primary-variant",
            )}
            onClick={isDesktop ? undefined : () => setTheme(id)}
            aria-pressed={isDesktop ? undefined : theme === id}
          >
            <Icon className="size-3.5" />
            {t(key)}
          </button>
        );
        return isDesktop ? (
          <DropdownMenuItem
            key={id}
            asChild
            role="menuitemradio"
            aria-checked={theme === id}
            onSelect={(event) => {
              event.preventDefault();
              setTheme(id);
            }}
          >
            {button}
          </DropdownMenuItem>
        ) : (
          <div key={id} className="grid">
            {button}
          </div>
        );
      })}
    </div>
  );
}

function ProfileItems() {
  const { t } = useTranslation(["views/settings"]);
  const { data, mutate } = useSWR<ProfilesApiResponse>("profiles");
  const profiles = data?.profiles ?? [];
  if (!profiles.length) return null;

  const names = profiles.map(({ name }) => name).sort();
  const options = [
    { name: null, label: t("profiles.baseConfig") },
    ...profiles.map((item) => ({
      name: item.name,
      label: item.friendly_name || item.name,
    })),
  ];

  const activate = async (name: string | null, label: string) => {
    try {
      await apiClient.put("camera/*/set/profile", { value: name ?? "none" });
      await mutate();
      toast.success(
        name
          ? t("profiles.activated", { profile: label })
          : t("profiles.deactivated"),
        { position: "top-center" },
      );
    } catch {
      toast.error(t("profiles.activateFailed"), { position: "top-center" });
    }
  };

  return (
    <Group label={t("menu.profiles")}>
      {options.map(({ name, label }) => (
        <Item
          key={name ?? ""}
          label={label}
          onSelect={() => activate(name, label)}
        >
          <span
            className={cn(
              "mx-1 size-2 shrink-0 rounded-full",
              name
                ? getProfileColor(name, names).dot
                : "border border-muted-foreground",
            )}
          />
          <span className="min-w-0 flex-1 truncate">{label}</span>
          {(data?.active_profile ?? null) === name && (
            <LuCheck
              className="size-4 shrink-0 text-selected"
              aria-label={t("profiles.active")}
            />
          )}
        </Item>
      ))}
    </Group>
  );
}

export default function AccountMenu({
  className,
  large,
}: {
  className?: string;
  large?: boolean;
}) {
  const { t } = useTranslation(["common", "views/settings"]);
  const { getLocaleDocUrl } = useDocDomain();
  const { data: user } = useSWR<{ username?: string; role?: string }>(
    "profile",
  );
  const { data: config } = useSWR<FrigateConfig>("config");
  const isAdmin = useIsAdmin();
  const { send: sendRestart } = useRestart();
  const [restartOpen, setRestartOpen] = useState(false);
  const [passwordOpen, setPasswordOpen] = useState(false);
  const [passwordError, setPasswordError] = useState<string | null>(null);
  const [savingPassword, setSavingPassword] = useState(false);

  const signedIn = !!user?.username && user.username !== "anonymous";
  const username = user?.username || t("menu.user.anonymous");
  const label = t(isDesktop ? "menu.user.account" : "menu.more");
  const logoutUrl = config?.proxy?.logout_url || `${baseUrl}api/logout`;
  const hasChatAgent = Object.values(config?.genai ?? {}).some((agent) =>
    agent?.roles?.includes("chat"),
  );

  const savePassword = async (password: string, oldPassword?: string) => {
    if (!signedIn) return;
    setSavingPassword(true);
    try {
      await apiClient.put(`users/${user.username}/password`, {
        password,
        old_password: oldPassword,
      });
      setPasswordOpen(false);
      setPasswordError(null);
      toast.success(
        t("users.toast.success.updatePassword", { ns: "views/settings" }),
        { position: "top-center" },
      );
    } catch (error) {
      const data = (
        error as { response?: { data?: { message?: string; detail?: string } } }
      ).response?.data;
      setPasswordError(data?.message || data?.detail || "Unknown error");
    } finally {
      setSavingPassword(false);
    }
  };

  const avatar = (
    <span className="grid size-9 shrink-0 place-items-center rounded-full bg-selected/15 text-sm font-semibold text-selected uppercase">
      {username.charAt(0)}
    </span>
  );

  const body = (
    <>
      <div className="flex items-center gap-3 px-3 py-3">
        {avatar}
        <div className="min-w-0">
          <div className="truncate text-sm font-semibold">{username}</div>
          {user?.role && (
            <div className="truncate text-xs text-muted-foreground">
              {t("role." + user.role, { defaultValue: user.role })}
            </div>
          )}
        </div>
      </div>
      {!isDesktop && (
        <Group>
          <Item Icon={LuSettings} label={t("menu.settings")} to="/settings" />
          {isAdmin && (
            <>
              <Item
                Icon={LuActivity}
                label={t("menu.systemOverview")}
                to="/system"
              />
              <Item
                Icon={LuFileCode}
                label={t("menu.configurationEditor")}
                to="/config"
              />
              {config?.face_recognition.enabled && (
                <Item
                  Icon={LuScanFace}
                  label={t("menu.faceLibrary")}
                  to="/faces"
                />
              )}
              <Item
                Icon={PackageQuestionMark}
                label={t("menu.classification")}
                to="/classification"
              />
              {hasChatAgent && (
                <Item
                  Icon={LuMessageSquare}
                  label={t("menu.chat")}
                  to="/chat"
                />
              )}
            </>
          )}
        </Group>
      )}
      {isAdmin && <ProfileItems />}
      <Group label={t("menu.appearance")}>
        <ThemePicker />
        <Item
          Icon={LuSlidersHorizontal}
          label={t("menu.uiSettings", { ns: "views/settings" })}
          to={settingUrl("uiSettings")}
        />
      </Group>
      <Group>
        <Item
          Icon={LuLifeBuoy}
          label={t("menu.documentation.title")}
          href={getLocaleDocUrl("/")}
          external
        />
        <Item
          Icon={LuGithub}
          label="GitHub"
          href="https://github.com/blakeblackshear/frigate"
          external
        />
      </Group>
      <Group>
        {isAdmin && (
          <Item
            Icon={LuRotateCw}
            label={t("menu.restart")}
            onSelect={() => setRestartOpen(true)}
          />
        )}
        {config?.auth?.enabled !== false && signedIn && (
          <Item
            Icon={LuKeyRound}
            label={t("menu.user.setPassword")}
            onSelect={() => setPasswordOpen(true)}
          />
        )}
        <Item Icon={LuLogOut} label={t("menu.user.logout")} href={logoutUrl} />
      </Group>
    </>
  );

  return (
    <>
      {isDesktop ? (
        <DropdownMenu>
          <DropdownMenuTrigger
            aria-label={label}
            title={label}
            className={cn(
              "cursor-pointer rounded-full outline-hidden hover:ring-2 hover:ring-selected/50 focus-visible:ring-2 focus-visible:ring-selected data-[state=open]:ring-2 data-[state=open]:ring-selected",
              className,
            )}
          >
            {avatar}
          </DropdownMenuTrigger>
          <DropdownMenuContent
            side="right"
            align="end"
            sideOffset={12}
            className="scrollbar-container max-h-(--radix-dropdown-menu-content-available-height) w-72 overflow-y-auto rounded-xl p-0"
          >
            {body}
          </DropdownMenuContent>
        </DropdownMenu>
      ) : (
        <Drawer>
          <DrawerTrigger
            aria-label={label}
            className={cn(
              "flex items-center justify-center text-secondary-foreground",
              large && "size-12",
              className,
            )}
          >
            <LuMenu className={cn("md:m-[6px]", large ? "size-6" : "size-5")} />
          </DrawerTrigger>
          <DrawerContent className="max-h-[85dvh]">
            <DrawerTitle className="sr-only">{label}</DrawerTitle>
            <DrawerDescription className="sr-only">{label}</DrawerDescription>
            <div className="scrollbar-container overflow-y-auto px-2">
              {body}
            </div>
          </DrawerContent>
        </Drawer>
      )}
      <RestartDialog
        isOpen={restartOpen}
        onClose={() => setRestartOpen(false)}
        onRestart={() => sendRestart("restart")}
      />
      <SetPasswordDialog
        show={passwordOpen}
        onSave={savePassword}
        onCancel={() => {
          setPasswordOpen(false);
          setPasswordError(null);
        }}
        initialError={passwordError}
        username={user?.username}
        isLoading={savingPassword}
      />
    </>
  );
}
