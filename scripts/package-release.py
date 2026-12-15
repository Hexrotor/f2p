#!/usr/bin/env python3
"""Package an f2p release binary, guides and target-specific notices."""

import argparse
import json
import re
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path

CROSS_TARGETS = {
    "aarch64-unknown-linux-gnu": "linux_arm64",
    "armv7-unknown-linux-gnueabihf": "linux_armv7",
    "x86_64-unknown-linux-musl": "linux_amd64_static",
    "aarch64-unknown-linux-musl": "linux_arm64_static",
    "armv7-unknown-linux-musleabihf": "linux_armv7_static",
    "aarch64-linux-android": "android_arm64",
    "armv7-linux-androideabi": "android_armv7",
}

TARGETS = {
    **CROSS_TARGETS,
    "x86_64-unknown-linux-gnu": "linux_amd64",
    "x86_64-pc-windows-msvc": "windows_amd64",
    "aarch64-apple-darwin": "darwin_arm64",
}


def dependencies(target):
    # Use the same features and target as the release. Cargo metadata alone
    # also resolves tests, build scripts and other workspace members.
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--filter-platform", target,
    ]))
    tree = subprocess.check_output([
        "cargo", "tree", "--locked", "-p", "f2p-cli", "--target", target,
        "--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}",
    ], encoding="utf-8")
    wanted = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    packages = [p for p in metadata["packages"] if (p["name"], "v" + p["version"]) in wanted]
    if not wanted or len(packages) != len(wanted):
        raise ValueError("Cargo tree and metadata disagree on release dependencies")
    members = set(metadata["workspace_members"])
    external = [p for p in packages if p["id"] not in members]
    vendored = {p["name"] for p in external if not p["source"]}
    expected = {p.parent.name for p in Path("crates/f2p-p2p/vendor").glob("*/Cargo.toml")}
    if vendored != expected:
        raise ValueError(f"Check vendored dependencies: {sorted(vendored ^ expected)}")
    notice = Path("third_party/NOTICE.md").read_text(encoding="utf-8").splitlines()
    for p in external:
        if not p["source"] and f"| {p['name']} | {p['version']} | {p['license']} |" not in notice:
            raise ValueError(f"Update third_party/NOTICE.md for {p['name']}")
    return sorted(external, key=lambda p: (p["name"], p["version"]))


def license_files(root, package):
    files = {p for p in root.iterdir() if p.is_file() and re.match(
        r"^(licen[cs]e|copying|copyright|notice|unlicense)(?:[._-]|$)", p.name, re.I)}
    if package["license_file"]:
        files.add(root / package["license_file"])
    if package["name"] == "aws-lc-sys":
        files.update((root / "aws-lc").glob("LICENSE*"))
    return sorted(files)


def notices(target):
    lines = [f"F2P runtime dependencies ({target})", ""]
    texts = {}
    for package in dependencies(target):
        name, version = package["name"], package["version"]
        root = Path(package["manifest_path"]).parent
        license_id = package["license"] or package["license_file"]
        if not license_id:
            raise ValueError(f"No license declared for {name} {version}")
        label = f"{name} {version}"
        lines.append(f"{label} | {license_id}")
        if package["source"]:
            lines.append(f"Source: https://crates.io/crates/{name}/{version}")
        else:
            lines.append(f"Source: crates/f2p-p2p/vendor/{name} (patched)")
        files = license_files(root, package)
        for path in files:
            text = path.read_text(encoding="utf-8-sig").strip()
            if not text:
                raise ValueError(f"Empty license for {label}")
            texts.setdefault(text, []).append(f"{label}: {path.relative_to(root).as_posix()}")
        if not files:
            # Several crates publish notices in source headers only.
            if not set(re.split(r"\s+OR\s+|\s*/\s*", license_id)) & {"MIT", "Apache-2.0"}:
                raise ValueError(f"No license file for {label}: {license_id}")
            headers = set()
            for path in (root / "src").rglob("*.rs"):
                for line in path.read_text(encoding="utf-8").splitlines():
                    if re.match(r"^//[!/]?\s*Copyright\b", line, re.I):
                        headers.add(line.lstrip("/! ").strip())
            lines.extend(sorted(headers))
            if not headers and package["authors"]:
                lines.append("Authors: " + ", ".join(package["authors"]))
            lines.append("See the corresponding license in third_party/.")
        lines.append("")
    if "-musl" in target:
        lines.extend([
            "musl libc | MIT",
            "Source: https://musl.libc.org/",
            "See third_party/LICENSE-musl.",
            "",
        ])
    for text, sources in texts.items():
        lines.extend(["=" * 72, *sources, "", text, ""])
    return "\n".join(lines)


def package(target, version):
    windows = target == "x86_64-pc-windows-msvc"
    binary = Path("target", target, "release", "f2p.exe" if windows else "f2p")
    if not binary.is_file():
        raise FileNotFoundError(binary)
    if target in CROSS_TARGETS:
        # Cross builds cannot run on the packaging host.
        metadata = json.loads(subprocess.check_output([
            "cargo", "metadata", "--locked", "--no-deps", "--format-version", "1",
        ]))
        cli = next(p for p in metadata["packages"] if p["name"] == "f2p-cli")
        actual = "f2p " + cli["version"]
    else:
        actual = subprocess.check_output([str(binary), "-V"], text=True).strip()
    if not actual.startswith("f2p ") or version != "v" + actual[4:]:
        raise ValueError(f"Unexpected package version: {actual!r} for {version!r}")
    base = f"f2p_{version}_{TARGETS[target]}"
    output = Path("dist", base + (".zip" if windows else ".tar.gz"))
    output.parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        report = Path(tmp, "DEPENDENCIES.txt")
        report.write_text(notices(target), encoding="utf-8", newline="\n")
        paths = [Path(p) for p in ("LICENSE", "README.md", "README_zh-cn.md",
                                   "CONTRIBUTING.md", "SECURITY.md", "third_party/NOTICE.md")]
        paths.extend(sorted(Path("docs").rglob("*.md")))
        paths.extend(sorted(Path("third_party").glob("LICENSE*")))
        files = {p.as_posix(): p for p in paths}
        files[binary.name] = binary
        files["third_party/DEPENDENCIES.txt"] = report
        for name in ("LICENSE-MIT", "LICENSE-APACHE"):
            files[f"third_party/f2p-p2p/{name}"] = Path("crates/f2p-p2p", name)
        if windows:
            with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED) as archive:
                for name, path in files.items():
                    archive.write(path, f"{base}/{name}")
        else:
            with tarfile.open(output, "w:gz") as archive:
                for name, path in files.items():
                    info = archive.gettarinfo(str(path), f"{base}/{name}")
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mode = 0o755 if path == binary else 0o644
                    with path.open("rb") as stream:
                        archive.addfile(info, stream)
    print(f"{actual}: {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=TARGETS)
    parser.add_argument("version", help="version tag matching f2p-cli (e.g. v0.3.2)")
    args = parser.parse_args()
    package(args.target, args.version)
