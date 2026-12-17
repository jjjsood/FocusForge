#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Selftest for tools/release-assets.py: each refusal gets a red case beside the green one."""
from __future__ import annotations

import hashlib
import importlib.util
import re
import tarfile
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("release_assets", ROOT / "tools/release-assets.py")
assets = importlib.util.module_from_spec(spec)
assert spec and spec.loader
spec.loader.exec_module(assets)

VERSION = "1.2.3-rc.4"
CHANGELOG = "# Changelog\n\n## [Unreleased]\n\n### Added\n\n- Stacking.\n\n## [1.0.0] - 2026-01-01\n\n- Old.\n"


def refused(problems: list[str], needle: str) -> None:
    assert any(needle in problem for problem in problems), (needle, problems)


def source(directory: Path) -> Path:
    inputs = directory / "in"
    inputs.mkdir()
    for name in assets.payload(VERSION):
        (inputs / name).write_bytes(name.encode())
    return inputs


def archives(directory: Path) -> None:
    (directory / "LICENSE").write_text("license")
    (directory / "NOTICE").write_text("notice")
    binary = directory / "focusforge-cli"
    binary.write_bytes(b"binary")
    tarball = assets.cli_archive(binary, "x86_64-unknown-linux-gnu", directory / "out", directory)
    with tarfile.open(tarball) as handle:
        members = {member.name: member for member in handle.getmembers()}
    folder = "focusforge-cli-x86_64-unknown-linux-gnu"
    assert set(members) == {f"{folder}/focusforge-cli", f"{folder}/LICENSE", f"{folder}/NOTICE"}
    assert members[f"{folder}/focusforge-cli"].mode == 0o755 and tarball.name == f"{folder}.tar.xz"
    archive = assets.cli_archive(binary, "x86_64-pc-windows-msvc", directory / "out", directory)
    with zipfile.ZipFile(archive) as handle:
        assert sorted(handle.namelist()) == sorted(f"focusforge-cli-x86_64-pc-windows-msvc/{name}" for name in ("focusforge-cli.exe", "LICENSE", "NOTICE"))
    for target, path in (("riscv64-unknown-linux-gnu", binary), ("x86_64-unknown-linux-gnu", directory / "missing")):
        try:
            assets.cli_archive(path, target, directory / "out", directory)
        except ValueError:
            pass
        else:
            raise AssertionError(f"accepted {target} {path.name}")


def portable(directory: Path) -> None:
    sources = {name: directory / name for name in ("focusforge-gui.exe", "focusforge-cli.exe", "LICENSE", "NOTICE")}
    for name, path in sources.items():
        path.write_bytes(f"bytes of {name}".encode())

    def pack() -> Path:
        return assets.portable_archive(sources["focusforge-gui.exe"], sources["focusforge-cli.exe"], directory / "out", directory, VERSION)

    stem = f"FocusForge-{VERSION}-x86_64-portable"
    archive = pack()
    assert archive.name == f"{stem}.zip"
    with zipfile.ZipFile(archive) as handle:
        assert sorted(handle.namelist()) == sorted(f"{stem}/{name}" for name in sources)
        for name, path in sources.items():
            assert handle.read(f"{stem}/{name}") == path.read_bytes(), name
    for path in sources.values():
        kept = path.read_bytes()
        path.unlink()
        try:
            pack()
        except ValueError as error:
            assert str(error) == f"missing input: {path}", error
        else:
            raise AssertionError(f"packed without {path.name}")
        path.write_bytes(kept)


def manifest_fields(path: Path) -> list[tuple[str, str]]:
    """Each `key: value` line of a winget manifest, list dashes and quotes dropped."""
    matches = (re.match(r"\s*(?:- )?(\w+): (.+)$", line) for line in path.read_text().splitlines())
    return [(match.group(1), match.group(2).strip("'")) for match in matches if match]


def winget(directory: Path) -> None:
    inputs = [directory / name for name in ("focusforge-gui.exe", "focusforge-cli.exe", "LICENSE", "NOTICE")]
    package = "FocusForge.FocusForge"
    suffixes = {"version": "", "installer": ".installer", "defaultLocale": ".locale.en-US"}
    for version in ("0.3.0", "0.4.0-rc.1"):
        for path in inputs:
            path.write_bytes(f"{version} build of {path.name}".encode())
        archive = assets.portable_archive(inputs[0], inputs[1], directory / version, directory, version)
        stem = f"FocusForge-{version}-x86_64-portable"
        digest = hashlib.sha256(archive.read_bytes()).hexdigest().upper()
        for repo in ("o/r", "someone/else"):
            out = directory / version / repo
            files = {kind: out / f"{package}{suffix}.yaml" for kind, suffix in suffixes.items()}
            assert sorted(assets.winget_manifest(archive, version, repo, out)) == sorted(files.values()) == sorted(out.iterdir())
            fields = {kind: manifest_fields(path) for kind, path in files.items()}
            for kind, path in files.items():
                assert path.read_text().startswith(f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.{kind}.1.12.0.schema.json\n"), path
                for field in (("PackageIdentifier", package), ("PackageVersion", version), ("ManifestType", kind), ("ManifestVersion", "1.12.0")):
                    assert field in fields[kind], (path.name, field)
            base = f"https://github.com/{repo}/releases/download/v{version}"
            for field in (
                ("InstallerType", "zip"), ("NestedInstallerType", "portable"), ("Architecture", "x64"),
                ("InstallerUrl", f"{base}/{stem}.zip"), ("InstallerSha256", digest),
            ):
                assert field in fields["installer"], field
            # winget does not support Scope for portable packages and warns about it.
            assert not re.search(r"^\s*(?:- )?Scope:", files["installer"].read_text(), re.M), "installer manifest has a Scope line"
            assert [field for field in fields["installer"] if field[0] in ("RelativeFilePath", "PortableCommandAlias")] == [
                ("RelativeFilePath", f"{stem}\\focusforge-gui.exe"), ("PortableCommandAlias", "focusforge-gui"),
                ("RelativeFilePath", f"{stem}\\focusforge-cli.exe"), ("PortableCommandAlias", "focusforge-cli"),
            ]
            for field in (
                ("PackageLocale", "en-US"), ("Publisher", "FocusForge"), ("PackageName", "FocusForge"),
                ("License", "GPL-3.0-only"), ("PackageUrl", f"https://github.com/{repo}"),
            ):
                assert field in fields["defaultLocale"], field
            assert dict(fields["defaultLocale"])["ShortDescription"]
            assert ("DefaultLocale", "en-US") in fields["version"]

            local = directory / version / "local" / repo
            assets.winget_manifest(archive, version, repo, local, "http://127.0.0.1:8765")
            for path in files.values():
                assert (local / path.name).read_text() == path.read_text().replace(base, "http://127.0.0.1:8765"), path.name
            assert ("InstallerUrl", f"http://127.0.0.1:8765/{stem}.zip") in manifest_fields(local / files["installer"].name)

    def refusal(zip_path: Path, repo: str, needle: str) -> None:
        try:
            assets.winget_manifest(zip_path, VERSION, repo, directory / "refused")
        except ValueError as error:
            assert needle in str(error), (needle, error)
        else:
            raise AssertionError(f"accepted {zip_path} for {repo}")
        assert not (directory / "refused").exists(), zip_path

    stem = f"FocusForge-{VERSION}-x86_64-portable"

    def zipped(folder: str, members: list[str]) -> Path:
        (directory / folder).mkdir()
        path = directory / folder / f"{stem}.zip"
        with zipfile.ZipFile(path, "w") as handle:
            for member in members:
                handle.writestr(member, "x")
        return path

    both = [f"{stem}/focusforge-gui.exe", f"{stem}/focusforge-cli.exe"]
    good = zipped("good", both)
    missing = directory / "gone" / f"{stem}.zip"
    refusal(missing, "o/r", str(missing))
    renamed = directory / "renamed.zip"
    renamed.write_bytes(good.read_bytes())
    refusal(renamed, "o/r", str(renamed))
    refusal(zipped("no-gui", both[1:]), "o/r", f"{stem}/focusforge-gui.exe")
    refusal(zipped("cli-at-root", [both[0], "focusforge-cli.exe"]), "o/r", f"{stem}/focusforge-cli.exe")
    refusal(good, "noslash", "noslash")
    good.write_bytes(b"not an archive")
    refusal(good, "o/r", str(good))


def submit_gate() -> None:
    """Only a stable tag, after publishing and the install test, may submit the manifest."""
    workflow = (ROOT / ".github/workflows/release.yml").read_text()
    job = re.search(r"^  winget-submit:\n((?:    .*\n|\n)+)", workflow, re.M)
    assert job, "release.yml has no winget-submit job"
    keys = dict(re.findall(r"^    ([\w-]+): *(.*)$", job.group(1), re.M))
    assert keys.get("if") == "github.ref_type == 'tag' && needs.meta.outputs.prerelease == 'false'", keys.get("if")
    needs = set(re.findall(r"[\w-]+", keys.get("needs", "")))
    assert {"publish", "winget"} <= needs, needs
    assert keys.get("environment") == "winget", keys.get("environment")


def changelog() -> None:
    assert assets.changelog_section(CHANGELOG, "1.0.0") == "- Old."
    assert assets.changelog_section(CHANGELOG, VERSION) == "### Added\n\n- Stacking."
    try:
        assets.changelog_section("# Changelog\n\n## [Unreleased]\n", VERSION)
    except ValueError:
        pass
    else:
        raise AssertionError("empty changelog accepted")


def release(directory: Path) -> None:
    changes = directory / "CHANGELOG.md"
    changes.write_text(CHANGELOG)
    out = directory / "release"
    assert assets.assemble(source(directory), out, VERSION, changes, "o/r") == []
    assert assets.check(out, VERSION) == []
    notes = (out / "notes.md").read_text()
    # Installers come before the command-line archives, and the names link to this tag.
    assert notes.index(f"FocusForge-{VERSION}-x86_64.msi") < notes.index("focusforge-cli-x86_64-pc-windows-msvc.zip")
    assert f"https://github.com/o/r/releases/download/v{VERSION}/FocusForge-{VERSION}-aarch64.dmg" in notes and "- Stacking." in notes
    zipped = f"FocusForge-{VERSION}-x86_64-portable.zip"
    assert zipped in assets.payload(VERSION)
    assert zipped in next(line for line in notes.splitlines() if line.startswith("| **Windows"))
    files = out / "files"
    assert sorted(item.name for item in files.iterdir()) == sorted([*assets.payload(VERSION), "SHA256SUMS"])

    for extra in ("extra.json", "symbols.tar.gz"):
        (files / extra).write_text("x")
        refused(assets.check(out, VERSION), f"unexpected file {extra}")
        (files / extra).unlink()

    for name in (f"FocusForge-{VERSION}-x86_64.msi", zipped):
        kept = (files / name).read_bytes()
        (files / name).unlink()
        refused(assets.check(out, VERSION), f"release would lack {name}")
        (files / name).mkdir()
        refused(assets.check(out, VERSION), f"non-file: {name}")
        (files / name).rmdir()
        (files / name).write_bytes(b"")
        refused(assets.check(out, VERSION), f"empty file: {name}")
        (files / name).write_bytes(kept + b"tampered")
        refused(assets.check(out, VERSION), f"SHA256SUMS: no matching line for {name}")
        (files / name).write_bytes(kept)
        assert assets.check(out, VERSION) == []

    link = files / "focusforge-cli-aarch64-apple-darwin.tar.xz"
    original = link.read_bytes()
    link.unlink()
    link.symlink_to(directory / "in" / link.name)
    refused(assets.check(out, VERSION), "non-file")
    link.unlink()
    link.write_bytes(original)

    (out / "notes.md").write_text("no names here")
    refused(assets.check(out, VERSION), "notes.md does not name")
    (out / "notes.md").write_text(notes)
    (out / "stray").write_text("x")
    refused(assets.check(out, VERSION), "expected exactly files/ and notes.md")
    (out / "stray").unlink()
    refused(assets.check(directory / "nowhere", VERSION), "expected files/ and notes.md")

    (directory / "partial").mkdir()
    refused(assets.assemble(directory / "partial", directory / "partial-out", VERSION, changes, None), "release would lack")
    (directory / "in" / zipped).unlink()
    assert assets.assemble(directory / "in", directory / "partial-out", VERSION, changes, None) == [f"release would lack {zipped}"]


def main() -> None:
    changelog()
    with tempfile.TemporaryDirectory() as temp:
        archives(Path(temp))
    with tempfile.TemporaryDirectory() as temp:
        portable(Path(temp))
    with tempfile.TemporaryDirectory() as temp:
        winget(Path(temp))
    submit_gate()
    with tempfile.TemporaryDirectory() as temp:
        release(Path(temp))
    print("release assets selftest: PASS")


if __name__ == "__main__":
    main()
