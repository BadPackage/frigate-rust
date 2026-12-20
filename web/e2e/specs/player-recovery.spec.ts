import { test, expect } from "@playwright/test";
import { build } from "esbuild";

// Mount the real players with controllable media events and no camera.
test.beforeEach(async ({ page }) => {
  await page.clock.install();
  await page.route("**/player-test", (route) =>
    route.fulfill({ contentType: "text/html", body: "<body></body>" }),
  );
  await page.goto("/player-test");
});

async function playerScript(source: string) {
  const bundle = await build({
    stdin: { contents: source, loader: "tsx", resolveDir: process.cwd() },
    bundle: true,
    write: false,
    jsx: "automatic",
    define: { "import.meta.env": "{}", "process.env.NODE_ENV": '"production"' },
  });
  return bundle.outputFiles[0].text;
}

test("WebRTC retries a cold camera and bounds retries after idle @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import WebRTCPlayer from "./src/components/player/WebRTCPlayer";
    window.WebSocket = class extends EventTarget {
      constructor() { super(); window.socket = this; }
      close() { this.dispatchEvent(new Event("close")); }
    };
    let count = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        this.id = ++count;
        document.body.dataset.peers = count;
      }
      async getStats() {
        return this.id === 2 ? [{ type: "inbound-rtp", kind: "video", framesDecoded: Date.now() }] : [];
      }
    };
    const root = createRoot(document.body);
    window.play = (enabled) => root.render(<WebRTCPlayer camera="test"
      playbackEnabled={enabled} onError={(error) => document.body.dataset.error = error} />);
    window.play(true);
  `),
  });
  const body = page.locator("body");
  await expect(body).toHaveAttribute("data-peers", "1");
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-peers", "2");
  await page.clock.runFor(6000);
  await expect(body).not.toHaveAttribute("data-error");
  await expect(body).toHaveAttribute("data-peers", "2");

  const playback = (enabled: boolean) =>
    page.evaluate(
      (on) => (window as Window & { play: (on: boolean) => void }).play(on),
      enabled,
    );
  await playback(false);
  await page.clock.runFor(10000);
  await playback(true);
  await expect(body).toHaveAttribute("data-peers", "3");
  for (const peer of ["4", "5"]) {
    await page.clock.runFor(6000);
    await expect(body).toHaveAttribute("data-peers", peer);
  }
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-error", "stalled");
  await expect(body).toHaveAttribute("data-peers", "5");

  // A rejected offer cannot recover by waiting for a frame.
  await playback(false);
  await page.clock.runFor(1000);
  await playback(true);
  await expect(body).toHaveAttribute("data-peers", "6");
  await page.evaluate(() => {
    const { socket } = window as Window & { socket: WebSocket };
    socket.dispatchEvent(
      new MessageEvent("message", {
        data: JSON.stringify({ type: "error", value: "codecs not matched" }),
      }),
    );
  });
  await expect(body).toHaveAttribute("data-error", "webrtc-codec");
});

test("WebRTC lets go of the microphone when talk signaling drops @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import WebRTCPlayer from "./src/components/player/WebRTCPlayer";
    window.sockets = [];
    window.WebSocket = class extends EventTarget {
      constructor() { super(); window.sockets.push(this); }
      close() {}
    };
    navigator.mediaDevices.getUserMedia = async () => {
      const stream = new AudioContext().createMediaStreamDestination().stream;
      window.mic = stream.getAudioTracks()[0];
      return stream;
    };
    createRoot(document.body).render(<WebRTCPlayer camera="test" microphoneEnabled
      onMicrophoneError={(error) => document.body.dataset.micError = error} />);
  `),
  });
  const body = page.locator("body");
  await page.waitForFunction(
    () => (window as Window & { sockets: WebSocket[] }).sockets.length === 2,
  );
  await page.evaluate(() => {
    const { sockets } = window as Window & { sockets: WebSocket[] };
    sockets[1].dispatchEvent(new Event("close"));
  });
  await expect(body).toHaveAttribute("data-mic-error", "disconnected");
  expect(
    await page.evaluate(
      () => (window as Window & { mic: MediaStreamTrack }).mic.readyState,
    ),
  ).toBe("ended");
});

test("A stream the browser can't decode over WebRTC is not retried @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import LivePlayer from "./src/components/player/LivePlayer";
    import { WsSendContext } from "./src/api/wsContext";
    import { useState } from "react";
    window.WebSocket = class extends EventTarget {
      constructor() { super(); window.socket = this; }
      close() {}
    };
    let count = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        document.body.dataset.peers = ++count;
      }
    };
    function Camera() {
      const [mode, setMode] = useState("webrtc");
      return <LivePlayer streamName="test" preferredLiveMode={mode}
        cameraConfig={{name: "test", live: {streams: {Main:"test"}}, detect: {width:640,height:480}}}
        showStillWithoutActivity={false}
        onError={() => setMode("jsmpeg")} onResetLiveMode={() => setMode("webrtc")} />;
    }
    createRoot(document.body).render(<WsSendContext value={() => {}}><Camera /></WsSendContext>);
  `),
  });
  const body = page.locator("body");
  await expect(body).toHaveAttribute("data-peers", "1");
  await page.evaluate(() => {
    const { socket } = window as Window & { socket: WebSocket };
    socket.dispatchEvent(
      new MessageEvent("message", {
        data: JSON.stringify({
          type: "error",
          value: "codecs not matched: the browser can't play H265",
        }),
      }),
    );
  });
  await expect(page.locator("video")).toHaveCount(0);
  await page.clock.runFor(120000);
  await expect(body).toHaveAttribute("data-peers", "1");
});

test("WebRTC retries after a disconnected peer and a first-frame timeout @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import LivePlayer from "./src/components/player/LivePlayer";
    import { WsSendContext } from "./src/api/wsContext";
    import { useState } from "react";
    window.WebSocket = class extends EventTarget { close() {} };
    let count = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        this.id = ++count;
        document.body.dataset.peers = count;
        window.peer = this;
      }
      async getStats() {
        return [{ type: "inbound-rtp", kind: "video", framesDecoded: this.id === 2 ? undefined : Date.now() }];
      }
    };
    function Camera() {
      const [mode, setMode] = useState("webrtc");
      return <LivePlayer streamName="test" preferredLiveMode={mode}
        cameraConfig={{name: "test", live: {streams: {Main:"test"}}, detect: {width:640,height:480}}}
        showStillWithoutActivity={false}
        onError={() => setMode("jsmpeg")} onResetLiveMode={() => setMode("webrtc")} />;
    }
    createRoot(document.body).render(<WsSendContext value={() => {}}><Camera /></WsSendContext>);
  `),
  });
  const body = page.locator("body");
  await expect(body).toHaveAttribute("data-peers", "1");
  await page.clock.runFor(1500);
  await page.evaluate(() => {
    const { peer } = window as Window & { peer: RTCPeerConnection };
    Object.defineProperty(peer, "connectionState", { value: "disconnected" });
    peer.dispatchEvent(new Event("connectionstatechange"));
  });
  await page.clock.runFor(2000);
  await expect(body).toHaveAttribute("data-peers", "1");
  await page.clock.runFor(2000);
  await expect(body).toHaveAttribute("data-peers", "2");
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-peers", "3");
  await page.clock.runFor(6000);
  await page.locator("video").dispatchEvent("loadeddata");
  await expect(page.locator("video")).not.toHaveClass(/hidden/);
  await page.evaluate(() => {
    const { peer } = window as Window & { peer: RTCPeerConnection };
    Object.defineProperty(peer, "connectionState", { value: "failed" });
    peer.dispatchEvent(new Event("connectionstatechange"));
  });
  await expect(page.locator("video")).toHaveCount(0);
  await page.clock.runFor(16000);
  await expect(body).toHaveAttribute("data-peers", "4");
  await page.clock.runFor(45000);
  await expect(body).toHaveAttribute("data-peers", "4");
});

test("WebRTC retries signaling that drops or a peer the server ended @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import WebRTCPlayer from "./src/components/player/WebRTCPlayer";
    window.WebSocket = class extends EventTarget {
      constructor() { super(); window.socket = this; }
      close() { this.dispatchEvent(new Event("close")); }
    };
    let count = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        document.body.dataset.peers = ++count;
      }
      async getStats() {
        return [{ type: "inbound-rtp", kind: "video", framesDecoded: Date.now() }];
      }
    };
    createRoot(document.body).render(<WebRTCPlayer camera="test"
      onError={(error) => document.body.dataset.error = error} />);
  `),
  });
  const body = page.locator("body");
  const socket = (data?: string) =>
    page.evaluate((message) => {
      const { socket } = window as Window & { socket: WebSocket };
      socket.dispatchEvent(
        message === undefined
          ? new Event("close")
          : new MessageEvent("message", { data: message }),
      );
    }, data);

  await expect(body).toHaveAttribute("data-peers", "1");
  await socket();
  await page.clock.runFor(500);
  await expect(body).toHaveAttribute("data-peers", "1");
  await page.clock.runFor(1000);
  await expect(body).toHaveAttribute("data-peers", "2");
  await socket(
    JSON.stringify({ type: "webrtc/closed", value: "disconnected" }),
  );
  await page.clock.runFor(1500);
  await expect(body).toHaveAttribute("data-peers", "3");
  await expect(body).not.toHaveAttribute("data-error");
  await socket();
  await page.clock.runFor(1500);
  await expect(body).toHaveAttribute("data-error", "startup");
  await expect(body).toHaveAttribute("data-peers", "3");
});

test("WebRTC lets go of a hidden page after a grace period @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import WebRTCPlayer from "./src/components/player/WebRTCPlayer";
    window.WebSocket = class extends EventTarget { close() {} };
    let count = 0;
    let open = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        document.body.dataset.peers = ++count;
        document.body.dataset.open = ++open;
      }
      close() {
        super.close();
        document.body.dataset.open = --open;
      }
      async getStats() {
        return [{ type: "inbound-rtp", kind: "video", framesDecoded: Date.now() }];
      }
    };
    createRoot(document.body).render(<WebRTCPlayer camera="test" />);
  `),
  });
  const body = page.locator("body");
  const visibility = (state: "hidden" | "visible") =>
    page.evaluate((value) => {
      Object.defineProperty(document, "visibilityState", {
        value,
        configurable: true,
      });
      document.dispatchEvent(new Event("visibilitychange"));
    }, state);

  await expect(body).toHaveAttribute("data-open", "1");
  await visibility("hidden");
  await page.clock.runFor(2000);
  await visibility("visible");
  await page.clock.runFor(4000);
  await expect(body).toHaveAttribute("data-open", "1");
  await expect(body).toHaveAttribute("data-peers", "1");

  await visibility("hidden");
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-open", "0");
  await visibility("visible");
  await expect(body).toHaveAttribute("data-peers", "2");
  await expect(body).toHaveAttribute("data-open", "1");

  await page.locator("video").dispatchEvent("enterpictureinpicture");
  await visibility("hidden");
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-open", "1");
  await page.locator("video").dispatchEvent("leavepictureinpicture");
  await page.clock.runFor(6000);
  await expect(body).toHaveAttribute("data-open", "0");
});

test("A stream that keeps failing is retried on a growing delay @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import LivePlayer from "./src/components/player/LivePlayer";
    import { WsSendContext } from "./src/api/wsContext";
    import { useState } from "react";
    window.WebSocket = class extends EventTarget { close() {} };
    let count = 0;
    window.RTCPeerConnection = class extends RTCPeerConnection {
      constructor(config) {
        super(config);
        document.body.dataset.peers = ++count;
      }
      async getStats() {
        return [];
      }
    };
    function Camera() {
      const [mode, setMode] = useState("webrtc");
      return <LivePlayer streamName="test" preferredLiveMode={mode}
        cameraConfig={{name: "test", live: {streams: {Main:"test"}}, detect: {width:640,height:480}}}
        showStillWithoutActivity={false}
        onError={() => setMode("jsmpeg")} onResetLiveMode={() => setMode("webrtc")} />;
    }
    createRoot(document.body).render(<WsSendContext value={() => {}}><Camera /></WsSendContext>);
  `),
  });
  const body = page.locator("body");
  const video = page.locator("video");

  await expect(body).toHaveAttribute("data-peers", "1");
  await page.clock.runFor(17000);
  await expect(body).toHaveAttribute("data-peers", "3");
  await expect(video).toHaveCount(0);
  await page.clock.runFor(12000);
  await expect(body).toHaveAttribute("data-peers", "3");
  await page.clock.runFor(4000);
  await expect(body).toHaveAttribute("data-peers", "4");
  await page.clock.runFor(16000);
  await expect(body).toHaveAttribute("data-peers", "6");
  await page.clock.runFor(5000);
  await expect(video).toHaveCount(0);
  await page.clock.runFor(24000);
  await expect(body).toHaveAttribute("data-peers", "6");
  await page.clock.runFor(7000);
  await expect(body).toHaveAttribute("data-peers", "7");
});

test("Review keeps full frames after a brief wait at 4x @mobile", async ({
  page,
}) => {
  await page.addScriptTag({
    content: await playerScript(`
    import { createRoot } from "react-dom/client";
    import { createRef } from "react";
    import { MemoryRouter } from "react-router-dom";
    import Hls from "hls.js";
    import HlsVideoPlayer from "./src/components/player/HlsVideoPlayer";
    Hls.prototype.attachMedia = function(video) {
      Object.defineProperty(video, "paused", {value: false});
      document.body.dataset.ready = "true";
    };
    Hls.prototype.loadSource = function() {
      window.segment = () => {
        let url = "test.m4s";
        this.config.xhrSetup({open: (_, target) => url = target}, url);
        return url;
      };
    };
    createRoot(document.body).render(<MemoryRouter><HlsVideoPlayer videoRef={createRef()}
      visible frigateControls={false} currentSource={{playlist: "test.m3u8"}} />
      </MemoryRouter>);
  `),
  });
  await expect(page.locator("body")).toHaveAttribute("data-ready", "true");
  const video = page.locator("video");
  const rate = (value: number) =>
    video.evaluate((v: HTMLVideoElement, speed) => {
      v.playbackRate = speed;
      v.dispatchEvent(new Event("ratechange"));
    }, value);
  const segment = () =>
    page.evaluate(() =>
      (window as Window & { segment: () => string }).segment(),
    );
  await rate(16);
  await video.dispatchEvent("playing");
  await video.dispatchEvent("waiting");
  await page.clock.runFor(700);
  expect(await segment()).toBe("test.m4s?keyframes=1");
  await rate(0.5);
  await video.dispatchEvent("playing");
  expect(await segment()).toBe("test.m4s");
  await page.clock.runFor(1500);
  await rate(4);
  await video.dispatchEvent("waiting");
  await page.clock.runFor(100);
  await video.dispatchEvent("playing");
  await page.clock.runFor(700);
  expect(await segment()).toBe("test.m4s");
});
