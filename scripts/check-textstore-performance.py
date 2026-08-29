#!/usr/bin/env python3
"""Gate TextStore bake-off ratios so default Crop stays the interactive backend."""

from __future__ import annotations

import argparse
import json
import math
import pathlib
import sys
from typing import Any

# Relative contracts from docs/decisions/0002-textstore.md with hosted-runner slack.
# Absolute nanoseconds are not gated here; architecture-gates owns those.
CONTRACTS = {
    "normal.rs": {
        "crop_line_vs_ropey_max": 0.70,
        "piece_edit_vs_crop_min": 2.0,
        "crop_snapshot_vs_ropey_max": 6.0,
    },
    "unicode.txt": {
        "crop_load_vs_ropey_max": 0.85,
        "crop_line_vs_ropey_max": 0.70,
        "piece_edit_vs_crop_min": 2.0,
        "crop_snapshot_vs_ropey_max": 6.0,
    },
}


def by_backend(rows: list[dict[str, Any]], corpus: str) -> dict[str, dict[str, Any]]:
    selected = {}
    for row in rows:
        if row.get("corpus") == corpus:
            selected[row["backend"]] = row
    return selected


def finite_positive(value: Any, label: str) -> float:
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise SystemExit(f"invalid {label}: {value}")
    return number


def ratio(numerator: float, denominator: float) -> float:
    return numerator / denominator


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("report", type=pathlib.Path)
    arguments = parser.parse_args()
    rows = json.loads(arguments.report.read_text(encoding="utf-8"))
    if not isinstance(rows, list) or not rows:
        raise SystemExit("measure report must be a non-empty JSON array")

    failures: list[str] = []
    for corpus, contract in CONTRACTS.items():
        backends = by_backend(rows, corpus)
        missing = {"ropey", "crop", "piece-stub"} - set(backends)
        if missing:
            failures.append(f"{corpus}: missing backends {', '.join(sorted(missing))}")
            continue
        crop = backends["crop"]
        ropey = backends["ropey"]
        piece = backends["piece-stub"]
        line_ratio = ratio(
            finite_positive(crop["line_byte_ns"], f"{corpus} crop line"),
            finite_positive(ropey["line_byte_ns"], f"{corpus} ropey line"),
        )
        edit_ratio = ratio(
            finite_positive(piece["edit_us"], f"{corpus} piece edit"),
            finite_positive(crop["edit_us"], f"{corpus} crop edit"),
        )
        snapshot_ratio = ratio(
            finite_positive(crop["snapshot_ns"], f"{corpus} crop snapshot"),
            finite_positive(ropey["snapshot_ns"], f"{corpus} ropey snapshot"),
        )
        details = [
            f"line {line_ratio:.2f}",
            f"snapshot {snapshot_ratio:.2f}",
            f"piece/crop edit {edit_ratio:.2f}",
        ]
        if "crop_load_vs_ropey_max" in contract:
            load_ratio = ratio(
                finite_positive(crop["load_ms"], f"{corpus} crop load"),
                finite_positive(ropey["load_ms"], f"{corpus} ropey load"),
            )
            details.insert(0, f"load {load_ratio:.2f}")
            if load_ratio > contract["crop_load_vs_ropey_max"]:
                failures.append(
                    f"{corpus}: crop load/ropey load {load_ratio:.2f} exceeds {contract['crop_load_vs_ropey_max']:.2f}"
                )
        print(f"{corpus}: crop/ropey " + ", ".join(details))
        if line_ratio > contract["crop_line_vs_ropey_max"]:
            failures.append(
                f"{corpus}: crop line/ropey line {line_ratio:.2f} exceeds {contract['crop_line_vs_ropey_max']:.2f}"
            )
        if edit_ratio < contract["piece_edit_vs_crop_min"]:
            failures.append(
                f"{corpus}: piece-stub edit/crop edit {edit_ratio:.2f} below {contract['piece_edit_vs_crop_min']:.2f}"
            )
        if snapshot_ratio > contract["crop_snapshot_vs_ropey_max"]:
            failures.append(
                f"{corpus}: crop snapshot/ropey snapshot {snapshot_ratio:.2f} exceeds {contract['crop_snapshot_vs_ropey_max']:.2f}"
            )

    if failures:
        print("textstore performance check failed:", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        raise SystemExit(1)
    print("textstore performance check passed")


if __name__ == "__main__":
    main()
