/**
 * Navigation tests -- CRITICAL tier.
 *
 * Covers sidebar (desktop) / bottombar (mobile) link set, conditional
 * nav items (faces, chat, classification), settings menu navigation,
 * unknown-route redirect to /, and mobile-specific nav behaviors.
 */

import { test, expect } from "../fixtures/frigate-test";
import { BasePage } from "../pages/base.page";

const PRIMARY_ROUTES = ["/review", "/explore", "/export"] as const;

test.describe("Navigation — primary links @critical", () => {
  test("every primary link is visible and navigates", async ({
    frigateApp,
  }) => {
    await frigateApp.goto("/");
    for (const route of PRIMARY_ROUTES) {
      await expect(
        frigateApp.page.locator(`a[href="${route}"]`).first(),
      ).toBeVisible();
    }
    const base = new BasePage(frigateApp.page, !frigateApp.isMobile);
    for (const route of PRIMARY_ROUTES) {
      await base.navigateTo(route);
      await expect(frigateApp.page).toHaveURL(new RegExp(route));
      await expect(frigateApp.page.locator("#pageRoot")).toBeVisible();
    }
  });

  test("logo links home on desktop", async ({ frigateApp }) => {
    test.skip(frigateApp.isMobile, "Sidebar logo is desktop-only");
    await frigateApp.goto("/review");
    await frigateApp.page.locator("aside a[href='/']").first().click();
    await expect(frigateApp.page).toHaveURL(/\/$/);
  });

  test("unknown route redirects to /", async ({ frigateApp }) => {
    await frigateApp.page.goto("/nonexistent-route");
    await frigateApp.page.waitForSelector("#pageRoot", { timeout: 10_000 });
    await expect(frigateApp.page).toHaveURL(/\/$/);
    await expect(
      frigateApp.page.locator("[data-camera='front_door']"),
    ).toBeVisible({ timeout: 10_000 });
  });
});

test.describe("Navigation — conditional items @critical", () => {
  test("/faces is hidden when face_recognition.enabled is false", async ({
    frigateApp,
  }) => {
    await frigateApp.goto("/");
    await expect(
      frigateApp.page.locator('a[href="/faces"]').first(),
    ).toHaveCount(0);
  });

  test("/faces is visible when face_recognition.enabled is true (desktop)", async ({
    frigateApp,
  }) => {
    test.skip(frigateApp.isMobile, "Desktop sidebar");
    await frigateApp.installDefaults({
      config: { face_recognition: { enabled: true } },
    });
    await frigateApp.goto("/");
    await expect(
      frigateApp.page.locator('a[href="/faces"]').first(),
    ).toBeVisible();
  });

  test("/chat is hidden when no agent has the chat role (desktop)", async ({
    frigateApp,
  }) => {
    test.skip(frigateApp.isMobile, "Desktop sidebar");
    await frigateApp.installDefaults({
      config: {
        genai: {
          descriptions_only: {
            provider: "ollama",
            model: "llava",
            roles: ["descriptions"],
          },
        },
      },
    });
    await frigateApp.goto("/");
    await expect(
      frigateApp.page.locator('a[href="/chat"]').first(),
    ).toHaveCount(0);
  });

  test("/chat is visible when an agent has the chat role (desktop)", async ({
    frigateApp,
  }) => {
    test.skip(frigateApp.isMobile, "Desktop sidebar");
    await frigateApp.installDefaults({
      config: {
        genai: {
          chat_agent: {
            provider: "ollama",
            model: "llava",
            roles: ["chat"],
          },
        },
      },
    });
    await frigateApp.goto("/");
    await expect(
      frigateApp.page.locator('a[href="/chat"]').first(),
    ).toBeVisible();
  });

  test("/classification is visible for admin on desktop", async ({
    frigateApp,
  }) => {
    test.skip(frigateApp.isMobile, "Desktop sidebar");
    await frigateApp.goto("/");
    await expect(
      frigateApp.page.locator('a[href="/classification"]').first(),
    ).toBeVisible();
  });
});

test.describe("Navigation — settings panel (desktop) @critical", () => {
  test.skip(
    ({ frigateApp }) => frigateApp.isMobile,
    "The settings side panel is desktop-only",
  );

  const TARGETS = [
    { label: "Select Storage", url: /\/system#storage/ },
    { label: "Select Logs", url: /\/logs/ },
    { label: "Configuration Editor", url: /\/config/ },
  ];

  for (const target of TARGETS) {
    test(`settings → ${target.label} navigates`, async ({ frigateApp }) => {
      await frigateApp.goto("/");
      const gear = frigateApp.page.locator('aside a[href="/settings"]');
      await gear.click();
      await expect(frigateApp.page).toHaveURL(/\/settings$/);
      const panel = frigateApp.page.getByRole("navigation", {
        name: "Settings",
      });
      await panel.getByRole("link", { name: target.label }).click();
      await expect(frigateApp.page).toHaveURL(target.url);
      await expect(panel).toBeVisible();
      await expect(gear).toHaveClass(/bg-selected/);
    });
  }

  test("the account menu holds the theme and personal actions", async ({
    frigateApp,
  }) => {
    const { page } = frigateApp;
    await frigateApp.goto("/");
    await page
      .locator("aside")
      .getByRole("button", { name: "Account" })
      .click();
    await page.getByRole("menuitemradio", { name: "Dark" }).click();
    await expect(page.locator("html")).toHaveClass(/dark/);
    await expect(page.getByRole("menuitem", { name: "Logout" })).toBeVisible();
    await page.getByRole("menuitem", { name: "UI settings" }).click();
    await expect(page).toHaveURL(/page=uiSettings/);
  });
});

test.describe("Navigation — mobile @critical @mobile", () => {
  test("mobile bottombar visible, sidebar not rendered", async ({
    frigateApp,
  }) => {
    test.skip(!frigateApp.isMobile, "Mobile-only");
    await frigateApp.goto("/");
    await expect(frigateApp.page.locator("aside")).toHaveCount(0);
    for (const route of PRIMARY_ROUTES) {
      await expect(
        frigateApp.page.locator(`a[href="${route}"]`).first(),
      ).toBeVisible();
    }
  });

  test("mobile nav survives route change", async ({ frigateApp }) => {
    test.skip(!frigateApp.isMobile, "Mobile-only");
    await frigateApp.goto("/");
    const reviewLink = frigateApp.page.locator('a[href="/review"]').first();
    await reviewLink.click();
    await expect(frigateApp.page).toHaveURL(/\/review/);
    await expect(
      frigateApp.page.locator('a[href="/review"]').first(),
    ).toBeVisible();
  });

  test("the menu drawer dismisses on a downward drag", async ({
    frigateApp,
  }) => {
    test.skip(!frigateApp.isMobile, "Mobile-only");
    const { page } = frigateApp;
    await frigateApp.goto("/");
    const menu = page.getByRole("button", { name: "Menu", exact: true });
    await menu.click();
    const drawer = page.getByRole("dialog");
    const handle = drawer.getByRole("button", { name: "Close", exact: true });
    await handle.hover();
    const box = (await handle.boundingBox())!;
    const x = box.x + box.width / 2;
    const y = box.y + box.height / 2;
    for (const distance of [20, 100]) {
      await page.mouse.move(x, y);
      await page.mouse.down();
      await page.mouse.move(x, y + distance, { steps: 5 });
      await page.mouse.up();
      if (distance === 20)
        await expect(drawer).toHaveAttribute("data-state", "open");
    }
    await expect(drawer).toHaveCount(0);
    await expect(menu).toBeFocused();
  });

  test("the menu drawer reaches settings", async ({ frigateApp }) => {
    test.skip(!frigateApp.isMobile, "Mobile-only");
    const { page } = frigateApp;
    await frigateApp.goto("/");
    await page.getByRole("button", { name: "Menu", exact: true }).click();
    const drawer = page.getByRole("dialog");
    await drawer.getByRole("button", { name: "Light" }).click();
    await expect(page.locator("html")).toHaveClass(/light/);
    await drawer.getByLabel("Settings", { exact: true }).click();
    await expect(page).toHaveURL(/\/settings$/);
    await expect(drawer).toHaveCount(0);
  });

  // iOS 26+ blurs the top of a Home Screen web app unless WebKit finds an
  // opaque, fixed box at least 90% wide, 4px below the top centre
  test("installed app has an opaque fixed strip under the status bar", async ({
    frigateApp,
  }) => {
    test.skip(!frigateApp.isMobile, "Mobile-only");
    await frigateApp.page.addInitScript(() => {
      Object.defineProperty(window.navigator, "standalone", { value: true });
    });
    await frigateApp.goto("/");
    const strip = await frigateApp.page.evaluate(() => {
      // WebKit's hit test ignores pointer-events, elementFromPoint does not
      const x = window.innerWidth / 2;
      const el = Array.from(document.querySelectorAll("body *")).find((e) => {
        const r = e.getBoundingClientRect();
        return (
          getComputedStyle(e).position == "fixed" &&
          r.left <= x &&
          r.right >= x &&
          r.top <= 4 &&
          r.bottom > 6
        );
      });
      if (!el) return null;
      const style = getComputedStyle(el);
      return {
        widthShare: el.getBoundingClientRect().width / window.innerWidth,
        background: style.backgroundColor,
        opacity: style.opacity,
      };
    });
    expect(strip).not.toBeNull();
    expect(strip!.widthShare).toBeGreaterThan(0.9);
    // WebKit blends a colour below 0.75 alpha with the page; require solid
    const alpha = strip!.background.match(/rgba?\(([^)]+)\)/)![1].split(",")[3];
    expect(Number(alpha ?? 1)).toBe(1);
    expect(Number(strip!.opacity)).toBe(1);
  });
});
