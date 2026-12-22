import { memo, useEffect, useRef } from "react";
import { HEAT_COLUMNS, HEAT_ROWS } from "@/utils/peopleUtil";

// quiet blue over green and yellow to red
const RAMP = [
  [37, 99, 235],
  [34, 197, 94],
  [250, 204, 21],
  [239, 68, 68],
];
const FAINTEST = 0.12;

type MovementHeatmapProps = {
  cells: Float32Array;
  dimmed: boolean;
};

function MovementHeatmap({ cells, dimmed }: MovementHeatmapProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null);

  useEffect(() => {
    const context = canvasRef.current?.getContext("2d");
    if (!context) return;
    const image = context.createImageData(HEAT_COLUMNS, HEAT_ROWS);
    cells.forEach((heat, i) => {
      const position = heat * (RAMP.length - 1);
      const from = Math.min(Math.floor(position), RAMP.length - 2);
      for (let channel = 0; channel < 3; channel++) {
        const [a, b] = [RAMP[from][channel], RAMP[from + 1][channel]];
        image.data[i * 4 + channel] = a + (b - a) * (position - from);
      }
      const visible = Math.max(heat - FAINTEST, 0) / (1 - FAINTEST);
      image.data[i * 4 + 3] = 170 * Math.sqrt(visible);
    });
    context.putImageData(image, 0, 0);
  }, [cells]);

  return (
    <canvas
      ref={canvasRef}
      width={HEAT_COLUMNS}
      height={HEAT_ROWS}
      className="absolute inset-0 size-full transition-opacity"
      style={{ opacity: dimmed ? 0.25 : 1 }}
      data-testid="movement-heatmap"
    />
  );
}

export default memo(MovementHeatmap);
