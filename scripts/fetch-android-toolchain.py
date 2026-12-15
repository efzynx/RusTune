#!/usr/bin/env python3
"""Download Android SDK platform, build-tools and NDK zips directly.

sdkmanager is a Java program; in restricted sandboxes its network stack may
not reach dl.google.com even though curl/python can. This script reads the
same repository XML sdkmanager uses and fetches the archives with urllib.
"""
import os
import re
import shutil
import sys
import urllib.request
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

REPO = "https://dl.google.com/android/repository/"
ROOT = Path(
    os.environ.get(
        "RUSTUNE_ANDROID_SDK_ROOT",
        Path.home() / "workspace" / "tools" / "android-sdk",
    )
)
CACHE = Path(
    os.environ.get(
        "RUSTUNE_DOWNLOAD_CACHE", Path.home() / "workspace" / "tools" / "downloads"
    )
)
CACHE.mkdir(parents=True, exist_ok=True)


def local(tag):
    return tag.rsplit("}", 1)[-1]


def packages():
    data = urllib.request.urlopen(REPO + "repository2-3.xml", timeout=60).read()
    root = ET.fromstring(data)
    out = {}
    for pkg in root.iter():
        if local(pkg.tag) != "remotePackage":
            continue
        path = pkg.get("path", "")
        for arch in pkg.iter():
            if local(arch.tag) != "archive":
                continue
            host_os = None
            url = None
            for el in arch.iter():
                if local(el.tag) == "host-os":
                    host_os = el.text
                if local(el.tag) == "url":
                    url = el.text
            if url and host_os in (None, "linux"):
                out.setdefault(path, []).append(url)
    return out


def download(url):
    dest = CACHE / Path(url).name
    if dest.exists() and dest.stat().st_size > 1_000_000:
        print(f"cached {dest.name}", flush=True)
        return dest
    print(f"downloading {url}", flush=True)
    tmp = dest.with_suffix(dest.suffix + ".part")
    with urllib.request.urlopen(REPO + url, timeout=120) as resp, open(tmp, "wb") as fh:
        shutil.copyfileobj(resp, fh, length=1024 * 1024)
    tmp.rename(dest)
    print(f"done {dest.name} {dest.stat().st_size // 1_000_000} MB", flush=True)
    return dest


def install(url, target: Path):
    if target.exists() and any(target.iterdir()):
        print(f"already installed {target}", flush=True)
        return
    archive = download(url)
    staging = CACHE / ("extract-" + archive.stem)
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    print(f"extracting {archive.name}", flush=True)
    with zipfile.ZipFile(archive) as zf:
        for info in zf.infolist():
            mode = info.external_attr >> 16
            dest = staging / info.filename
            if (mode & 0o170000) == 0o120000:
                # Symlink: zipfile would otherwise write the target path as
                # a regular text file, breaking e.g. NDK clang -> clang-21.
                link_target = zf.read(info).decode()
                dest.parent.mkdir(parents=True, exist_ok=True)
                if dest.exists() or dest.is_symlink():
                    dest.unlink()
                dest.symlink_to(link_target)
            else:
                zf.extract(info, staging)
                if mode:
                    try:
                        os.chmod(dest, mode)
                    except OSError:
                        pass
    entries = [p for p in staging.iterdir()]
    target.parent.mkdir(parents=True, exist_ok=True)
    if len(entries) == 1 and entries[0].is_dir():
        shutil.move(str(entries[0]), str(target))
    else:
        target.mkdir(parents=True, exist_ok=True)
        for entry in entries:
            shutil.move(str(entry), str(target / entry.name))
    shutil.rmtree(staging, ignore_errors=True)
    print(f"installed {target}", flush=True)


def main():
    pkgs = packages()
    wanted = []
    for path in ("platforms;android-36", "build-tools;36.0.0", "platform-tools"):
        if path in pkgs:
            wanted.append((path, pkgs[path][0]))
        else:
            print(f"WARNING missing {path}", flush=True)
    # Stable NDK only: skip beta/rc archives (e.g. android-ndk-r31-beta1).
    ndks = [
        p
        for p in pkgs
        if p.startswith("ndk;")
        and not any(tag in pkgs[p][0] for tag in ("beta", "-rc", "preview"))
    ]
    def ver(p):
        return [int(x) for x in re.findall(r"\d+", p.split(";", 1)[1])]
    ndks.sort(key=ver)
    if ndks:
        wanted.append((ndks[-1], pkgs[ndks[-1]][0]))
    print("selected:", wanted, flush=True)
    for path, url in wanted:
        parts = path.split(";")
        if parts[0] == "platforms":
            target = ROOT / "platforms" / parts[1]
        elif parts[0] == "build-tools":
            target = ROOT / "build-tools" / parts[1]
        elif parts[0] == "ndk":
            target = ROOT / "ndk" / parts[1]
        else:
            target = ROOT / parts[0]
        install(url, target)
    # Make bundled binaries executable (zip extraction drops the bit).
    for base in (ROOT / "build-tools", ROOT / "platform-tools", ROOT / "ndk"):
        if base.exists():
            for f in base.rglob("*"):
                if f.is_file() and f.suffix in ("", ".sh"):
                    try:
                        os.chmod(f, 0o755)
                    except OSError:
                        pass
    print("ANDROID_TOOLCHAIN_READY", ROOT, flush=True)


if __name__ == "__main__":
    sys.exit(main())
