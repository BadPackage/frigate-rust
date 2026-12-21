import { test, expect } from "@playwright/test";
import { build } from "esbuild";

declare global {
  interface Window {
    testClient: typeof import("../../src/api/client").default;
  }
}

test.beforeEach(async ({ page }) => {
  const bundle = await build({
    stdin: {
      contents:
        'import client from "./src/api/client"; window.testClient = client;',
      resolveDir: process.cwd(),
    },
    bundle: true,
    write: false,
  });
  await page.route("**/client-test", (route) =>
    route.fulfill({
      contentType: "text/html",
      body: '<script>window.baseUrl = "/nvr/"</script>',
    }),
  );
  await page.goto("/client-test");
  await page.addScriptTag({ content: bundle.outputFiles[0].text });
});

test("API client preserves base path, query, headers and DELETE body @mobile", async ({
  page,
}) => {
  await page.route("**/nvr/api/events/**", (route) =>
    route.fulfill({ status: 204 }),
  );
  const request = page.waitForRequest((req) => req.method() === "DELETE");
  const status = await page.evaluate(async () => {
    const result = await window.testClient.delete("/events/?all", {
      data: { event_ids: ["a", "b"] },
      params: { camera: "camera:front", skip: null, reviewed: false },
    });
    return result.status;
  });
  expect(status).toBe(204);
  const sent = await request;
  expect(sent.url()).toContain(
    "/nvr/api/events/?all&camera=camera:front&reviewed=false",
  );
  expect(sent.headers()).toMatchObject({
    "x-csrf-token": "1",
    "x-cache-bypass": "1",
  });
  expect(sent.postDataJSON()).toEqual({ event_ids: ["a", "b"] });
});

test("multipart uploads keep the browser boundary and structured API errors @mobile", async ({
  page,
}) => {
  await page.route("**/nvr/api/upload", (route) =>
    route.fulfill({ status: 409, json: { message: "conflict" } }),
  );
  const request = page.waitForRequest((req) => req.method() === "POST");
  const result = await page.evaluate(async () => {
    const data = new FormData();
    data.append("file", new Blob(["image"]), "image.jpg");
    try {
      await window.testClient.post("upload", data, {
        headers: { "Content-Type": "multipart/form-data" },
      });
    } catch (error) {
      if (!window.testClient.isApiError(error)) throw error;
      return [error.response?.status, error.response?.data.message];
    }
  });
  expect(result).toEqual([409, "conflict"]);
  expect((await request).headers()["content-type"]).toMatch(
    /^multipart\/form-data; boundary=.+/,
  );
});

test("API client cancels requests before sending and times out stalled responses @mobile", async ({
  page,
}) => {
  await page.route("**/nvr/api/slow", () => {});
  const errors = await page.evaluate(async () => {
    const cancelled = new AbortController();
    cancelled.abort();
    return Promise.all([
      window.testClient
        .get("slow", { signal: cancelled.signal })
        .catch((error) => error.name),
      window.testClient
        .get("slow", { timeout: 100 })
        .catch((error) => error.message),
    ]);
  });
  expect(errors).toEqual(["AbortError", "Request timed out"]);
});
