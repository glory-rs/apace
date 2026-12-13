"""Summarize paired paint_bench --incremental captures. Only warm frames are pooled."""
import csv
import sys
from collections import defaultdict
from pathlib import Path
from statistics import median

CASES = ("Static", "Hover", "Input", "Scroll", "Resize")
MODES = ("plain", "cached")
PHASES = ("update", "resolve", "paint", "encode", "submit", "wait", "draw", "total")


def capture(path):
    frames = defaultdict(dict)
    with path.open(encoding="utf-8-sig", newline="") as stream:
        for row in csv.DictReader(stream):
            key = row["case"], row["mode"]
            index = int(row["frame"])
            if index in frames[key]:
                raise ValueError(f"{path}: duplicate {key} frame {index}")
            times = [int(row[f"{p}_ns"]) for p in PHASES]
            if min(times) < 0 or sum(times[2:6]) != times[6] or sum(times[:2]) + times[6] > times[7]:
                raise ValueError(f"{path}: inconsistent clocks at {key} frame {index}")
            frames[key][index] = times
    expected = {(c, m) for c in CASES for m in MODES}
    if set(frames) != expected:
        raise ValueError(f"{path}: missing or unexpected cases")
    count = len(frames[CASES[0], MODES[0]])
    if count < 2 or any(set(rows) != set(range(count)) for rows in frames.values()):
        raise ValueError(f"{path}: missing cold or unpaired frames")
    return frames


def main(paths):
    samples = defaultdict(list)
    for path in paths:
        for key, rows in capture(path).items():
            samples[key].extend(times for i, times in rows.items() if i > 0)
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["case", "mode", "n"] + [
        f"{phase}_{stat}_us" for phase in PHASES for stat in ("p50", "p95")
    ])
    for case in CASES:
        for mode in MODES:
            rows = samples[case, mode]
            values = []
            for column in zip(*rows):
                ordered = sorted(column)
                p95 = ordered[(len(column) * 95 - 1) // 100]
                values.extend([median(column) / 1000, p95 / 1000])
            writer.writerow([case, mode, len(rows), *values])


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit("usage: python scripts/paint_summary.py run1.csv [run2.csv ...]")
    main(map(Path, sys.argv[1:]))
