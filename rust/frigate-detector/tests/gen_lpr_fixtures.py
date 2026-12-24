"""Record license plate OCR fixtures from Frigate's original Python.

Run with opencv and numpy against the last commit that had the Python code:

    git show e367289aa^:frigate/data_processing/common/license_plate/mixin.py > mixin.py
    python3 gen_lpr_fixtures.py mixin.py fixtures/lpr.json
"""

import base64
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock

import cv2
import numpy as np


def load_mixin(path: str) -> dict:
    source = Path(path).read_text()
    start = source.index("logger = logging.getLogger")
    names = {"__name__": "mixin"}
    exec(
        "import base64, datetime, json, logging, math, os, random, re, string\n"
        "from collections.abc import Sequence\n"
        "from pathlib import Path\n"
        "from typing import Any\n"
        "import cv2\n"
        "import numpy as np\n"
        "from unittest.mock import MagicMock\n"
        "FrigateConfig = DataProcessorMetrics = LicensePlateModelRunner = MagicMock\n"
        "LicensePlateRecognitionConfig = InterProcessRequestor = MagicMock\n"
        "EventMetadataPublisher = MagicMock\n" + source[start:],
        names,
    )
    return names


def raw(image: np.ndarray) -> dict:
    return {
        "width": image.shape[1],
        "height": image.shape[0],
        "data": base64.b64encode(image.astype(np.uint8).tobytes()).decode(),
    }


def main() -> None:
    names = load_mixin(sys.argv[1])
    lpr = object.__new__(names["LicensePlateProcessingMixin"])
    lpr.min_size, lpr.max_size = 8, 960
    lpr.box_thresh = lpr.mask_thresh = 0.6
    lpr.cluster_threshold = 0.85
    camera = SimpleNamespace(lpr=SimpleNamespace(enhancement=0))
    lpr.config = SimpleNamespace(cameras={"cam": camera})
    lpr.model_runner = MagicMock()
    lpr.model_runner.recognition_model.runner.get_input_width.return_value = -1

    prob = np.zeros((96, 256), np.uint8)
    shapes = [
        (((60, 30), (70, 18), 4), 235),
        (((140, 34), (50, 18), 4), 220),
        (((120, 70), (120, 20), -3), 240),
        (((225, 30), (30, 12), 0), 165),
        (((20, 80), (10, 5), 0), 250),
    ]
    for rect, value in shapes:
        cv2.fillPoly(prob, [np.int32(cv2.boxPoints(rect))], value)
    prob[68:71, 100:104] = 40
    output = prob.astype(np.float32) / 255.0
    dest = (300, 110)
    boxes, _ = lpr._boxes_from_bitmap(output, output > lpr.mask_thresh, *dest)
    boxes = lpr._filter_polygon(boxes, (dest[1], dest[0]))
    left = np.min([np.min(b[:, 0]) for b in boxes])
    right = np.max([np.max(b[:, 0]) for b in boxes])
    merged = lpr._merge_nearby_boxes(boxes, plate_width=right - left)
    ordered = lpr._sort_boxes(list(merged))

    y, x = np.mgrid[0:60, 0:150]
    plate = np.stack(
        [
            128 + 90 * np.sin(x / 9 + c) * np.cos(y / 11 + c / 2) + 20 * ((x // 12) % 2)
            for c in range(3)
        ],
        axis=-1,
    ).clip(0, 255)
    plate = plate.astype(np.uint8)
    quad = np.array([[12, 14], [130, 6], [134, 40], [16, 50]])
    cropped = lpr._crop_license_plate(plate, quad)

    recognition = {}
    for level in (0, 3, 6):
        camera.lpr.enhancement = level
        tensor = lpr._preprocess_recognition_image("cam", plate, 320 / 48)
        gray = np.round((tensor[0] * 0.5 + 0.5) * 255)
        recognition[str(level)] = raw(gray)

    def variant(text: str, conf: float) -> dict:
        return {"plate": text, "conf": conf, "char_confidences": [], "area": 1}

    clusters = []
    for variants in (
        [("ABC 123", 0.91), ("ABC 128", 0.97), ("XYZ999", 0.99)],
        [("AAA111", 0.91), ("BBB222", 0.95)],
        [("AAA111", 0.95), ("BBB222", 0.95)],
        [("7ABC123", 0.92), ("7ABC12", 0.93), ("ABC123", 0.96), ("QQ", 0.99)],
    ):
        rep = lpr._get_cluster_rep([variant(*v) for v in variants])
        clusters.append({"variants": variants, "rep": rep[0], "conf": rep[1]})

    pairs = [("ABC123", "ABC132"), ("ABC123", "XBC129"), ("AB", "BA"), ("MARTHA", "MARHTA")]
    jaro = names["jaro_winkler_similarity"]
    fixture = {
        "probabilities": raw(prob),
        "dest": dest,
        "boxes": boxes.tolist(),
        "ordered": [b.tolist() for b in ordered],
        "plate": raw(plate),
        "quad": quad.tolist(),
        "cropped": raw(cropped),
        "recognition": recognition,
        "clusters": clusters,
        "similarity": [[a, b, jaro(a, b)] for a, b in pairs],
    }
    Path(sys.argv[2]).write_text(json.dumps(fixture) + "\n")


if __name__ == "__main__":
    main()
