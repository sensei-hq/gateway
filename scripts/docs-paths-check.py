#!/usr/bin/env python3
"""Docs gate (gh#209): every `crates/...` path cited by the live docs must exist.

Why this exists: #209 found a dozen live docs still citing
`crates/gateway/src/engine.rs` after that module split into `engine/`, plus
`crates/gateway/src/types/...` and `.../adapters/...` paths after the kernel
and cloud-providers extractions. Editors and readers cannot tell a stale
citation from a true one, so CI checks the citations mechanically.

Scope is the live docs only:

- `docs/features/**`, `docs/design/**`, `docs/llms/**`, and `README.md`
  (the site renders `docs/llms/**` — see `site/scripts/copy-docs.mjs` — so
  the copies are covered transitively).

Point-in-time records (`docs/plans/**`, `docs/analysis/**`,
`docs/superpowers/**`, `docs/reviews/**`, `docs/benchmarks/**`,
`docs/mockups/**`, …) are deliberately out of scope: their citations were
true when written and rewriting them would falsify the history.

Two prefixes are exempt as cross-repo pointers to `sensei-hq/torii` (this
repo is a library; torii owns persistence):

- `crates/torii`, `crates/cli`

Every other `crates/...` match is asserted to resolve against the working
tree. Any earlier regex-based scan that did not exempt these two produced
false failures on `docs/llms/upgrading.md` and `README.md`.

Usage: `python3 scripts/docs-paths-check.py` (run from the repo root;
stdio-only, no dependencies).
"""

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent

SCAN = [
    REPO / "docs" / "features",
    REPO / "docs" / "design",
    REPO / "docs" / "llms",
    REPO / "README.md",
]

# Cross-repo pointers to sensei-hq/torii (README.md / upgrading.md say so
# in words). Anything else under crates/ must live in this workspace.
EXEMPT_PREFIXES = ("crates/cli", "crates/torii")

PAT = re.compile(r"crates/[A-Za-z0-9_./-]+")
TRAILING = ".,;:!?)]}\"'`"


def iter_files():
    for scope in SCAN:
        if scope.is_file():
            yield scope
        elif scope.is_dir():
            yield from sorted(scope.rglob("*.md"))


def main() -> int:
    checked = 0
    missing: list[str] = []
    for path in iter_files():
        text = path.read_text(encoding="utf-8", errors="replace")
        for m in PAT.finditer(text):
            raw = m.group(0)
            ref = raw.rstrip(TRAILING)
            if not ref or ref in ("crates/", "crates"):
                continue
            if ref.startswith(EXEMPT_PREFIXES):
                continue
            checked += 1
            if not (REPO / ref).exists():
                lineno = text[: m.start()].count("\n") + 1
                missing.append(f"{path.relative_to(REPO)}:{lineno}: {ref}")
    if missing:
        print("docs cite source paths that do not exist:", file=sys.stderr)
        for line in missing:
            print(f"  {line}", file=sys.stderr)
        return 1
    print(f"docs paths OK ({checked} refs checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
