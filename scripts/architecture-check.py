#!/usr/bin/env python3
"""Fail when Wren violates the agent-friendly host architecture."""

from __future__ import annotations

import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
FEATURES = ROOT / "crates/wren-tui/src/features"
EXCEPTIONS_PATH = ROOT / "architecture/exceptions.toml"
FORBIDDEN_INVENTORIES = ("NATIVE_COMMANDS", "CUSTOM_EX_PLUGINS")
DURABLE_WRITER = ROOT / "crates/wren-client-state/src/lib.rs"

FEATURE_IMPORT = re.compile(r"use\s+crate::features::([A-Za-z0-9_]+)")
COMMAND_NAME = re.compile(r'command\(\s*"[^"]*"\s*,\s*"([^"]+)"')
COMMAND_SEQUENCE = re.compile(r'command\(\s*"([^"]*)"')
EX_NAMES = re.compile(r'ex\(\s*&\[([^\]]*)\]')


def parse_simple_toml_tables(path: pathlib.Path) -> dict[str, list[dict[str, str]]]:
    tables: dict[str, list[dict[str, str]]] = {}
    current = None
    for raw in path.read_text().splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[[") and line.endswith("]]"):
            current = line[2:-2].strip()
            tables.setdefault(current, []).append({})
            continue
        if current is None or "=" not in line:
            continue
        key, value = line.split("=", 1)
        tables[current][-1][key.strip()] = value.strip().strip('"')
    return tables


def feature_names() -> list[str]:
    names = []
    for path in sorted(FEATURES.iterdir()):
        if path.is_dir() and (path / "entrypoint.rs").is_file() and (path / "mod.rs").is_file():
            names.append(path.name)
    return names


def crate_imports_wren_tui() -> list[str]:
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    metadata = json.loads(result.stdout)
    failures = []
    for package in metadata["packages"]:
        manifest = pathlib.Path(package["manifest_path"])
        if not manifest.is_relative_to(ROOT):
            continue
        if package["name"] in {"wren-tui"}:
            continue
        if "harness" in manifest.parts:
            continue
        for dependency in package["dependencies"]:
            if dependency["name"] == "wren-tui":
                failures.append(f"{package['name']} imports application crate wren-tui")
    return failures


def scan_feature_imports(exceptions: set[tuple[str, str]]) -> list[str]:
    failures = []
    for feature in feature_names():
        for path in (FEATURES / feature).rglob("*.rs"):
            text = path.read_text()
            for match in FEATURE_IMPORT.finditer(text):
                imported = match.group(1)
                if imported == feature:
                    continue
                if (feature, imported) in exceptions:
                    continue
                failures.append(f"{path.relative_to(ROOT)}: feature {feature} imports feature {imported}")
    return failures


def scan_inventories() -> list[str]:
    failures = []
    for path in (ROOT / "crates/wren-tui/src").rglob("*.rs"):
        if "features" in path.parts:
            continue
        text = path.read_text()
        for token in FORBIDDEN_INVENTORIES:
            if re.search(rf"\b{token}\b", text):
                failures.append(f"{path.relative_to(ROOT)}: shared inventory {token} must be discovered from feature entrypoints")
    return failures


def scan_entrypoint_uniqueness() -> list[str]:
    failures = []
    command_names: dict[str, str] = {}
    sequences: dict[str, str] = {}
    ex_names: dict[str, str] = {}
    for feature in feature_names():
        text = (FEATURES / feature / "entrypoint.rs").read_text()
        for name in COMMAND_NAME.findall(text):
            if "." not in name:
                continue
            if name in command_names:
                failures.append(f"duplicate command {name} in {feature} and {command_names[name]}")
            command_names[name] = feature
        for sequence in COMMAND_SEQUENCE.findall(text):
            if sequence in sequences:
                failures.append(f"duplicate leader sequence {sequence!r} in {feature} and {sequences[sequence]}")
            sequences[sequence] = feature
        for group in EX_NAMES.findall(text):
            for raw in group.split(","):
                name = raw.strip().strip('"')
                if not name:
                    continue
                if name in ex_names:
                    failures.append(f"duplicate Ex command {name} in {feature} and {ex_names[name]}")
                ex_names[name] = feature
    if not command_names:
        failures.append("no discovered feature commands")
    return failures


def scan_durable_writer() -> list[str]:
    text = DURABLE_WRITER.read_text()
    if "pub fn apply(&mut self, delta: &StateDelta)" not in text:
        return ["DurableClientState is missing apply as the durable writer"]
    # Field assignment outside apply/new/Defaulted serde is a second writer.
    impl = re.search(r"impl DurableClientState \{(.*)\n\}", text, re.S)
    if impl is None:
        return ["DurableClientState impl not found"]
    body = impl.group(1)
    apply, remainder = body.split("pub fn apply", 1)
    after_apply = remainder.split("fn ", 1)[1] if "fn " in remainder.split("pub fn apply", 1)[-1] else ""
    # Keep this check local: named hooks may read fields, but only apply writes.
    writes = re.findall(r"self\.(registers|search_history|command_history|global_marks|undo_branch_heads|repeat_data|macro_recordings|jump_list|jump_index)\s*=", body)
    allowed_in_apply = set(writes)
    # Reconstruct: count writes in apply vs elsewhere.
    apply_fn = re.search(r"pub fn apply\(&mut self, delta: &StateDelta\) \{.*?\n    \}", body, re.S)
    if apply_fn is None:
        return ["DurableClientState::apply body not found"]
    apply_writes = set(re.findall(r"self\.(\w+)", apply_fn.group(0)))
    other = body.replace(apply_fn.group(0), "")
    other_writes = re.findall(
        r"self\.(registers|search_history|search_backward|command_history|global_marks|undo_branch_heads|repeat_data|macro_recordings|jump_list|jump_index)\s*=",
        other,
    )
    if other_writes:
        return [f"DurableClientState has a second writer assigning {', '.join(sorted(set(other_writes)))}"]
    if not apply_writes:
        return ["DurableClientState::apply does not write durable fields"]
    del allowed_in_apply
    return []


def main() -> int:
    failures: list[str] = []
    if not FEATURES.is_dir():
        print("architecture check failed: missing crates/wren-tui/src/features", file=sys.stderr)
        return 1
    tables = parse_simple_toml_tables(EXCEPTIONS_PATH) if EXCEPTIONS_PATH.exists() else {}
    import_exceptions = {(row["from"], row["to"]) for row in tables.get("feature_imports", [])}
    failures.extend(crate_imports_wren_tui())
    failures.extend(scan_feature_imports(import_exceptions))
    failures.extend(scan_inventories())
    failures.extend(scan_entrypoint_uniqueness())
    failures.extend(scan_durable_writer())
    names = feature_names()
    if "git" not in names or "picker" not in names:
        failures.append("expected git and picker feature folders with reserved entrypoint.rs")

    if failures:
        print("architecture check failed:", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    print(f"architecture check passed ({len(names)} features)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
