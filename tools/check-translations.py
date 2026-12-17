#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Check the window's translatable texts and its catalogs.

Usage: python3 -I tools/check-translations.py [--require-complete] [--no-extractor]
       python3 -I tools/check-translations.py --selftest

Reads crates/ui/translations/ (the English template and one directory per language
holding LC_MESSAGES/focusforge-ui.po), the .slint files under crates/ui/ui/ and the
Rust under crates/gui/src/. Rules, one output line per problem:

- catalog: a template entry missing from a language, an entry the template lacks, a
  plural entry whose form count differs from its header's nplurals, a non-empty
  translation whose placeholders ({}, {0}, {n}) differ from its English source, and a
  fuzzy entry, which the window shows like a translation;
- template: the (msgctxt, msgid, msgid_plural) set of one slint-tr-extractor run over
  the sources must equal the committed template's; --no-extractor skips this rule;
- literals: a string literal with a letter bound to a user-facing property in a .slint
  file outside @tr(), and a sentence literal handed to a view struct field or a
  `set_*` call in the Rust sources. crates/ui/translations/kept-literals.tsv lists the
  deliberate ones (`path<TAB>literal as written between the quotes<TAB>reason`); a row
  whose literal is gone from its file is stale.
- tooltips: a button or icon-only control instance without a non-empty `tooltip`, and a
  component that draws a button for its caller (`in property <string> P-tooltip`) whose
  `P-label` or `P-text` is set without `P-tooltip`.

An empty msgstr or plural form is counted per language; --require-complete lists each
one and fails the run. Exits 0 all pass, 1 problems, 2 usage error.
"""

from __future__ import annotations

import json
import re
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
CATALOG = "crates/ui/translations"
CATALOG_FILE = "LC_MESSAGES/focusforge-ui.po"
TEMPLATE_FILE = f"{CATALOG}/focusforge-ui.pot"
UI = "crates/ui/ui"
EXTRACTOR_NAME = "slint-tr-extractor"
INSTALL = f"{EXTRACTOR_NAME} is not on PATH; install it with cargo install --locked {EXTRACTOR_NAME} --version 1.19.1"
KEPT = f"{CATALOG}/kept-literals.tsv"
SHEET = "theme_sheet.slint"
USER_FACING = {
    "text", "title", "tooltip", "label", "heading", "body", "note", "message", "subtitle",
    "placeholder", "name", "choices", "accessible-label", "accessible-description",
    "accessible-placeholder-text",
}
USER_FACING_ENDS = tuple(
    f"-{word}" for word in (
        "text", "label", "title", "tooltip", "heading", "body", "note", "message",
        "name", "detail", "reason", "hint", "placeholder",
    )
)
BUTTONS = {
    "FFButton",
    "FFIconButton",
    "FFMoreToggle",
    "FFPinButton",
    "FFRailAction",
    "FFResetAll",
    "FFSearchField",
    "FFTabStripIconButton",
    "FFUndockControl",
    "WindowControl",
}
# A string literal or a comment, whichever starts first.
LEXEME = r'"(?:\\.|[^"\\\n])*"|//[^\n]*|/\*.*?\*/'
STRING_OR_COMMENT = re.compile(LEXEME, re.S)
# A string literal, a comment or a statement boundary.
SLINT_TOKEN = re.compile(LEXEME + r"|[;{}()]", re.S)
# `Name {`, with the keyword that makes it a declaration instead of an instance.
BLOCK = re.compile(r"(?:\b(component|inherits)\s+)?(?<![\w-])([A-Za-z_][\w-]*)\s*\{")
COMPONENT = re.compile(r"\bcomponent\s+([\w-]+)\s+inherits\s+([\w-]+)\s*\{")
PASSED_ON = re.compile(r"\bin\s+property\s*<\s*string\s*>\s*([\w-]+)-tooltip\b")
# `[in|out|private] [property <T>] name:` or `name <=>` at the start of a statement.
SLINT_BINDING = re.compile(
    r"\s*(?:(?:pure|public|in|out|in-out|private)\s+)*(?:property\s*<[^;]*?>\s*)?([\w-]+)\s*(?::(?!=)|<=>)"
)
SLINT_RETURN = re.compile(r"\s*return\b")
RUST_TOKEN = re.compile(
    r"""r(#*)"[\s\S]*?"\1|"(?:\\[\s\S]|[^"\\])*"|'(?:\\[^']+|[^'\\])'|//[^\n]*|/\*[\s\S]*?\*/"""
)
RUST_TEST_MODULE = re.compile(r"#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{")
RUST_WRAPPER = r"(?:(?:String|SharedString)::from\(\s*|&?format!\(\s*)?"
RUST_HANDOVER = re.compile(
    r"(?:(?<![:\w])[A-Za-z_]\w*\s*:(?!:)|\.set_\w+\()\s*" + RUST_WRAPPER + "$"
)
ESCAPES = {"n": "\n", "t": "\t", "r": "\r"}
KEYWORD = re.compile(r"(msgctxt|msgid_plural|msgid|msgstr)(?:\[(\d+)\])?\s+(\".*)")
PLACEHOLDER = re.compile(r"\{[^{}]*\}")
NPLURALS = re.compile(r"nplurals\s*=\s*(\d+)")


class Report:
    def __init__(self) -> None:
        self.problems: list[str] = []
        self.empties: list[str] = []
        self.empty_counts: dict[str, int] = {}
        self.template_entries = 0
        self.files = 0
        self.buttons = 0
        self.template_checked = False


class Entry(NamedTuple):
    plural: str | None
    forms: dict[int, str]
    flags: frozenset[str]


Key = tuple[str, str]


class PoError(Exception):
    pass


def tag(key: Key) -> str:
    return f"context {json.dumps(key[0], ensure_ascii=False)}, msgid {json.dumps(key[1], ensure_ascii=False)}"


def unquote(raw: str, number: int) -> str:
    quoted = re.fullmatch(r'"((?:\\.|[^"\\])*)"', raw.strip())
    if not quoted:
        raise PoError(f"line {number}: unterminated string")
    return re.sub(r"\\(.)", lambda found: ESCAPES.get(found.group(1), found.group(1)), quoted.group(1))


def parse_po(text: str) -> tuple[dict[Key, Entry], int | None]:
    """The entries by (msgctxt, msgid) and the header's nplurals; `#~` entries are skipped."""
    entries: dict[Key, Entry] = {}
    nplurals = None
    current: dict | None = None
    field: tuple[str, int] | None = None

    def flush() -> None:
        nonlocal current, field, nplurals
        done, current, field = current, None, None
        if done is None:
            return
        if "id" not in done or not done["forms"]:
            raise PoError(f"line {done['line']}: entry without msgid or msgstr")
        key = (done.get("ctx", ""), done["id"])
        if key == ("", ""):
            found = NPLURALS.search(done["forms"].get(0, ""))
            nplurals = int(found.group(1)) if found else None
        elif key in entries:
            raise PoError(f"line {done['line']}: duplicate entry {tag(key)}")
        else:
            entries[key] = Entry(done.get("plural"), done["forms"], frozenset(done["flags"]))

    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line:
            flush()
            continue
        if line.startswith("#"):
            if current is not None and current["forms"]:
                flush()
            if line.startswith("#,"):
                current = current or {"forms": {}, "flags": set(), "line": number}
                current["flags"].update(f.strip() for f in line[2:].split(","))
            continue
        if line.startswith('"'):
            if current is None or field is None:
                raise PoError(f"line {number}: a string outside an entry")
            name, index = field
            part = unquote(line, number)
            if name == "forms":
                current["forms"][index] += part
            else:
                current[name] += part
            continue
        found = KEYWORD.fullmatch(line)
        if not found:
            raise PoError(f"line {number}: unrecognised line")
        word, index, quoted = found.groups()
        if current is not None and current["forms"] and word in ("msgctxt", "msgid"):
            flush()
        current = current or {"forms": {}, "flags": set(), "line": number}
        value = unquote(quoted, number)
        if word == "msgstr":
            at = int(index or 0)
            if index is not None and "plural" not in current:
                raise PoError(f"line {number}: msgstr[{at}] without msgid_plural")
            if index is None and "plural" in current:
                raise PoError(f"line {number}: msgstr after msgid_plural")
            current["forms"][at] = value
            field = ("forms", at)
        else:
            name = {"msgctxt": "ctx", "msgid": "id", "msgid_plural": "plural"}[word]
            current[name] = value
            field = (name, 0)
    flush()
    return entries, nplurals


def load(root: Path, relative: str, report: Report) -> tuple[dict[Key, Entry], int | None] | None:
    path = root / relative
    if not path.is_file():
        report.problems.append(f"{relative}: no such file")
        return None
    try:
        return parse_po(path.read_bytes().decode("utf-8"))
    except UnicodeDecodeError:
        report.problems.append(f"{relative}: not valid UTF-8")
    except PoError as error:
        report.problems.append(f"{relative}: {error}")
    return None


def placeholders(text: str) -> Counter[str]:
    return Counter(PLACEHOLDER.findall(re.sub(r"\{\{|\}\}", "", text)))


def shown(found: Counter[str]) -> str:
    return " ".join(sorted(found.elements())) or "none"


def unescape(raw: str) -> str:
    """A quoted literal's text: `\\u{..}` resolved, `\\{..}` interpolations dropped."""
    body = re.sub(r"\\u\{([0-9a-fA-F]+)\}", lambda found: chr(int(found.group(1), 16)), raw[1:-1])
    body = re.sub(r"\\\{[^}]*\}", "", body)
    return re.sub(r"\\(.)", lambda found: ESCAPES.get(found.group(1), found.group(1)), body)


def blank(text: str) -> str:
    return re.sub(r"[^\n]", " ", text)


def user_facing(name: str) -> bool:
    return name in USER_FACING or name.endswith(USER_FACING_ENDS)


def scan_slint(text: str) -> tuple[list[tuple[int, str]], set[str]]:
    """The literals bound to a user-facing text outside @tr(), and every literal there is."""
    masked = SLINT_TOKEN.sub(lambda found: blank(found.group()) if found.group()[0] == "/" else found.group(), text)
    hits: list[tuple[int, str]] = []
    every: set[str] = set()
    calls: list[bool] = []
    start = 0
    pending: list[tuple[int, str]] = []
    for token in SLINT_TOKEN.finditer(masked):
        lexeme = token.group()
        if lexeme[0] == '"':
            every.add(lexeme[1:-1])
            before, after = masked[start:token.start()], masked[token.end():]
            compared = re.search(r"(?:==|!=)\s*$", before) or re.match(r"\s*(?:==|!=)", after)
            if not any(calls) and not compared:
                pending.append((token.start(), lexeme))
        elif lexeme == "(":
            calls.append(bool(re.match(r"[\w-]", masked[token.start() - 1])))
        elif lexeme == ")":
            calls and calls.pop()
        elif not calls:
            statement = masked[start:token.start()]
            binding = SLINT_BINDING.match(statement)
            if (binding and user_facing(binding.group(1))) or SLINT_RETURN.match(statement):
                hits += [(at, quoted[1:-1]) for at, quoted in pending
                         if any(c.isalpha() for c in unescape(quoted))]
            pending, start = [], token.end()
    return hits, every


def scan_rust(text: str) -> tuple[list[tuple[int, str]], set[str]]:
    """Sentence literals handed to a view struct field or a `set_*` call outside test modules."""
    strings: list[tuple[int, str]] = []
    pieces: list[str] = []
    done = 0
    for token in RUST_TOKEN.finditer(text):
        lexeme = token.group()
        pieces += [text[done:token.start()], blank(lexeme)]
        done = token.end()
        if lexeme[0] == '"':
            strings.append((token.start(), lexeme))
    masked = "".join(pieces) + text[done:]
    dead: list[tuple[int, int]] = []
    for module in RUST_TEST_MODULE.finditer(masked):
        depth, at = 1, module.end()
        while depth and at < len(masked):
            depth += {"{": 1, "}": -1}.get(masked[at], 0)
            at += 1
        dead.append((module.start(), at))
    hits = [
        (at, quoted[1:-1]) for at, quoted in strings
        if re.search(r"[A-Za-z]", unescape(quoted)) and " " in unescape(quoted)
        and not any(low <= at < high for low, high in dead)
        and RUST_HANDOVER.search(masked[max(0, at - 80):at])
    ]
    return hits, {quoted[1:-1] for _, quoted in strings}


def kept_literals(root: Path, report: Report) -> dict[tuple[str, str], int]:
    """The exemption rows, `path<TAB>literal<TAB>reason`, with their line numbers.

    The literal is written as in the source, between the quotes."""
    path = root / KEPT
    if not path.is_file():
        report.problems.append(f"{KEPT}: no such file")
        return {}
    rows: dict[tuple[str, str], int] = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        columns = line.split("\t")
        if len(columns) < 3:
            report.problems.append(f"{KEPT}:{number}: expected path, literal and reason separated by tabs")
        else:
            rows[(columns[0], columns[1])] = number
    return rows


def check_literals(root: Path, report: Report) -> None:
    kept = kept_literals(root, report)
    sources = [
        (scan_slint, sorted(p for p in (root / UI).rglob("*.slint") if p.name != SHEET), '"{}" outside @tr()'),
        (scan_rust, sorted((root / "crates/gui/src").rglob("*.rs")), '"{}" handed to the window'),
    ]
    present: dict[str, set[str]] = {}
    for scan, paths, message in sources:
        for path in paths:
            relative = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            hits, present[relative] = scan(text)
            report.problems += [
                f"{relative}:{text.count(chr(10), 0, at) + 1}: " + message.format(shown)
                for at, shown in hits if (relative, shown) not in kept
            ]
    report.problems += [
        f'{KEPT}:{number}: "{literal}" no longer occurs in {path}'
        for (path, literal), number in kept.items() if literal not in present.get(path, ())
    ]


def check_language(lang: str, template: dict[Key, Entry], loaded, report: Report) -> None:
    entries, nplurals = loaded
    report.problems += [f"{lang}: missing entry {tag(key)}" for key in template if key not in entries]
    report.problems += [f"{lang}: stale entry {tag(key)}" for key in entries if key not in template]
    empty = 0
    for key, entry in entries.items():
        source = template.get(key)
        if source is None:
            continue
        if "fuzzy" in entry.flags:
            report.problems.append(f"{lang}: fuzzy entry {tag(key)}")
        plural = entry.plural is not None or source.plural is not None
        wanted = nplurals if plural else 1
        if wanted is not None and sorted(entry.forms) != list(range(wanted)):
            report.problems.append(
                f"{lang}: plural entry has {len(entry.forms)} forms, "
                f"the header says nplurals={wanted}: {tag(key)}"
            )
        if any(form == "" for form in entry.forms.values()):
            empty += 1
            report.empties.append(f"{lang}: empty entry {tag(key)}")
        for index, form in sorted(entry.forms.items()):
            english = key[1] if index == 0 else source.plural or key[1]
            if form and placeholders(form) != placeholders(english):
                report.problems.append(
                    f"{lang}: placeholders {shown(placeholders(form))} differ from the "
                    f"source's {shown(placeholders(english))} in form {index}: {tag(key)}"
                )
    report.empty_counts[lang] = empty


def check_template_freshness(
    root: Path, files: list[str], template, extractor: list[str] | None, report: Report
) -> None:
    """The template's (msgctxt, msgid, msgid_plural) set must equal the extractor's."""
    report.template_checked = True
    if extractor is None:
        report.problems.append(INSTALL)
        return
    with tempfile.TemporaryDirectory(prefix="check-translations-") as tmp:
        out = Path(tmp, "extracted.pot")
        command = [*extractor, "--no-default-translation-context", "--package-name",
                   "focusforge-ui", "-o", str(out), *files]
        try:
            run = subprocess.run(command, cwd=root, capture_output=True, text=True)
        except OSError as error:
            report.problems.append(f"{EXTRACTOR_NAME} did not start: {error}")
            return
        if run.returncode != 0:
            reason = (run.stderr.strip().splitlines() or ["no message"])[0]
            report.problems.append(f"{EXTRACTOR_NAME} failed (exit {run.returncode}): {reason}")
            return
        try:
            found, _ = parse_po(out.read_bytes().decode("utf-8"))
        except (PoError, UnicodeDecodeError) as error:
            report.problems.append(f"{EXTRACTOR_NAME} output: {error}")
            return
    if template is None:
        return

    def texts(entries) -> dict[tuple[str, str, str | None], Key]:
        return {(*key, entry.plural): key for key, entry in entries.items()}

    committed, extracted = texts(template[0]), texts(found)
    report.problems += [f"{TEMPLATE_FILE}: @tr() text the template lacks: {tag(key)}"
                        for text, key in extracted.items() if text not in committed]
    report.problems += [f"{TEMPLATE_FILE}: entry no source has: {tag(key)}"
                        for text, key in committed.items() if text not in extracted]


def code_of(text: str) -> str:
    """`text` without comments and string contents; line numbers stay."""
    def hollow(found: re.Match[str]) -> str:
        lexeme = found.group()
        if lexeme.startswith('"'):
            return '""' if lexeme == '""' else '"x"'
        return "\n" * lexeme.count("\n") or " "

    return STRING_OR_COMMENT.sub(hollow, text)


def own_block(text: str, opening: int) -> str:
    """The block opened at `text[opening]`, nested blocks as their braces only."""
    depth, own = 0, []
    for char in text[opening:]:
        if char == "}":
            depth -= 1
            if depth == 0:
                break
        if depth == 1:
            own.append(char)
        if char == "{":
            depth += 1
    return "".join(own)


def binding(block: str, name: str) -> str | None:
    """What `block` binds `name` to, or declares as its default."""
    found = re.search(
        r"(?:^|[;{}])\s*(?:(?:[\w-]+\s+)?property\s*<\s*string\s*>\s*)?"
        + name + r"\s*(?::|<=>)\s*([^;]*)",
        block,
    )
    return found.group(1).strip() if found else None


def empty(value: str | None) -> bool:
    return value in (None, '""')


def check_tooltips(root: Path, report: Report) -> None:
    """Every button instance shows a tooltip; a component that draws a button for its caller passes one on."""
    texts = {
        path.relative_to(root).as_posix(): code_of(path.read_text(encoding="utf-8"))
        for path in sorted((root / UI).rglob("*.slint"))
        if path.name != SHEET
    }
    if not texts:
        report.problems.append(f"{UI}: no .slint file found")
        return

    def miss(path: str, at: int, name: str, tooltip: str) -> None:
        line = texts[path].count("\n", 0, at) + 1
        report.problems.append(f"{path}:{line}: {name} has no {tooltip}")

    # Component names are unique across the files; imports are not resolved.
    components: dict[str, tuple[str, str]] = {}
    for path, text in texts.items():
        for found in COMPONENT.finditer(text):
            block = own_block(text, found.end() - 1)
            components[found.group(1)] = (found.group(2), block)
            for prefix in PASSED_ON.findall(block):
                labelled = (binding(block, f"{prefix}-label"), binding(block, f"{prefix}-text"))
                if not all(map(empty, labelled)) and empty(binding(block, f"{prefix}-tooltip")):
                    miss(path, found.start(1), found.group(1), f"{prefix}-tooltip")

    def lineage(name: str) -> list[str]:
        chain = [name]
        while chain[-1] in components:
            chain.append(components[chain[-1]][0])
        return chain

    for path, text in texts.items():
        for found in BLOCK.finditer(text):
            keyword, name = found.groups()
            if keyword == "component":
                continue
            chain = lineage(name)
            block = own_block(text, found.end() - 1)
            blocks = [components[link][1] for link in chain if link in components]
            for prefix in {p for b in blocks for p in PASSED_ON.findall(b)}:
                labelled = (binding(block, f"{prefix}-label"), binding(block, f"{prefix}-text"))
                if not all(map(empty, labelled)) and empty(binding(block, f"{prefix}-tooltip")):
                    miss(path, found.start(2), name, f"{prefix}-tooltip")
            if keyword or BUTTONS.isdisjoint(chain):
                continue
            report.buttons += 1
            value = binding(block, "tooltip")
            if value is None:
                defaults = (binding(b, "tooltip") for b in blocks)
                value = next((v for v in defaults if v is not None), None)
            if empty(value):
                miss(path, found.start(2), name, "tooltip")


def summary(report: Report) -> str:
    empty = ", ".join(f"{lang} {count}" for lang, count in sorted(report.empty_counts.items()))
    return (f"OK: {report.files} .slint files, {report.buttons} button instances, "
            f"{report.template_entries} template entries, "
            f"empty entries: {empty or 'no language'}; "
            f"template {'checked' if report.template_checked else 'not checked'}")


def check(
    root: Path, *, require_complete: bool = False, check_template: bool = True,
    extractor: list[str] | None = None,
) -> Report:
    report = Report()
    files = sorted(p.relative_to(root).as_posix() for p in (root / UI).rglob("*.slint"))
    report.files = len(files)
    catalog = root / CATALOG
    if not catalog.is_dir():
        report.problems.append(f"{CATALOG}: no such directory")
        return report
    template = load(root, TEMPLATE_FILE, report)
    report.template_entries = len(template[0]) if template else 0
    for lang in sorted(path.name for path in catalog.iterdir() if path.is_dir()):
        loaded = load(root, f"{CATALOG}/{lang}/{CATALOG_FILE}", report)
        if loaded and template:
            check_language(lang, template[0], loaded, report)
    if check_template and files:
        check_template_freshness(root, files, template, extractor, report)
    check_literals(root, report)
    check_tooltips(root, report)
    if require_complete:
        report.problems += report.empties
    return report


# ---- selftest -------------------------------------------------------------

POT_PATH = f"{CATALOG}/focusforge-ui.pot"
TSV_PATH = f"{CATALOG}/kept-literals.tsv"
DE_PATH = f"{CATALOG}/de/LC_MESSAGES/focusforge-ui.po"
FR_PATH = f"{CATALOG}/fr/LC_MESSAGES/focusforge-ui.po"
BAR_PATH = "crates/ui/ui/bar.slint"
SHEET_PATH = "crates/ui/ui/theme_sheet.slint"
VIEW_PATH = "crates/gui/src/view.rs"
HEADER = "# path\tliteral\treason\n"
EXTRACTOR = """import os, sys
args = sys.argv[1:]
files = args[args.index("-o") + 2:]
if "--no-default-translation-context" not in args or "focusforge-ui" not in args or not files:
    sys.exit(4)
here = os.path.dirname(os.path.abspath(__file__))
text = open(os.path.join(here, "out.pot"), encoding="utf-8").read()
if text == "FAIL":
    print("boom", file=sys.stderr)
    sys.exit(3)
open(args[args.index("-o") + 1], "w", encoding="utf-8").write(text)
"""


def said(ctx: str, msgid: str) -> str:
    return tag((ctx, msgid))


def entry(ctx, msgid, plural, forms, flags=""):
    return {"ctx": ctx, "id": msgid, "plural": plural, "forms": forms, "flags": flags}


# One singular, one plural, one positional entry; each translation is complete.
SAVE, COUNT, PAIR = 0, 1, 2
TRANSLATED = [
    entry("Bar, save", "Save {}", None, ["Sichern {}"]),
    entry("Bar, count", "{n} file", "{n} files", ["{n} Datei", "{n} Dateien"]),
    entry("Bar, pair", "{0} of {1}", None, ["{0} von {1}"]),
]
TEMPLATE = [dict(e, forms=[""] * len(e["forms"])) for e in TRANSLATED]


def mod(entries, index, **change):
    return [dict(e, **change) if i == index else e for i, e in enumerate(entries)]


def render(entries, plurals="nplurals=2; plural=(n != 1);", raw=""):
    out = ['msgid ""', 'msgstr ""', f'"Plural-Forms: {plurals}\\n"', ""]
    for e in entries:
        if e["flags"]:
            out.append(f"#, {e['flags']}")
        if e["ctx"] is not None:
            out.append(f'msgctxt "{e["ctx"]}"')
        out.append(f'msgid "{e["id"]}"')
        if e["plural"] is None:
            out.append(f'msgstr "{e["forms"][0]}"')
        else:
            out.append(f'msgid_plural "{e["plural"]}"')
            out += [f'msgstr[{i}] "{form}"' for i, form in enumerate(e["forms"])]
        out.append("")
    return "\n".join(out) + raw


def base_tree():
    return {
        POT_PATH: render(TEMPLATE, "nplurals=1; plural=0;"),
        DE_PATH: render(TRANSLATED),
        FR_PATH: render(TRANSLATED),
        TSV_PATH: HEADER,
        BAR_PATH: 'export component Bar inherits Rectangle {\n    Text { text: @tr("Bar, save" => "Save {}"); }\n}\n',
    }


def bar(body: str) -> dict:
    return {BAR_PATH: f"export component Bar inherits Rectangle {{\n{body}\n}}\n"}


def view(body: str) -> dict:
    return {VIEW_PATH: f"fn show() {{\n{body}\n}}\n"}


def kept(path: str, literal: str) -> dict:
    return {TSV_PATH: f"{HEADER}{path}\t{literal}\tkept for the test\n"}


def loud(path: str, line: int, text: str) -> str:
    return f'{path}:{line}: "{text}" outside @tr()'


def handed(line: int, text: str) -> str:
    return f'{VIEW_PATH}:{line}: "{text}" handed to the window'


def cases():
    pot = render(TEMPLATE, "nplurals=1; plural=0;")
    extra = entry("Bar, new", "New", None, [""])
    template = {"template": True}
    de = lambda entries, **kw: {DE_PATH: render(entries, **kw)}
    save = TRANSLATED[SAVE]
    return {
        "clean tree": ({}, {}, [], []),
        "missing entry": (
            de(TRANSLATED[:COUNT] + TRANSLATED[PAIR:]), {},
            [f"de: missing entry {said('Bar, count', '{n} file')}"], []),
        "stale entry": (
            de(TRANSLATED + [entry("Bar, gone", "Gone", None, ["Weg"])]), {},
            [f"de: stale entry {said('Bar, gone', 'Gone')}"], []),
        "wrong plural form count": (
            de(mod(TRANSLATED, COUNT, forms=["{n} Datei"])), {},
            ["de: plural entry has 1 forms, the header says nplurals=2: "
             + said("Bar, count", "{n} file")], []),
        "obsolete entry ignored": (
            de(TRANSLATED, raw='#~ msgid "Old"\n#~ msgstr "Alt"\n'), {}, [], []),
        "dropped placeholder": (
            de(mod(TRANSLATED, SAVE, forms=["Sichern"])), {},
            ["de: placeholders none differ from the source's {} in form 0: "
             + said("Bar, save", "Save {}")], []),
        "extra placeholder": (
            de(mod(TRANSLATED, SAVE, forms=["Sichern {} {}"])), {},
            ["de: placeholders {} {} differ from the source's {} in form 0: "
             + said("Bar, save", "Save {}")], []),
        "plural form missing {n}": (
            de(mod(TRANSLATED, COUNT, forms=["{n} Datei", "Dateien"])), {},
            ["de: placeholders none differ from the source's {n} in form 1: "
             + said("Bar, count", "{n} file")], []),
        "reordered positional": (
            de(mod(TRANSLATED, PAIR, forms=["{1} von {0}"])), {}, [], []),
        "escaped braces": (
            {POT_PATH: render(mod(TEMPLATE, SAVE, id="Save {{}} {}"), "nplurals=1; plural=0;"),
             DE_PATH: render(mod(TRANSLATED, SAVE, id="Save {{}} {}", forms=["{{x}} {}"])),
             FR_PATH: render(mod(TRANSLATED, SAVE, id="Save {{}} {}", forms=["{{y}} {}"]))},
            {}, [], []),
        "plural source placeholders": (
            {path: render(mod(tpl, COUNT, id="One file", forms=forms), plurals)
             for path, tpl, forms, plurals in (
                 (POT_PATH, TEMPLATE, ["", ""], "nplurals=1; plural=0;"),
                 (DE_PATH, TRANSLATED, ["Eine Datei", "{n} Dateien"], "nplurals=2; plural=(n != 1);"),
                 (FR_PATH, TRANSLATED, ["Un fichier", "{n} fichiers"], "nplurals=2; plural=(n != 1);"))},
            {}, [], []),
        "empty msgstr": (
            de(mod(TRANSLATED, SAVE, forms=[""])), {}, [],
            ["de: empty entry " + said("Bar, save", "Save {}")]),
        "one empty plural form": (
            de(mod(TRANSLATED, COUNT, forms=["{n} Datei", ""])), {}, [],
            ["de: empty entry " + said("Bar, count", "{n} file")]),
        "require-complete fails on empty": (
            de(mod(TRANSLATED, SAVE, forms=[""])), {"complete": True},
            ["de: empty entry " + said("Bar, save", "Save {}")],
            ["de: empty entry " + said("Bar, save", "Save {}")]),
        "default run passes with empty entries": (
            de(TEMPLATE), {}, [],
            [f"de: empty entry {said(e['ctx'], e['id'])}" for e in TEMPLATE]),
        "fuzzy fails": (
            de(mod(TRANSLATED, SAVE, flags="fuzzy")), {},
            ["de: fuzzy entry " + said("Bar, save", "Save {}")], []),
        "unterminated string": (
            {DE_PATH: render(TRANSLATED).replace('"Sichern {}"', '"Sichern {}')}, {},
            [f"{DE_PATH}: line 7: unterminated string"], []),
        "stray plural index": (
            {DE_PATH: render(TRANSLATED).replace('msgstr "Sichern {}"', 'msgstr[1] "Sichern {}"')},
            {}, [f"{DE_PATH}: line 7: msgstr[1] without msgid_plural"], []),
        "not utf-8": (
            {DE_PATH: render(TRANSLATED).encode("utf-8") + b'\xff'}, {},
            [f"{DE_PATH}: not valid UTF-8"], []),
        "missing language file": (
            {DE_PATH: None, f"{CATALOG}/de/notes.txt": "a directory without its catalog"}, {},
            [f"{DE_PATH}: no such file"], []),
        "template matches extractor": ({}, template, [], []),
        "stale template": (
            {}, {**template, "extracted": render(TEMPLATE + [extra], "nplurals=1; plural=0;")},
            [f"{POT_PATH}: @tr() text the template lacks: " + said("Bar, new", "New")], []),
        "template entry without a source": (
            {}, {**template, "extracted": render(TEMPLATE[:PAIR], "nplurals=1; plural=0;")},
            [f"{POT_PATH}: entry no source has: " + said("Bar, pair", "{0} of {1}")], []),
        "references differ only": (
            {}, {**template, "extracted": pot.replace(
                'msgctxt "Bar, save"', '#: crates/ui/ui/other.slint\nmsgctxt "Bar, save"'
            ).replace("Plural-Forms", "POT-Creation-Date: 1999\\n\"\n\"Plural-Forms")},
            [], []),
        "extractor absent": ({}, {**template, "extractor": None}, [INSTALL], []),
        "no-extractor skips freshness": (
            {}, {"extracted": render(TEMPLATE + [extra], "nplurals=1; plural=0;"),
                 "summary": "template not checked"}, [], []),
        "extractor output unreadable": (
            {}, {**template, "extracted": "# a comment\nwrapped without a prefix\n"},
            ["slint-tr-extractor output: line 2: unrecognised line"], []),
        "extractor fails": (
            {}, {**template, "extracted": "FAIL"}, ["slint-tr-extractor failed (exit 3): boom"], []),
        "no slint file": (
            {BAR_PATH: None}, template, ["crates/ui/ui: no .slint file found"], []),
        "bare literal": (bar('    Text { text: "Save"; }'), {}, [loud(BAR_PATH, 2, "Save")], []),
        "property default": (
            bar('    in property <string> label: "Name";'), {}, [loud(BAR_PATH, 2, "Name")], []),
        "ternary branch": (
            bar('    Text { text: root.on ? "On" : "Off"; }'), {},
            [loud(BAR_PATH, 2, "On"), loud(BAR_PATH, 2, "Off")], []),
        "concatenated literal": (
            bar('    Text { text: "Open as " + root.n + " projects"; }'), {},
            [loud(BAR_PATH, 2, "Open as "), loud(BAR_PATH, 2, " projects")], []),
        "choices array": (
            bar('    in property <[string]> choices: ["Alpha", "Beta"];'), {},
            [loud(BAR_PATH, 2, "Alpha"), loud(BAR_PATH, 2, "Beta")], []),
        "suffixed property": (
            bar('    Foot { confirm-label: "Go"; tooltip-detail: "Ctrl"; accessible-label: "Row"; }'), {},
            [loud(BAR_PATH, 2, "Go"), loud(BAR_PATH, 2, "Ctrl"), loud(BAR_PATH, 2, "Row")], []),
        "lookup return literal": (
            bar('    pure function word(key: string) -> string {\n'
                '        if key == "A" { return "Alpha"; }\n    }'), {},
            [loud(BAR_PATH, 3, "Alpha")], []),
        "wrapped literal": (
            bar('    Text { text: @tr("Bar, save" => "Save {}"); }\n'
                '    Text { text: root.n == 1 ? @tr("c" => "One") : @tr("c" => "{n} a" | "{n} b" % root.n); }'),
            {}, [], []),
        "enum-like property": (
            bar('    Banner { kind: "warning"; icon: "save"; }'), {}, [], []),
        "comparison operand": (
            bar('    Text { text: root.mode == "align" ? @tr("c" => "A") : @tr("c" => "B"); }\n'
                '    Text { text: "x" != root.key ? @tr("c" => "A") : @tr("c" => "B"); }'), {}, [], []),
        "callback argument": (
            bar('    Text { text: Shell.word("Hello"); clicked => { Shell.open("Settings"); } }'),
            {}, [], []),
        "escaped glyph": (bar('    Text { text: "\\u{2713}"; }'), {}, [], []),
        "punctuation only": (bar('    Text { text: "\u00b7" + "+" + " "; }'), {}, [], []),
        "comments and strings": (
            bar('    // text: "Hidden";\n    /* text: "Hid\n" */ Text { text: "a } ; {"; }'), {},
            [loud(BAR_PATH, 4, "a } ; {")], []),
        "theme sheet left out": ({SHEET_PATH: 'component Sheet { Text { text: "Sample"; } }'}, {}, [], []),
        "kept literal": ({**bar('    Text { text: "Save"; }'), **kept(BAR_PATH, "Save")}, {}, [], []),
        "stale kept literal": (
            kept(BAR_PATH, "Gone"), {},
            [f'{TSV_PATH}:2: "Gone" no longer occurs in {BAR_PATH}'], []),
        "rust sentence literal": (
            view("    let quote = '\"';\n    // Row { title: \"In a comment\" }\n"
                 '    Row { title: "Open the stack".into(), n: 1 }'), {},
            [handed(4, "Open the stack")], []),
        "rust set call": (
            view('    window.set_status("Nothing to show".into());\n'
                 '    window.set_note(SharedString::from("Not ready yet"));'), {},
            [handed(2, "Nothing to show"), handed(3, "Not ready yet")], []),
        "rust exempted literal": (
            {**view('    Row { title: "Open the stack".into() }'), **kept(VIEW_PATH, "Open the stack")},
            {}, [], []),
        "rust kept escaped literal": (
            {**view('    Row { detail: "missing: a\\nchanged: b".into() }'),
             **kept(VIEW_PATH, "missing: a\\nchanged: b")}, {}, [], []),
        "rust enum-like literal": (
            view('    Row { kind: "align".into() };\n    window.set_mode("fuse".into());'), {}, [], []),
        "rust test module": (
            view('    Row { kind: 1 };\n}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n'
                 '        Row { title: "Open the stack".into() };\n        if true { }'), {}, [], []),
        "rust non-handover literal": (
            view('    let message = "Open the stack";\n    println!("not a hand over");\n'
                 '    assert_eq!(x, "a b c");\n    window.set_n(f("two words"));'), {}, [], []),
        "missing catalog directory": (
            {POT_PATH: None, DE_PATH: None, FR_PATH: None, TSV_PATH: None}, {},
            [f"{CATALOG}: no such directory"], []),
    }


def tooltip_cases():
    """label: (files under crates/ui/ui, expected problems, expected button count)"""

    def tbar(body: str) -> str:
        return f"export component Bar inherits Rectangle {{\n{body}\n}}\n"

    derived = "component FieldButton inherits FFIconButton { width: 1px; }\n"
    pin = (
        "export component FFPinButton inherits Rectangle {\n"
        "    in property <string> tooltip: root.name;\n}\n"
    )
    foot = (
        "export component Foot inherits Rectangle {\n"
        '    in property <string> confirm-label: "Confirm";\n'
        '    in property <string> confirm-tooltip: "Do it";\n}\n'
    )
    at = "crates/ui/ui/shell/bar.slint"
    foot_at = "crates/ui/ui/components/foot.slint"
    return {
        "bare instance": (
            {"shell/bar.slint": tbar("    b := FFIconButton {\n        x: 0px;\n    }")},
            [f"{at}:2: FFIconButton has no tooltip"], 1),
        "empty tooltip": (
            {"shell/bar.slint": tbar('    FFIconButton { tooltip: ""; }')},
            [f"{at}:2: FFIconButton has no tooltip"], 1),
        "repeated instance": (
            {"shell/bar.slint": tbar("    for name[i] in root.names: FFIconButton { x: 0px; }")},
            [f"{at}:2: FFIconButton has no tooltip"], 1),
        "derived of a derived component": (
            {"shell/bar.slint": derived + "component Folder inherits FieldButton { }\n"
                                + tbar("    if root.open: Folder { }")},
            [f"{at}:4: Folder has no tooltip"], 1),
        "tooltip on a child or the detail line alone": (
            {"shell/bar.slint": tbar(
                '    FFIconButton {\n        Rectangle { tooltip: "Open"; }\n'
                '        tooltip-detail: "Ctrl + O";\n    }')},
            [f"{at}:2: FFIconButton has no tooltip"], 1),
        "each with a tooltip": (
            {"shell/bar.slint": derived + tbar(
                '    b := FFIconButton { x: 0px; tooltip: @tr("Bar, button tooltip" => "Open"); }\n'
                "    for name[i] in root.names: FFUndockControl { tooltip: name }\n"
                "    if root.open: FieldButton { tooltip <=> root.hint; }\n"
                "    FFTabStripIconButton {\n        tooltip: root.label;\n    }")},
            [], 4),
        "default tooltip, bare instance": (
            {"components/ff_pin_button.slint": pin, "shell/bar.slint": tbar("    FFPinButton { }")},
            [], 1),
        "default tooltip overridden with nothing": (
            {"components/ff_pin_button.slint": pin,
             "shell/bar.slint": tbar('    FFPinButton { tooltip: ""; }')},
            [f"{at}:2: FFPinButton has no tooltip"], 1),
        "default set where a component is derived": (
            {"shell/bar.slint": "component Close inherits FFIconButton { tooltip: root.name; }\n"
                                + tbar("    Close { }")},
            [], 1),
        "comments and strings": (
            {"shell/bar.slint": "// FFIconButton {\n/* FFIconButton {\n} */\n" + tbar(
                '    FFIconButton {\n        name: "a } // {"; /* } */\n'
                '        tooltip: "Open {0}"; // }\n    }\n'
                '    FFIconButton { // tooltip: "x";\n        name: "; tooltip: y";\n    }')},
            [f"{at}:9: FFIconButton has no tooltip"], 2),
        "labelled buttons": (
            {"shell/bar.slint": tbar('    FFButton { text: "Run"; }\n'
                                     '    FFRailAction { label: "New"; }\n'
                                     '    FFButton { text: "Run"; tooltip: "Start it"; }')},
            [f"{at}:2: FFButton has no tooltip", f"{at}:3: FFRailAction has no tooltip"], 3),
        "label handed to a component without its tooltip": (
            {"components/foot.slint": foot,
             "shell/bar.slint": tbar('    Foot { confirm-label: "Go"; }\n'
                                     '    Foot { confirm-label: ""; }\n'
                                     '    Foot { confirm-label: "Go"; confirm-tooltip: "Start"; }\n'
                                     '    Foot { }')},
            [f"{at}:2: Foot has no confirm-tooltip"], 0),
        "label handed on where a component is derived": (
            {"components/foot.slint": foot,
             "shell/bar.slint": 'component Ask inherits Foot { confirm-label: root.word; }\n'
                                + tbar("    Ask { }")},
            [f"{at}:1: Foot has no confirm-tooltip"], 0),
        "default label without a default tooltip": (
            {"components/foot.slint": foot.replace('"Do it"', '""')},
            [f"{foot_at}:1: Foot has no confirm-tooltip"], 0),
        "theme sheet left out": (
            {"theme_sheet.slint": tbar("    FFIconButton { }"), "shell/bar.slint": tbar("")},
            [], 0),
        "nothing to read": ({}, ["crates/ui/ui: no .slint file found"], 0),
    }


def selftest() -> int:
    failures = 0
    all_cases = cases()
    tooltips = tooltip_cases()
    for label, (files, expected, count) in tooltips.items():
        with tempfile.TemporaryDirectory(prefix="check-translations-selftest-") as tmp:
            for name, content in files.items():
                path = Path(tmp, UI, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
            report = Report()
            check_tooltips(Path(tmp), report)
            if (report.problems, report.buttons) != (expected, count):
                failures += 1
                print(f"FAIL [tooltip: {label}]: expected {(expected, count)}, got {(report.problems, report.buttons)}")
    for label, (changes, options, problems, empties) in all_cases.items():
        with tempfile.TemporaryDirectory(prefix="check-translations-selftest-") as tmp:
            root = Path(tmp)
            for name, content in {**base_tree(), **changes}.items():
                path = root / name
                if content is None:
                    continue
                path.parent.mkdir(parents=True, exist_ok=True)
                data = content if isinstance(content, bytes) else content.encode("utf-8")
                path.write_bytes(data)
            fake = Path(tmp, "fake-extractor")
            fake.mkdir()
            (fake / "extract.py").write_text(EXTRACTOR, encoding="utf-8")
            (fake / "out.pot").write_text(
                options.get("extracted", render(TEMPLATE, "nplurals=1; plural=0;")), encoding="utf-8")
            command = [sys.executable, str(fake / "extract.py")] if "extractor" not in options else None
            report = check(
                root, require_complete=options.get("complete", False),
                check_template=options.get("template", False), extractor=command)
            got = (report.problems, report.empties)
            if got != (problems, empties) or options.get("summary", "") not in summary(report):
                failures += 1
                print(f"FAIL [{label}]: expected {(problems, empties)}, got {got}; summary {summary(report)!r}")
    if failures:
        print(f"check-translations --selftest: {failures} of {len(all_cases) + len(tooltips)} cases failed")
        return 1
    print(f"OK: {len(all_cases) + len(tooltips)} selftest cases")
    return 0


def main(argv: list[str]) -> int:
    flags = set(argv)
    if flags == {"--selftest"}:
        return selftest()
    if not flags <= {"--require-complete", "--no-extractor"} or len(flags) != len(argv):
        print("usage: check-translations.py [--require-complete] [--no-extractor] | --selftest", file=sys.stderr)
        return 2
    extractor = shutil.which(EXTRACTOR_NAME)
    report = check(
        ROOT, require_complete="--require-complete" in flags,
        check_template="--no-extractor" not in flags, extractor=[extractor] if extractor else None,
    )
    for line in report.problems:
        print(line)
    if report.problems:
        return 1
    print(summary(report))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
