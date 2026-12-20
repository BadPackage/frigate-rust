import { baseUrl } from "@/api/baseUrl";
import {
  LiveHealthSample,
  LivePlayerError,
  PlayerStatsType,
  TwoWayTalkError,
  VideoResolutionType,
} from "@/types/live";
import { FrigateConfig } from "@/types/frigateConfig";
import { webRTCIceServers } from "@/utils/webrtcUtil";
import {
  useCallback,
  useEffect,
  useEffectEvent,
  useMemo,
  useRef,
  useState,
} from "react";
import useSWR from "swr";

// A stall first reconnects in place: the parent's fallback is a lower stream
// or jsmpeg, which can add latency. Only stalls that keep
// coming back are reported.
const STALL_RECONNECTS = 2;
const STALL_RECONNECT_WINDOW_MS = 60000;

// A stall is a connection that decodes no new frame for this long. The video
// element's progress events can't tell one: with a MediaStream source,
// browsers fire a single one just after playback starts.
const STALL_MS = 3000;
const FIRST_FRAME_MS = 5000;
// the stream server may be restarting when signaling fails or it ends a peer
const SIGNALING_RETRY_MS = 1000;
// a hidden page lets go of the stream unless it plays in the background,
// after a grace period so a quick tab switch keeps the connection
const HIDDEN_GRACE_MS = 5000;
// the stream server's reply when it has no codec this browser plays
const CODEC_MISMATCH = "codecs not matched";

type SignalingHandlers = {
  onFailure?: (fatal: boolean, reason?: string) => void;
};

type Retry = "stall" | "first-frame" | "signaling";

type WebRtcPlayerProps = {
  className?: string;
  camera: string;
  playbackEnabled?: boolean;
  playInBackground?: boolean;
  audioEnabled?: boolean;
  volume?: number;
  microphoneEnabled?: boolean;
  iOSCompatFullScreen?: boolean; // ios doesn't support fullscreen divs so we must support the video element
  pip?: boolean;
  getStats?: boolean;
  setStats?: (stats: PlayerStatsType) => void;
  setFullResolution?: React.Dispatch<React.SetStateAction<VideoResolutionType>>;
  onPlaying?: () => void;
  onError?: (error: LivePlayerError) => void;
  onHealthSample?: (sample: LiveHealthSample) => void;
  onMicrophoneError?: (error: TwoWayTalkError) => void;
};

export default function WebRtcPlayer({
  className,
  camera,
  playbackEnabled = true,
  playInBackground = false,
  audioEnabled = false,
  volume,
  microphoneEnabled = false,
  iOSCompatFullScreen = false,
  pip = false,
  getStats = false,
  setStats,
  setFullResolution,
  onPlaying,
  onError,
  onHealthSample,
  onMicrophoneError,
}: WebRtcPlayerProps) {
  const { data: config } = useSWR<FrigateConfig>("config");

  // Keyed on the serialized list so an unrelated config update doesn't
  // reconnect every WebRTC player.
  const iceServersKey = JSON.stringify(
    config?.restream?.webrtc?.ice_servers ?? [],
  );
  const iceServers = useMemo(
    () => webRTCIceServers(JSON.parse(iceServersKey)),
    [iceServersKey],
  );

  const wsURL = useMemo(() => {
    return `${baseUrl.replace(/^http/, "ws")}live/webrtc/api/ws?src=${camera}`;
  }, [camera]);

  const handleError = useCallback(
    (error: LivePlayerError, description: string = "Unknown error") => {
      // eslint-disable-next-line no-console
      console.error(
        `${camera} - WebRTC error '${error}': ${description} See the documentation: https://docs.frigate.video/configuration/live/#live-player-error-messages`,
      );
      onError?.(error);
    },
    [camera, onError],
  );

  const videoRef = useRef<HTMLVideoElement | null>(null);
  // Separate sendonly-audio connection for two-way talk: the stream server only wires the
  // backchannel from a connection's initial offer.
  const micPcRef = useRef<RTCPeerConnection | undefined>(undefined);
  const micWsRef = useRef<WebSocket | null>(null);
  const [connection, setConnection] = useState(0);
  const [peer, setPeer] = useState<RTCPeerConnection>();
  const reconnectsRef = useRef<number[]>([]);
  const retryTimerRef = useRef<ReturnType<typeof setTimeout>>(undefined);

  useEffect(() => () => clearTimeout(retryTimerRef.current), []);

  const [inPip, setInPip] = useState(false);
  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    const enter = () => setInPip(true);
    const leave = () => setInPip(false);
    video.addEventListener("enterpictureinpicture", enter);
    video.addEventListener("leavepictureinpicture", leave);
    return () => {
      video.removeEventListener("enterpictureinpicture", enter);
      video.removeEventListener("leavepictureinpicture", leave);
    };
  }, []);
  const background = playInBackground || pip || inPip;

  const [hidden, setHidden] = useState(false);
  useEffect(() => {
    if (background) {
      setHidden(false);
      return;
    }

    let timer: ReturnType<typeof setTimeout> | undefined;
    const update = () => {
      clearTimeout(timer);
      if (document.visibilityState === "visible") {
        setHidden(false);
      } else {
        timer = setTimeout(() => setHidden(true), HIDDEN_GRACE_MS);
      }
    };
    update();
    document.addEventListener("visibilitychange", update);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", update);
    };
  }, [background]);
  const streaming = playbackEnabled && !hidden;

  const PeerConnection = useCallback(
    async (media: string) => {
      if (!videoRef.current) {
        return;
      }

      const pc = new RTCPeerConnection({
        bundlePolicy: "max-bundle",
        iceServers,
      });

      const localTracks = [];

      if (/camera|microphone/.test(media)) {
        const tracks = await getMediaTracks("user", {
          video: media.indexOf("camera") >= 0,
          audio: media.indexOf("microphone") >= 0,
        });
        tracks.forEach((track) => {
          pc.addTransceiver(track, { direction: "sendonly" });
          if (track.kind === "video") localTracks.push(track);
        });
      }

      if (media.indexOf("display") >= 0) {
        const tracks = await getMediaTracks("display", {
          video: true,
          audio: media.indexOf("speaker") >= 0,
        });
        tracks.forEach((track) => {
          pc.addTransceiver(track, { direction: "sendonly" });
          if (track.kind === "video") localTracks.push(track);
        });
      }

      if (/video|audio/.test(media)) {
        const tracks = ["video", "audio"]
          .filter((kind) => media.indexOf(kind) >= 0)
          .map((kind) => {
            const { receiver } = pc.addTransceiver(kind, {
              direction: "recvonly",
            });
            // live view favors latency over smoothness: ask for the
            // smallest playout delay the network allows
            if ("jitterBufferTarget" in receiver) {
              receiver.jitterBufferTarget = 0;
            }
            return receiver.track;
          });
        localTracks.push(...tracks);
      }

      videoRef.current.srcObject = new MediaStream(localTracks);
      return pc;
    },
    [videoRef, iceServers],
  );

  async function getMediaTracks(
    media: string,
    constraints: MediaStreamConstraints,
  ) {
    try {
      const stream =
        media === "user"
          ? await navigator.mediaDevices.getUserMedia(constraints)
          : await navigator.mediaDevices.getDisplayMedia(constraints);
      return stream.getTracks();
    } catch {
      return [];
    }
  }

  // Offer/answer/ICE exchange over the WebSocket; shared by both connections.
  const startSignaling = useCallback(
    (
      pc: RTCPeerConnection,
      ws: WebSocket,
      { onFailure }: SignalingHandlers = {},
    ) => {
      // The stream server pings the socket and ends the peer when it closes.
      ws.addEventListener("close", () => onFailure?.(false));
      ws.addEventListener("open", () => {
        pc.addEventListener("icecandidate", (ev) => {
          if (!ev.candidate || ws.readyState !== WebSocket.OPEN) return;
          ws.send(
            JSON.stringify({
              type: "webrtc/candidate",
              value: ev.candidate.candidate,
            }),
          );
        });

        pc.createOffer()
          .then((offer) => pc.setLocalDescription(offer))
          .then(() => {
            ws.send(
              JSON.stringify({
                type: "webrtc/offer",
                value: pc.localDescription?.sdp,
              }),
            );
          })
          .catch(() => onFailure?.(true));
      });

      ws.addEventListener("message", (ev) => {
        const msg = parseMessage(ev.data);
        if (msg?.type === "webrtc/candidate") {
          pc.addIceCandidate({ candidate: msg.value, sdpMid: "0" }).catch(
            () => {},
          );
        } else if (msg?.type === "webrtc/answer") {
          pc.setRemoteDescription({ type: "answer", sdp: msg.value }).catch(
            () => onFailure?.(true),
          );
        } else if (msg?.type === "webrtc/closed") {
          onFailure?.(false);
        } else if (msg?.type === "error") {
          onFailure?.(true, msg.value);
        }
      });
    },
    [],
  );

  const retry = useEffectEvent((cause: Retry) => {
    // A cold camera may still be starting. Retrying while the source
    // lingers reuses its connection and the latest key frame.
    const now = Date.now();
    reconnectsRef.current = reconnectsRef.current.filter(
      (at) => now - at < STALL_RECONNECT_WINDOW_MS,
    );

    if (reconnectsRef.current.length < STALL_RECONNECTS) {
      reconnectsRef.current.push(now);
      clearTimeout(retryTimerRef.current);
      retryTimerRef.current = setTimeout(
        () => setConnection((n) => n + 1),
        cause === "signaling" ? SIGNALING_RETRY_MS : 0,
      );
      return;
    }

    if (cause === "signaling") {
      handleError("startup", "WebRTC signaling failed.");
    } else {
      handleError(
        "stalled",
        cause === "first-frame"
          ? "WebRTC connection timed out waiting for video."
          : "Media playback has stalled after 3 seconds due to insufficient buffering or a network interruption.",
      );
    }
  });

  const signalingFailed = useEffectEvent((fatal: boolean, reason?: string) => {
    if (reason?.startsWith(CODEC_MISMATCH)) {
      handleError("webrtc-codec", reason);
    } else if (fatal) {
      handleError("startup", "WebRTC signaling failed.");
    } else {
      retry("signaling");
    }
  });

  useEffect(() => {
    if (!videoRef.current) {
      return;
    }

    if (!streaming) {
      return;
    }

    let cancelled = false;
    let pc: RTCPeerConnection | undefined;
    let ws: WebSocket | undefined;

    // No mic here. It's a separate connection, so toggling talk never reloads.
    PeerConnection("video+audio").then((created) => {
      pc = created;
      if (!pc) {
        return;
      }
      if (cancelled) {
        pc.close();
        return;
      }

      ws = new WebSocket(wsURL);
      startSignaling(pc, ws, {
        onFailure: (fatal, reason) => {
          if (cancelled) return;
          cancelled = true;
          ws?.close();
          pc?.close();
          setPeer(undefined);
          signalingFailed(fatal, reason);
        },
      });
      setPeer(pc);
    });

    return () => {
      cancelled = true;
      ws?.close();
      pc?.close();
      setPeer(undefined);
    };
  }, [
    camera,
    wsURL,
    startSignaling,
    PeerConnection,
    videoRef,
    streaming,
    connection,
  ]);

  const onHealthSampleRef = useRef(onHealthSample);
  useEffect(() => {
    onHealthSampleRef.current = onHealthSample;
  }, [onHealthSample]);
  const sampleHealth = onHealthSample !== undefined;

  // One stats poll per second feeds the stall watchdog, the stats overlay,
  // and health samples. The watchdog is scoped to its peer: a late stats
  // response must not spend another retry after a connection state change.
  useEffect(() => {
    if (!streaming) {
      reconnectsRef.current = [];
      return;
    }
    if (!peer) return;

    let stopped = false;
    let watching = true;
    let lastDecoded = 0;
    let lastChange = Date.now();
    let disconnectedAt: number | undefined;

    let lastBytesReceived = 0;
    let lastTimestamp = 0;
    let lastFreezeSeconds: number | undefined;
    let lastJitterDelay = 0;
    let lastJitterEmitted = 0;

    const reconnect = (cause: Retry = "stall") => {
      if (!watching) return;
      watching = false;
      retry(cause);
    };

    const checkConnection = () => {
      if (peer.connectionState === "failed") {
        reconnect();
      }
      disconnectedAt =
        peer.connectionState === "disconnected" ? Date.now() : undefined;
    };
    peer.addEventListener("connectionstatechange", checkConnection);
    checkConnection();

    const sample = (stat: RTCInboundRtpStreamStats | undefined) => {
      const bytesReceived = stat?.bytesReceived ?? 0;
      const timestamp = stat?.timestamp ?? 0;
      const freezeSeconds = (stat as InboundVideoStats | undefined)
        ?.totalFreezesDuration;
      const jitterDelay = stat?.jitterBufferDelay ?? 0;
      const jitterEmitted = stat?.jitterBufferEmittedCount ?? 0;

      const emitted = jitterEmitted - lastJitterEmitted;
      const bufferDelay =
        emitted > 0
          ? ((jitterDelay - lastJitterDelay) / emitted) * 1000
          : undefined;
      lastJitterDelay = jitterDelay;
      lastJitterEmitted = jitterEmitted;

      const timeDiff = (timestamp - lastTimestamp) / 1000;

      if (getStats) {
        const bitrate =
          timeDiff > 0
            ? (bytesReceived - lastBytesReceived) / timeDiff / 1000
            : 0;

        setStats?.({
          streamType: "WebRTC",
          bandwidth: Math.round(bitrate),
          totalFrames: stat?.framesReceived ?? 0,
          droppedFrames: undefined,
          decodedFrames: stat?.framesDecoded ?? 0,
          droppedFrameRate: undefined,
          bufferDelay,
        });
      }

      if (
        sampleHealth &&
        lastTimestamp > 0 &&
        timeDiff > 0 &&
        document.visibilityState === "visible"
      ) {
        // freeze time does not depend on the camera's frame rate. A
        // freeze is credited only when it ends, so media goes negative
        // to carry its full length. Browsers without the field report
        // full delivery and rely on the stall watchdog
        const frozen =
          freezeSeconds !== undefined && lastFreezeSeconds !== undefined
            ? Math.max(0, freezeSeconds - lastFreezeSeconds)
            : 0;

        onHealthSampleRef.current?.({
          bytes: bytesReceived - lastBytesReceived,
          mediaSeconds: timeDiff - frozen,
          wallSeconds: timeDiff,
        });
      }

      lastBytesReceived = bytesReceived;
      lastTimestamp = timestamp;
      lastFreezeSeconds = freezeSeconds;
    };

    const interval = setInterval(async () => {
      if (stopped) return;
      const video = videoRef.current;
      let watch = watching;

      if (watch && (!video || document.visibilityState !== "visible")) {
        lastChange = Date.now();
        if (disconnectedAt !== undefined) disconnectedAt = lastChange;
        watch = false;
      }

      // Some browsers pause the video or omit framesDecoded when ICE
      // disconnects. Give ICE a chance to recover independently of stats.
      if (
        watch &&
        disconnectedAt !== undefined &&
        Date.now() - disconnectedAt >= STALL_MS
      ) {
        reconnect();
        return;
      }
      if (watch && lastDecoded > 0 && video?.paused) {
        lastChange = Date.now();
        watch = false;
      }

      const sampling =
        (getStats || sampleHealth) &&
        peer.connectionState !== "closed" &&
        video !== null &&
        !video.paused;
      if (!watch && !sampling) return;

      const report = await peer.getStats().catch(() => undefined);
      if (stopped) return;

      let inbound: RTCInboundRtpStreamStats | undefined;
      report?.forEach((stat) => {
        if (stat.type === "inbound-rtp" && stat.kind === "video") {
          inbound = stat;
        }
      });

      if (sampling) sample(inbound);
      if (!watch || !watching || !video) return;

      // An audio track can advance currentTime before video arrives.
      const decoded =
        inbound?.framesDecoded ??
        video.getVideoPlaybackQuality?.().totalVideoFrames ??
        (video.videoWidth > 0 ? video.currentTime : 0);
      if (decoded !== lastDecoded) {
        lastDecoded = decoded;
        lastChange = Date.now();
        return;
      }

      const timeout = lastDecoded > 0 ? STALL_MS : FIRST_FRAME_MS;
      if (Date.now() - lastChange >= timeout) {
        reconnect(lastDecoded === 0 ? "first-frame" : "stall");
      }
    }, 1000);

    return () => {
      stopped = true;
      peer.removeEventListener("connectionstatechange", checkConnection);
      clearInterval(interval);
      if (getStats) {
        setStats?.({
          streamType: "-",
          bandwidth: 0,
          totalFrames: 0,
          droppedFrames: undefined,
          decodedFrames: 0,
          droppedFrameRate: 0,
        });
      }
    };
    // setStats is the parent's and need not restart sampling
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [streaming, peer, getStats, sampleHealth]);

  // Backchannel connection, alive only while the mic is on.
  useEffect(() => {
    if (!microphoneEnabled || !playbackEnabled) {
      return;
    }

    let cancelled = false;
    const release = () => {
      cancelled = true;
      micPcRef.current?.getSenders().forEach((sender) => sender.track?.stop());
      if (micWsRef.current) {
        micWsRef.current.close();
        micWsRef.current = null;
      }
      if (micPcRef.current) {
        micPcRef.current.close();
        micPcRef.current = undefined;
      }
    };

    (async () => {
      const tracks = await getMediaTracks("user", {
        video: false,
        audio: true,
      });

      if (cancelled) {
        tracks.forEach((track) => track.stop());
        return;
      }

      if (tracks.length === 0) {
        onMicrophoneError?.("microphone");
        return;
      }

      const pc = new RTCPeerConnection({
        bundlePolicy: "max-bundle",
        iceServers,
      });
      tracks.forEach((track) =>
        pc.addTransceiver(track, { direction: "sendonly" }),
      );

      micPcRef.current = pc;
      const ws = new WebSocket(wsURL);
      micWsRef.current = ws;
      // an error instead of an answer means the stream server can't attach the
      // microphone to the camera's backchannel
      startSignaling(pc, ws, {
        onFailure: (fatal, reason) => {
          if (cancelled) return;
          release();
          if (fatal) {
            // eslint-disable-next-line no-console
            console.error(
              `${camera} - Two-way talk error: ${reason ?? "signaling failed"} See the documentation: https://docs.frigate.video/configuration/live/#two-way-talk`,
            );
          }
          onMicrophoneError?.(fatal ? "refused" : "disconnected");
        },
      });
    })();

    return release;
  }, [
    microphoneEnabled,
    playbackEnabled,
    wsURL,
    startSignaling,
    iceServers,
    camera,
    onMicrophoneError,
  ]);

  // ios compat

  const [iOSCompatControls, setiOSCompatControls] = useState(false);

  useEffect(() => {
    if (!videoRef.current || !pip) {
      return;
    }

    videoRef.current.requestPictureInPicture();
  }, [pip, videoRef]);

  useEffect(() => {
    if (!videoRef.current || volume == undefined) {
      return;
    }

    videoRef.current.volume = volume;
  }, [volume, videoRef]);

  const handleLoadedData = () => {
    if (videoRef.current) {
      setFullResolution?.({
        width: videoRef.current.videoWidth,
        height: videoRef.current.videoHeight,
      });
    }
    onPlaying?.();
  };

  return (
    <video
      ref={videoRef}
      className={className}
      controls={iOSCompatControls}
      autoPlay
      playsInline
      muted={!audioEnabled}
      onLoadedData={handleLoadedData}
      onClick={
        iOSCompatFullScreen
          ? () => setiOSCompatControls(!iOSCompatControls)
          : undefined
      }
      onError={(e) => {
        if (
          // @ts-expect-error code does exist
          e.target.error.code == MediaError.MEDIA_ERR_NETWORK
        ) {
          handleError("startup", "Browser reported a network error.");
        }
      }}
    />
  );
}

type InboundVideoStats = RTCInboundRtpStreamStats & {
  totalFreezesDuration?: number;
};

function parseMessage(data: unknown): { type: string; value: string } | null {
  try {
    return JSON.parse(String(data));
  } catch {
    return null;
  }
}
