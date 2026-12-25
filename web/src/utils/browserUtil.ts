import { t } from "i18next";
import { toast } from "sonner";

export async function shareOrCopy(url: string, title?: string) {
  if (window.isSecureContext && "share" in navigator) {
    navigator.share({
      url: url,
      title: title,
    });
  } else {
    if (!(await copy(url))) {
      toast.error(t("error.copyFailed", { ns: "common" }));
      return;
    }
    toast.success(t("toast.copyUrlToClipboard", { ns: "common" }), {
      position: "top-center",
    });
  }
}

export async function copy(text: string, { fallbackToPrompt = false } = {}) {
  if (navigator.clipboard?.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch {
      // Clipboard access may be refused inside an iframe.
    }
  }

  // Local HTTP installations cannot use the asynchronous clipboard API.
  const active = document.activeElement;
  const root =
    active?.closest('[role="dialog"], dialog') ??
    document.fullscreenElement ??
    document.body;
  const input = document.createElement("textarea");
  input.value = text;
  input.style.cssText =
    "position:fixed;top:0;left:0;opacity:0;pointer-events:none";
  try {
    root.appendChild(input);
    input.select();
    if (document.execCommand("copy")) return true;
  } catch {
    // The browser may also disable the legacy command.
  } finally {
    input.remove();
    if (active instanceof HTMLElement) active.focus({ preventScroll: true });
  }
  if (fallbackToPrompt)
    window.prompt(t("error.copyFailed", { ns: "common" }), text);
  return false;
}

export function scrollIntoViewIfNeeded(
  element: Element,
  options: ScrollIntoViewOptions,
) {
  const rect = element.getBoundingClientRect();
  const scroll = () =>
    element.scrollIntoView({ block: "center", inline: "nearest", ...options });
  if (
    rect.left < 0 ||
    rect.top < 0 ||
    rect.right > innerWidth ||
    rect.bottom > innerHeight
  )
    return scroll();

  // An item can be inside the viewport but clipped by a nested timeline.
  for (
    let parent = element.parentElement;
    parent;
    parent = parent.parentElement
  ) {
    const { overflowX, overflowY } = getComputedStyle(parent);
    if (overflowX === "visible" && overflowY === "visible") continue;
    const bounds = parent.getBoundingClientRect();
    const left = bounds.left + parent.clientLeft;
    const top = bounds.top + parent.clientTop;
    if (
      (overflowX !== "visible" &&
        (rect.left < left || rect.right > left + parent.clientWidth)) ||
      (overflowY !== "visible" &&
        (rect.top < top || rect.bottom > top + parent.clientHeight))
    )
      return scroll();
  }
}
