import { useSyncExternalStore } from "react";

// Keep the device class stable when rotating a phone or resizing a desktop.
const ua = navigator.userAgent;
const desktopIPad =
  navigator.platform === "MacIntel" && navigator.maxTouchPoints > 1;
export const isIOS = desktopIPad || /iPad|iPhone|iPod/.test(ua);
export const isAndroid = /Android/.test(ua);
export const isTablet =
  desktopIPad ||
  /iPad|Tablet|Kindle|Silk\//.test(ua) ||
  (isAndroid && !/Mobile/.test(ua));
export const isMobileOnly =
  !isTablet && /Mobi|iPhone|iPod|Android|Windows Phone/.test(ua);
export const isMobile = isMobileOnly || isTablet;
export const isDesktop = !isMobile;
export const isMacOs = !isIOS && /Macintosh/.test(ua);
export const isFirefox = /Firefox\/|FxiOS\//.test(ua);
export const isChrome =
  /Chrome\/|CriOS\//.test(ua) && !/Edg|OPR\/|SamsungBrowser|; wv\)/.test(ua);
export const isSafari =
  /Safari\//.test(ua) &&
  !/Chrome|Chromium|CriOS|FxiOS|Edg|OPiOS|Android/.test(ua);

function subscribe(listener: () => void) {
  window.addEventListener("resize", listener);
  return () => window.removeEventListener("resize", listener);
}

export function useMobileOrientation() {
  const isPortrait = useSyncExternalStore(
    subscribe,
    () => window.innerWidth <= window.innerHeight,
  );
  return { isPortrait };
}

export function useSidePanel() {
  return useSyncExternalStore(subscribe, () => window.innerWidth >= 1024);
}
