# /// script
# requires-python = ">=3.11"
# ///
"""Summarize a data refresh: rows added, removed and changed per CSV versus HEAD.

Rows are matched by key and compared as parsed by `csv`, so row moves and
quoting-only differences count as unchanged. Prints the PR title and body.
In CI, `--body-path` writes the body to a file and the title goes to the
`title` step output via `$GITHUB_OUTPUT`.
"""

import argparse
import csv
import io
import os
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
ASSETS = Path("crates/data/assets")

# (path under ASSETS, has header). Headerless files key on column 1, headed on `id`.
FILES = [
    ("location/airlines.csv", False),
    ("location/airports.csv", False),
    ("location/plz.csv", False),
    ("flight/ourairports/airports.csv", True),
    ("flight/ourairports/runways.csv", True),
]

SUBJECT = "chore(data): fresh csv drop just landed bestie 📦"


class SummaryError(Exception):
    pass


def parse(name: str, text: str, has_header: bool) -> dict:
    """Rows by key. Headed rows become dicts so a column reorder is not a change."""
    reader = csv.reader(io.StringIO(text))
    header = None
    key_idx = 0
    if has_header:
        header = next(reader, None)
        if header is None:
            return {}
        if "id" not in header:
            raise SummaryError(f"{name}: header has no `id` column")
        key_idx = header.index("id")
    rows = {}
    for row in reader:
        if len(row) <= key_idx or not row[key_idx]:
            raise SummaryError(f"{name}:{reader.line_num}: missing key column")
        key = row[key_idx]
        if key in rows:
            raise SummaryError(f"{name}:{reader.line_num}: duplicate key {key!r}")
        rows[key] = dict(zip(header, row)) if header else row
    return rows


def diff(name: str, old: str | None, new: str, has_header: bool) -> tuple[int, int, int, int, int]:
    """(new rows, net delta, added, removed, changed). `old` None = file missing at HEAD."""
    old_rows = parse(name, old, has_header) if old is not None else {}
    new_rows = parse(name, new, has_header)
    added = sum(1 for k in new_rows if k not in old_rows)
    removed = sum(1 for k in old_rows if k not in new_rows)
    changed = sum(1 for k, v in new_rows.items() if k in old_rows and old_rows[k] != v)
    return len(new_rows), len(new_rows) - len(old_rows), added, removed, changed


def render(results: list[tuple[str, tuple[int, int, int, int, int]]], run_number: str | None) -> tuple[str, str]:
    run = f" (run #{run_number})" if run_number else ""
    lines = [
        f"Automated weekly refresh of public-dataset CSVs{run}.",
        "",
        "| File | Rows | Added | Removed | Changed |",
        "|---|---:|---:|---:|---:|",
    ]
    total_a = total_r = total_c = 0
    for name, (rows, net, a, r, c) in results:
        rows_cell = f"{rows} ({net:+d})" if net else str(rows)
        lines.append(f"| {name} | {rows_cell} | {a} | {r} | {c} |")
        total_a, total_r, total_c = total_a + a, total_r + r, total_c + c
    lines += ["", "If CI fails, a parser probably needs adjusting for an upstream schema change.", ""]
    title = f"{SUBJECT} (+{total_a} −{total_r} ~{total_c})"
    return title, "\n".join(lines)


def head_text(path: Path) -> str | None:
    rel = path.as_posix()
    listed = subprocess.run(
        ["git", "ls-tree", "--name-only", "HEAD", "--", rel],
        cwd=REPO, check=True, capture_output=True, text=True,
    ).stdout
    if not listed.strip():
        return None
    return subprocess.run(
        ["git", "show", f"HEAD:{rel}"],
        cwd=REPO, check=True, capture_output=True, text=True,
    ).stdout


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--body-path", type=Path, help="also write the PR body to this file")
    args = parser.parse_args()

    try:
        results = []
        for name, has_header in FILES:
            path = ASSETS / name
            new = (REPO / path).read_text(encoding="utf-8")
            results.append((name, diff(name, head_text(path), new, has_header)))
    except SummaryError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1

    title, body = render(results, os.environ.get("GITHUB_RUN_NUMBER"))
    if args.body_path:
        args.body_path.write_text(body, encoding="utf-8")
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a", encoding="utf-8") as f:
            f.write(f"title={title}\n")
    print(title)
    print()
    print(body)
    return 0


if __name__ == "__main__":
    sys.exit(main())
