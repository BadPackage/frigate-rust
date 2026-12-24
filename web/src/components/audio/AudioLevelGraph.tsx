import { useEffect, useState } from "react";
import { useWs } from "@/api/ws";
import { SystemGraph } from "@/components/graph/SystemGraph";

const GRAPH_COLORS = ["#3b82f6", "#ef4444"]; // RMS, dBFS

interface AudioLevelGraphProps {
  cameraName: string;
}

export function AudioLevelGraph({ cameraName }: AudioLevelGraphProps) {
  const [audioData, setAudioData] = useState<
    { timestamp: number; rms: number; dBFS: number }[]
  >([]);
  const {
    value: { payload: audioRms },
  } = useWs(`${cameraName}/audio/rms`, "");
  const {
    value: { payload: audioDBFS },
  } = useWs(`${cameraName}/audio/dBFS`, "");

  useEffect(() => {
    if (typeof audioRms === "number") {
      const now = Date.now() / 1000;
      setAudioData((prev) => {
        const next = [
          ...prev,
          {
            timestamp: now,
            rms: audioRms,
            dBFS: typeof audioDBFS === "number" ? audioDBFS : 0,
          },
        ];
        return next.slice(-50);
      });
    }
  }, [audioRms, audioDBFS]);

  return (
    <SystemGraph
      unit=""
      showSeconds
      colors={GRAPH_COLORS}
      updateTimes={audioData.map((point) => point.timestamp)}
      data={[
        { name: "RMS", data: audioData.map(({ rms }, x) => ({ x, y: rms })) },
        {
          name: "dBFS",
          data: audioData.map(({ dBFS }, x) => ({ x, y: dBFS })),
        },
      ]}
    />
  );
}
