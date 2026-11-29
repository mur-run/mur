#!/usr/bin/env python3
"""Fail when the FreeBSD platform audit drifts from Rust source matches.

Audit rows are keyed by file path plus the trimmed source text of the matched
line, not by line number, so unrelated edits that shift lines do not break the
check. A file with several identical matched lines needs that many rows.

The inventory is split by crate: a row for `<crate>/...` lives in
`docs/platforms/freebsd-audit/<crate>.md`. The index `freebsd-audit.md` holds
no rows.
"""

from __future__ import annotations

import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
AUDIT_INDEX = ROOT / "docs" / "platforms" / "freebsd-audit.md"
AUDIT_DIR = AUDIT_INDEX.with_suffix("")
PATTERN = re.compile(r"target_os|target_family|cfg!\(|std::env::consts::OS|systemd|launchd|notify-send|osascript")
# | `path/to/file.rs` | `code` | ...   (code may use a longer backtick fence)
ROW = re.compile(r"^\| `([^`]+\.rs)` \| (`+) ?(.*?) ?\2 \|")

Key = tuple[str, str]


def normalize(code: str) -> str:
    return " ".join(code.split())


def encode(code: str) -> str:
    """Render source text as a markdown table cell code span."""
    code = normalize(code).replace("|", "\\|")
    fence = "`" * (max((len(run) for run in re.findall(r"`+", code)), default=0) + 1)
    pad = " " if "`" in code else ""
    return f"{fence}{pad}{code}{pad}{fence}"


def source_hits() -> Counter[Key]:
    result = subprocess.run(
        ["git", "ls-files", "*.rs"], cwd=ROOT, text=True, capture_output=True, check=True
    )
    hits: Counter[Key] = Counter()
    for relative in result.stdout.splitlines():
        path = ROOT / relative
        for line in path.read_text(encoding="utf-8").splitlines():
            if PATTERN.search(line):
                hits[(relative, normalize(line))] += 1
    return hits


def crate_of(relative: str) -> str:
    return relative.split("/", 1)[0]

def audit_file(relative: str) -> Path:
    return AUDIT_DIR / f"{crate_of(relative)}.md"

def audit_hits() -> tuple[Counter[Key], list[str]]:
    rows: Counter[Key] = Counter()
    misfiled: list[str] = []
    for line in AUDIT_INDEX.read_text(encoding="utf-8").splitlines():
        if ROW.match(line):
            misfiled.append(f"{AUDIT_INDEX.relative_to(ROOT)}: index holds a row: {line[:100]}")
    for path in sorted(AUDIT_DIR.glob("*.md")):
        for line in path.read_text(encoding="utf-8").splitlines():
            if match := ROW.match(line):
                relative, _, code = match.groups()
                if audit_file(relative) != path:
                    misfiled.append(
                        f"{path.relative_to(ROOT)}: row for {relative} belongs in "
                        f"{audit_file(relative).relative_to(ROOT)}"
                    )
                rows[(relative, normalize(code.replace("\\|", "|")))] += 1
    return rows, misfiled


def show(entries: Counter[Key]) -> list[str]:
    return [
        f"{relative}: {code}" + (f"  (x{count})" if count > 1 else "")
        for (relative, code), count in sorted(entries.items())
    ]


def main() -> None:
    current = source_hits()
    audited, misfiled = audit_hits()
    missing = current - audited
    stale = audited - current
    if missing or stale or misfiled:
        if missing:
            print("missing FreeBSD audit rows:", *show(missing), sep="\n  ", file=sys.stderr)
            print("\nadd a row per hit, e.g.:", file=sys.stderr)
            for relative, code in sorted(missing)[:3]:
                print(
                    f"  {audit_file(relative).relative_to(ROOT)}:\n"
                    f"    | `{relative}` | {encode(code)} | ... |",
                    file=sys.stderr,
                )
        if stale:
            print("stale FreeBSD audit rows:", *show(stale), sep="\n  ", file=sys.stderr)
        if misfiled:
            print("misfiled FreeBSD audit rows:", *misfiled, sep="\n  ", file=sys.stderr)
        raise SystemExit(1)
    print(f"FreeBSD platform audit covers all {sum(current.values())} source hits")


if __name__ == "__main__":
    main()
