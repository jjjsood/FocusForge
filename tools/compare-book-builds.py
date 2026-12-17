#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Compare a translated mdBook build with the English one, page by page.

Usage: python3 -I tools/compare-book-builds.py ENGLISH_DIR OTHER_DIR
       python3 -I tools/compare-book-builds.py --selftest

Both builds must hold the same pages, and each page must reference the same
image files and open and close the same block elements in the same order. Words
and inline elements are not compared. Exits 1 on a difference, 2 on a wrong
call or a directory that holds no built book.
"""

from __future__ import annotations

import sys
import tempfile
from collections import Counter
from html.parser import HTMLParser
from itertools import zip_longest
from pathlib import Path

BLOCK_TAGS = {"p", "li", "ul", "ol", "h1", "h2", "h3", "h4", "h5", "h6", "table", "tr", "td", "th", "pre", "blockquote"}


class Page(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.images: Counter[str] = Counter()
        self.blocks: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in BLOCK_TAGS:
            self.blocks.append(f"<{tag}>")
        elif tag == "img":
            self.images[dict(attrs).get("src") or ""] += 1

    def handle_endtag(self, tag: str) -> None:
        # A paragraph moved into the list item before it keeps the order of the start tags.
        if tag in BLOCK_TAGS:
            self.blocks.append(f"</{tag}>")


def parse(path: Path) -> Page:
    page = Page()
    page.feed(path.read_text(encoding="utf-8"))
    return page


def pages(book: Path) -> set[str]:
    return {path.relative_to(book).as_posix() for path in book.rglob("*.html")}


def compare(english: Path, other: Path) -> list[str]:
    wanted, found = pages(english), pages(other)
    problems = [f"{name}: page is missing" for name in sorted(wanted - found)]
    problems += [f"{name}: page is not in the English build" for name in sorted(found - wanted)]
    for name in sorted(wanted & found):
        source, translated = parse(english / name), parse(other / name)
        problems += [f"{name}: image {src} is missing" for src in sorted(source.images - translated.images)]
        problems += [
            f"{name}: image {src} is not on the English page" for src in sorted(translated.images - source.images)
        ]
        for number, (left, right) in enumerate(zip_longest(source.blocks, translated.blocks, fillvalue="the end"), 1):
            if left != right:
                problems.append(f"{name}: block structure differs at element {number}: English {left}, here {right}")
                break
    return problems


def selftest() -> int:
    body = (
        "<h1>Title</h1><ul><li>First item<ul><li>Nested</li></ul><p>After the list.</p></li></ul>"
        '<p>Read <em>this</em> line.</p><img src="img/a.png"><img src="img/a.png"><img src="img/b.png">'
    )
    english = {"index.html": body, "guide/p.html": body, "print.html": body}

    def changed(page: str, old: str, new: str) -> dict[str, str]:
        assert old in english[page], old
        return {**english, page: english[page].replace(old, new, 1)}

    cases = {
        "identical": (english, []),
        "other words and inline elements": (
            changed("guide/p.html", "Read <em>this</em> line.", "<strong>Diese</strong> Zeile <em>lesen</em>, bitte."),
            [],
        ),
        "rewritten image path": (
            changed("guide/p.html", "img/b.png", "img/de/b.png"),
            ["guide/p.html: image img/b.png is missing", "guide/p.html: image img/de/b.png is not on the English page"],
        ),
        "one of two equal images dropped": (
            changed("print.html", '<img src="img/a.png">', ""),
            ["print.html: image img/a.png is missing"],
        ),
        "paragraph merged into the nested item": (
            changed("guide/p.html", "Nested</li></ul><p>After the list.</p>", "Nested After the list.</li></ul>"),
            ["guide/p.html: block structure differs at element 9: English <p>, here </li>"],
        ),
        "paragraph moved into the nested item": (
            changed("guide/p.html", "Nested</li></ul><p>After the list.</p>", "Nested<p>After the list.</p></li></ul>"),
            ["guide/p.html: block structure differs at element 7: English </li>, here <p>"],
        ),
        "page missing": (
            {name: text for name, text in english.items() if name != "guide/p.html"},
            ["guide/p.html: page is missing"],
        ),
        "extra page": ({**english, "new.html": body}, ["new.html: page is not in the English build"]),
    }
    failures = []
    for label, (pages, expected) in cases.items():
        with tempfile.TemporaryDirectory() as tmp:
            for build, content in (("en", english), ("other", pages)):
                for name, text in content.items():
                    path = Path(tmp, build, name)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text, encoding="utf-8")
            problems = compare(Path(tmp, "en"), Path(tmp, "other"))
            if problems != expected:
                failures.append(f"FAIL [{label}]: expected {expected}, got {problems}")
    for line in failures:
        print(line)
    if failures:
        return 1
    print(f"OK: {len(cases)} selftest cases")
    return 0


def main() -> int:
    if sys.argv[1:] == ["--selftest"]:
        return selftest()
    if len(sys.argv) != 3:
        print("usage: compare-book-builds.py ENGLISH_DIR OTHER_DIR | --selftest", file=sys.stderr)
        return 2
    english, other = Path(sys.argv[1]), Path(sys.argv[2])
    for book in (english, other):
        if not (book / "index.html").is_file():
            print(f"no built book at {book} (index.html missing)", file=sys.stderr)
            return 2
    problems = compare(english, other)
    for line in problems:
        print(line)
    print(f"{other} compared with {english}: {len(problems)} differences")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
