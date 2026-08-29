#!/usr/bin/env python3
"""Gate dhat heap stats for the Crop text-store memory example."""

from __future__ import annotations

import argparse
import re
from pathlib import Path

STATS_RE = re.compile(
    r"steady_bytes=(?P<steady>\d+) peak_bytes=(?P<peak>\d+) total_bytes=(?P<total>\d+)"
)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("report", type=Path)
    parser.add_argument("--max-steady-bytes", type=int, required=True)
    parser.add_argument("--max-peak-bytes", type=int, required=True)
    parser.add_argument("--max-total-bytes", type=int, required=True)
    arguments = parser.parse_args()
    text = arguments.report.read_text(encoding="utf-8")
    match = STATS_RE.search(text)
    if not match:
        raise SystemExit(f"missing dhat stats in {arguments.report}")
    steady = int(match.group("steady"))
    peak = int(match.group("peak"))
    total = int(match.group("total"))
    print(f"crop unicode heap: steady={steady} peak={peak} total={total}")
    failures = []
    if steady > arguments.max_steady_bytes:
        failures.append(f"steady {steady} exceeds {arguments.max_steady_bytes}")
    if peak > arguments.max_peak_bytes:
        failures.append(f"peak {peak} exceeds {arguments.max_peak_bytes}")
    if total > arguments.max_total_bytes:
        failures.append(f"total {total} exceeds {arguments.max_total_bytes}")
    if failures:
        raise SystemExit("textstore memory check failed: " + "; ".join(failures))
    print("textstore memory check passed")


if __name__ == "__main__":
    main()
