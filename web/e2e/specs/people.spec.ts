/**
 * Person tracking: the People page and the overlay on a camera's live view.
 */

import { type Page } from "@playwright/test";
import { test, expect } from "../fixtures/frigate-test";

const NOW = Date.now() / 1000;

const PEOPLE = {
  frame_time: NOW,
  people: [
    {
      id: "1-a",
      name: "Alex",
      confidence: 0.87,
      source: "memory",
      candidates: [],
      box: [0.1, 0.4, 0.4, 0.8],
      stationary: true,
      start_time: NOW - 300,
      last_face_time: NOW - 900,
      zones: [],
      path: [
        [[0.8, 0.9], NOW - 1000],
        [[0.3, 0.8], NOW - 900],
      ],
    },
    {
      id: "1-b",
      name: null,
      confidence: null,
      source: null,
      candidates: [{ name: "Sam", likelihood: 0.41 }],
      box: [0.6, 0.2, 0.75, 0.9],
      stationary: false,
      start_time: NOW - 20,
      last_face_time: NOW - 5,
      zones: [],
      path: [],
    },
  ],
  remembered: [],
};

function visit(id: string, name: string | null, start: number) {
  return {
    id,
    label: "person",
    sub_label: name,
    camera: "front_door",
    start_time: start,
    end_time: start + 600,
    false_positive: false,
    zones: [],
    has_clip: true,
    has_snapshot: true,
    data: {
      type: "object",
      score: 0.9,
      top_score: 0.9,
      sub_label_score: name ? 0.93 : undefined,
      path_data: [
        [[0.8, 0.9], start],
        [[0.5, 0.7], start + 5],
        [[0.3, 0.8], start + 10],
      ],
    },
  };
}

async function mockPeople(page: Page) {
  await page.route("**/api/front_door/people", (route) =>
    route.fulfill({ json: PEOPLE }),
  );
}

test.describe("People page @medium @mobile", () => {
  test.beforeEach(async ({ frigateApp }) => {
    await frigateApp.installDefaults({
      config: { face_recognition: { enabled: true } },
      events: [
        visit("e-1", "Alex", NOW - 7200),
        visit("e-3", "Alex", NOW - 6540),
        visit("e-2", null, NOW - 3600),
      ],
    });
    await mockPeople(frigateApp.page);
    await frigateApp.goto("/people");
  });

  test("shows who is there and how likely that is", async ({ frigateApp }) => {
    const { page } = frigateApp;
    await expect(page.getByText("Remembered from earlier")).toBeVisible();
    await expect(page.getByText("87%")).toBeVisible();
    await expect(page.getByText("Maybe Sam (41%)")).toBeVisible();
  });

  test("joins split visits and draws only the picked path", async ({
    frigateApp,
  }) => {
    const { page } = frigateApp;
    const visits = page.locator('a[href^="/explore?event_id="]');
    const paths = page.getByTestId("visit-path").locator("polyline");
    await expect(page.getByTestId("movement-heatmap")).toBeVisible();
    await expect(visits).toHaveCount(2);
    await expect(paths).toHaveCount(0);

    await page.getByRole("button", { name: "Alex", exact: true }).click();
    await expect(visits).toHaveCount(1);

    const visit = page.getByRole("button", { name: /Alex 93% .* 21 min/ });
    await visit.click();
    await expect(paths).toHaveCount(4);
    await visit.click();
    await expect(paths).toHaveCount(0);
  });
});

test("person tracking can be turned on in the live view @medium @desktop", async ({
  frigateApp,
}) => {
  test.skip(frigateApp.isMobile, "Tooltips need a pointer");
  const { page } = frigateApp;
  await frigateApp.installDefaults({
    config: {
      restream: {
        streams: { front_door: ["rtsp://127.0.0.1:8554/front_door"] },
        webrtc: { candidates: [], ice_servers: [] },
      },
    },
  });
  await mockPeople(page);
  await page.route("**/api/restream/streams/**", (route) =>
    route.fulfill({
      json: {
        producers: [{ medias: ["video, recvonly, H264"] }],
        consumers: [],
      },
    }),
  );
  await page.routeWebSocket("**/live/mse/api/ws**", () => {});
  await frigateApp.goto("/#front_door");

  await page.getByRole("button", { name: "Show person tracking" }).click();
  await page.locator("video").dispatchEvent("loadeddata");

  const overlay = page.getByTestId("person-tracking-overlay");
  await expect(overlay).toContainText("Alex 87%");
  await expect(overlay).toContainText("Maybe Sam (41%)");
});
