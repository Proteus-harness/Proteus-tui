#!/usr/bin/env python3
"""Obtain OpenTUI's static library for Cargo. No package manager or JS host."""
from argparse import ArgumentParser
from contextlib import contextmanager
import errno
from hashlib import sha256
from io import BytesIO
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
from urllib.request import urlopen
from zipfile import ZipFile

ROOT = Path(__file__).resolve().parents[1]
# Pin and hashes from anomalyco/opencode v2.5.1, packages/cli-rs/script/opentui-native.ts.
VERSION = "0.9.15"
HEADER_FNV = 0xC5A63B9A0C654658
RELEASES = {
    "x86_64-unknown-linux-gnu": ("linux-x64", "76a4dfc0ff2bd877e1e821a91843da6c4c5ee4d3b40adc3b626f7750d321c3b0"),
    "aarch64-unknown-linux-gnu": ("linux-arm64", "457612bf41fad42fbe47826e0642a9e4beb2b6ad05d55c4b7e8a6dcc8dc369b2"),
    "x86_64-unknown-linux-musl": ("linux-x64-musl", "978793896da3fa5ef0d080f999dab0365093212ca80c68c9b2af5630f28faea1"),
    "aarch64-unknown-linux-musl": ("linux-arm64-musl", "ff6202d76665e6f752bcdeefda6ae6aae34f2f9bb78d326a439e730a64cec2c9"),
    "x86_64-apple-darwin": ("darwin-x64", "02cf927dbba933d7a5830b11bb9f6d5d32d4f4780d81e4067e4a9d9ab6218f4f"),
    "aarch64-apple-darwin": ("darwin-arm64", "e1536f981b9645ea385bbd5b415e72156f6f4e67c69a4dddffd0ea63e1ad1f29"),
    "x86_64-pc-windows-msvc": ("windows-x64", "13d3bc884c3dff6c851c3a9c6daf80b4a36362b6b861719f782f7b25558a068f"),
    "aarch64-pc-windows-msvc": ("windows-arm64", "9aeac2d36826459fef282be8038ac318505330df2b05b3c3109492fbb82847a6"),
}


def rust_host():
    text = subprocess.check_output(["rustc", "-vV"], cwd=ROOT, text=True)
    return next(line.split(": ", 1)[1] for line in text.splitlines() if line.startswith("host: "))


def header_hash(header):
    value = 0xCBF29CE484222325
    for b in header:
        value = ((value ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return value


def matches_member(open_member, name, path):
    if not path.is_file():
        return False
    with open_member(name) as src, path.open("rb") as current:
        for block in iter(lambda: src.read(128 * 1024), b""):
            if current.read(len(block)) != block:
                return False
        return not current.read(1)


@contextmanager
def verified_archive(filename, expected, archive, cached, offline):
    source = archive or cached
    if source:
        try:
            original = source.open("rb")
        except FileNotFoundError:
            if archive:
                raise
        else:
            # Never install a different file if the original changes during extraction.
            with original, tempfile.TemporaryFile() as snapshot:
                digest = sha256()
                while block := original.read(128 * 1024):
                    digest.update(block)
                    snapshot.write(block)
                if digest.hexdigest() == expected:
                    snapshot.seek(0)
                    yield snapshot
                    return
                if archive or offline:
                    raise SystemExit(f"SHA-256 mismatch for {filename}")
    if offline:
        raise SystemExit(f"Missing OpenTUI archive in offline mode: {cached or filename}")

    url = f"https://github.com/anomalyco/opentui/releases/download/v{VERSION}/{filename}"
    if cached:
        cached.parent.mkdir(parents=True, exist_ok=True)
    # Keep a private, seekable snapshot of the checked bytes without buffering
    # the full download in every parallel build process.
    with tempfile.TemporaryDirectory(dir=cached.parent if cached else None) as temp:
        staged = Path(temp) / filename
        digest = sha256()
        with urlopen(url, timeout=120) as response, staged.open("wb") as output:
            while block := response.read(128 * 1024):
                digest.update(block)
                output.write(block)
        if digest.hexdigest() != expected:
            raise SystemExit(f"SHA-256 mismatch for {filename}")
        try:
            yield staged
        finally:
            if cached:
                # Publish only verified bytes after the ZIP reader closes.
                staged.replace(cached)


def prepare(target, archive, dest, *, cache_dir=None, offline=False):
    platform_name, expected = RELEASES[target]
    filename = f"opentui-native-v{VERSION}-{platform_name}.zip"
    static = "opentui-static.lib" if platform_name.startswith("windows") else "libopentui.a"
    cached = cache_dir / filename if cache_dir else None
    with verified_archive(filename, expected, archive, cached, offline) as source, ZipFile(source) as files:
        header = files.read("opentui.h")
        if header_hash(header) != HEADER_FNV:
            raise SystemExit("OpenTUI header mismatch")

        def open_member(name):
            # The checked bytes are also the installation input.
            return BytesIO(header) if name == "opentui.h" else files.open(name)

        names = [name for name in files.namelist() if re.fullmatch(
            r"(?:LICENSE|COPYING|NOTICE|AUTHORS|PATENTS)[A-Za-z0-9._-]*|[A-Za-z0-9._-]+-SOURCE\.md", name)]
        if "LICENSE" not in names:
            raise SystemExit("Missing license")
        # Read only the named files. A second invocation checks the existing
        # destination and refuses to replace any different installation.
        selected = {"opentui.h": "opentui.h", static: static, **{f"licenses/{n}": n for n in names}}
        if not dest.exists():
            dest.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=dest.parent) as temp:
                staged = Path(temp) / "native"
                (staged / "licenses").mkdir(parents=True)
                for path, name in selected.items():
                    with open_member(name) as src, (staged / path).open("wb") as dst:
                        shutil.copyfileobj(src, dst)
                if not dest.exists():
                    try:
                        staged.rename(dest)
                        return dest
                    except OSError as error:
                        # A concurrent build may have won the rename. Verify its files below.
                        if (error.errno not in (errno.EEXIST, errno.ENOTEMPTY)
                                or dest.is_symlink() or not dest.is_dir()):
                            raise
        # On reuse compare the archive directly, without a temporary second install.
        for path, name in selected.items():
            if not matches_member(open_member, name, dest / path):
                raise SystemExit(f"Conflicting installation in {dest}. Choose a fresh --dest.")
    return dest


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=sorted(RELEASES), help="Rust target triple, defaults to host")
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--archive", type=Path, help="use an already downloaded, pinned archive")
    source.add_argument("--cache-dir", type=Path, help="cache and recheck pinned archives here")
    parser.add_argument("--offline", action="store_true", help="never fetch the archive")
    parser.add_argument("--dest", type=Path, help="destination for OPENTUI_LIB_DIR")
    args = parser.parse_args()
    target = args.target or rust_host()
    if target not in RELEASES:
        raise SystemExit(f"No pinned OpenTUI library for {target}")
    destination = args.dest or ROOT / ".opentui" / ("v" + VERSION) / (args.target or "host")
    offline = args.offline or os.environ.get("CARGO_NET_OFFLINE", "").lower() in ("1", "true", "yes", "on")
    print(prepare(target, args.archive, destination.resolve(), cache_dir=args.cache_dir, offline=offline))
