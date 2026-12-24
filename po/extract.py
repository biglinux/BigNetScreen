#!/usr/bin/env python3
"""Extract `tr!()`/`tr_n!()` strings from the Rust sources into a POT file.

This exists because `xgettext` with its C parser reads a Rust lifetime
(`'static`) as an unterminated character constant and aborts the extraction.
"""

from __future__ import annotations

import os
import re
import sys
import tomllib
from datetime import UTC, datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
POTFILES = ROOT / "po" / "POTFILES.in"
OUTPUT = ROOT / "po" / "bignetscreen.pot"

# tr!("text") and tr!("text", args...); the string may span several lines.
SINGULAR = re.compile(r'\btr!\(\s*"((?:[^"\\]|\\.)*)"', re.DOTALL)
PLURAL = re.compile(
    r'\btr_n!\(\s*"((?:[^"\\]|\\.)*)"\s*,\s*"((?:[^"\\]|\\.)*)"', re.DOTALL
)


def _timestamp() -> str:
    """POT-Creation-Date in the format gettext uses."""
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch is not None:
        try:
            value = int(epoch)
            if value < 0:
                raise ValueError("negative epoch")
            return datetime.fromtimestamp(value, UTC).strftime("%Y-%m-%d %H:%M%z")
        except (ValueError, OverflowError, OSError) as error:
            raise ValueError(
                "SOURCE_DATE_EPOCH must be a non-negative supported Unix timestamp"
            ) from error
    if OUTPUT.exists():
        match = re.search(
            r'POT-Creation-Date: ([^"\\]+)', OUTPUT.read_text(encoding="utf-8")
        )
        if match:
            return match.group(1)
    # No clock-dependent output: callers making a new template can set the epoch.
    return "1970-01-01 00:00+0000"


def clean(raw: str) -> str:
    """Resolve escapes and join Rust line continuations (`\\` + newline)."""
    text = re.sub(r"\\\s*\n\s*", "", raw)
    return text.replace('\\"', '"').replace("\\\\", "\\")


def escape(text: str) -> str:
    return text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def marks_strings(path: Path) -> bool:
    text = path.read_text(encoding="utf-8")
    return bool(SINGULAR.search(text) or PLURAL.search(text))


def listed_sources() -> list[Path] | None:
    """The Rust files of POTFILES.in, or None after saying what is wrong with it."""
    if not POTFILES.exists():
        print(f"{POTFILES} not found", file=sys.stderr)
        return None
    sources = [
        ROOT / line.strip()
        for line in POTFILES.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.startswith("#") and line.strip().endswith(".rs")
    ]
    # Either mistake drops strings from every catalogue without a sign, so both
    # stop the extraction before the template is rewritten.
    missing = [path for path in sources if not path.is_file()]
    marked = [
        path for path in sorted((ROOT / "crates").rglob("*.rs")) if marks_strings(path)
    ]
    unlisted = [path for path in marked if path not in sources]
    for path in missing:
        print(
            f"error: {path.relative_to(ROOT)} is listed in po/POTFILES.in but does not exist",
            file=sys.stderr,
        )
    for path in unlisted:
        print(
            f"error: {path.relative_to(ROOT)} marks strings but is not listed in po/POTFILES.in",
            file=sys.stderr,
        )
    return None if missing or unlisted else sources


def marked_strings(sources: list[Path]) -> dict[str, tuple[list[str], str | None]]:
    """Each msgid with the files that show it and its plural, if it has one."""
    entries: dict[str, tuple[list[str], str | None]] = {}
    for path in sources:
        text = path.read_text(encoding="utf-8")
        rel = str(path.relative_to(ROOT))

        for match in PLURAL.finditer(text):
            singular, plural = clean(match.group(1)), clean(match.group(2))
            refs, _ = entries.get(singular, ([], None))
            if rel not in refs:
                refs.append(rel)
            entries[singular] = (refs, plural)

        for match in SINGULAR.finditer(text):
            msgid = clean(match.group(1))
            refs, plural = entries.get(msgid, ([], None))
            if rel not in refs:
                refs.append(rel)
            entries[msgid] = (refs, plural)
    return entries


def header(version: str, stamp: str) -> list[str]:
    # The header is never marked `fuzzy`, and its fields must not be left at
    # the template defaults. gettext ignores the metadata of a fuzzy header, and
    # tooling that reads the catalogue then sees a project with no name, which
    # translation tools report as an empty textdomain.
    return [
        "# BigNetScreen translation template.",
        "# Copyright (C) 2026 BigCommunity",
        "# This file is distributed under the same license as BigNetScreen.",
        "#",
        'msgid ""',
        'msgstr ""',
        f'"Project-Id-Version: bignetscreen {version}\\n"',
        '"Report-Msgid-Bugs-To: https://github.com/big-comm/BigNetScreen/issues\\n"',
        f'"POT-Creation-Date: {stamp}\\n"',
        '"PO-Revision-Date: YEAR-MO-DA HO:MI+ZONE\\n"',
        '"Last-Translator: BigCommunity <contato@communitybig.org>\\n"',
        '"Language-Team: BigCommunity <contato@communitybig.org>\\n"',
        '"Language: \\n"',
        '"MIME-Version: 1.0\\n"',
        '"Content-Type: text/plain; charset=UTF-8\\n"',
        '"Content-Transfer-Encoding: 8bit\\n"',
        '"Plural-Forms: nplurals=2; plural=(n != 1);\\n"',
        "",
    ]


def main() -> int:
    stamp = _timestamp()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))[
        "workspace"
    ]["package"]["version"]
    sources = listed_sources()
    if sources is None:
        return 1
    entries = marked_strings(sources)
    out = header(version, stamp)
    for msgid in sorted(entries):
        refs, plural = entries[msgid]
        out.append(f"#: {' '.join(refs)}")
        out.append(f'msgid "{escape(msgid)}"')
        if plural is not None:
            out.append(f'msgid_plural "{escape(plural)}"')
            out.append('msgstr[0] ""')
            out.append('msgstr[1] ""')
        else:
            out.append('msgstr ""')
        out.append("")

    OUTPUT.write_text("\n".join(out), encoding="utf-8")
    print(f"{len(entries)} strings extracted into {OUTPUT.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
