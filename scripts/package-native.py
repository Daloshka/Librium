import argparse
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SIZE_LIMIT = 40_000_000


def run(*arguments):
    subprocess.run(arguments, check=True)


def check_size(file):
    size = file.stat().st_size
    if size >= SIZE_LIMIT:
        raise ValueError(f"{file.name} is {size:,} bytes and must be smaller than {SIZE_LIMIT:,}")
    print(f"{file.name}: {size:,} bytes", flush=True)


def notarize(file):
    run(
        "xcrun", "notarytool", "submit", file, "--wait",
        "--apple-id", os.environ["APPLE_ID"],
        "--password", os.environ["APPLE_APP_SPECIFIC_PASSWORD"],
        "--team-id", os.environ["APPLE_TEAM_ID"],
    )


def staple(file):
    run("xcrun", "stapler", "staple", file)
    run("xcrun", "stapler", "validate", file)


def windows_imports(binary):
    data = binary.read_bytes()
    pe, = struct.unpack_from("<I", data, 0x3c)
    if data[pe:pe + 4] != b"PE\0\0":
        raise ValueError(f"{binary.name} is not a PE executable")
    machine, count = struct.unpack_from("<HH", data, pe + 4)
    optional_size, = struct.unpack_from("<H", data, pe + 20)
    optional = pe + 24
    magic, = struct.unpack_from("<H", data, optional)
    if machine != 0x8664 or magic != 0x20b:
        raise ValueError(f"{binary.name} must be a Windows x64 executable")
    imports, = struct.unpack_from("<I", data, optional + 120)
    if not imports:
        return []
    sections = [
        struct.unpack_from("<III", data, optional + optional_size + i * 40 + 12)
        for i in range(count)
    ]

    def offset(rva):
        for address, size, raw in sections:
            if address <= rva < address + size:
                return raw + rva - address
        raise ValueError("Invalid address in the Windows import table")

    table = offset(imports)
    names = []
    while True:
        entry = struct.unpack_from("<IIIII", data, table)
        if not any(entry):
            return names
        name = offset(entry[3])
        names.append(data[name:data.index(b"\0", name)].decode("ascii").lower())
        table += 20


def package_macos(binary, version, output, identity, architecture, notarized):
    expected = "arm64" if architecture == "arm64" else "x86_64"
    actual = subprocess.check_output(["lipo", "-archs", binary], text=True).strip()
    if actual != expected:
        raise ValueError(f"{binary.name} has architecture {actual}, expected {expected}")
    with tempfile.TemporaryDirectory(prefix="librium-package-") as directory:
        staging = Path(directory)
        app = staging / "Librium.app"
        executable = app / "Contents" / "MacOS" / "Librium"
        resources = app / "Contents" / "Resources"
        executable.parent.mkdir(parents=True)
        resources.mkdir()
        shutil.copy2(binary, executable)
        shutil.copy2(ROOT / "assets/icon.icns", resources / "Librium.icns")
        with (app / "Contents/Info.plist").open("wb") as file:
            plistlib.dump({
                "CFBundleDevelopmentRegion": "en",
                "CFBundleExecutable": "Librium",
                "CFBundleIconFile": "Librium.icns",
                "CFBundleIdentifier": "local.librium.desktop",
                "CFBundleInfoDictionaryVersion": "6.0",
                "CFBundleName": "Librium",
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": version,
                "CFBundleVersion": version,
                "NSHighResolutionCapable": True,
                "NSLocalNetworkUsageDescription": "Librium connects to devices on your local network to capture their traffic.",
            }, file)
        signing = ["codesign", "--force", "--sign", identity]
        if identity != "-":
            signing += ["--options", "runtime", "--timestamp"]
        run(*signing, app)
        run("codesign", "--verify", "--deep", "--strict", app)
        check_size(executable)
        zip_file = output / f"Librium-{version}-{architecture}.zip"
        dmg_file = output / f"Librium-{version}-{architecture}.dmg"
        if notarized:
            with tempfile.TemporaryDirectory(prefix="librium-notary-") as directory:
                submission = Path(directory) / "Librium.zip"
                run("ditto", "-c", "-k", "--keepParent", app, submission)
                notarize(submission)
            staple(app)
        zip_file.unlink(missing_ok=True)
        run("ditto", "-c", "-k", "--keepParent", app, zip_file)
        (staging / "Applications").symlink_to("/Applications")
        run("hdiutil", "create", "-ov", "-format", "UDZO", "-volname", "Librium", "-srcfolder", staging, dmg_file)
        if identity != "-":
            run("codesign", "--force", "--timestamp", "--sign", identity, dmg_file)
        if notarized:
            notarize(dmg_file)
            staple(dmg_file)
        for file in (zip_file, dmg_file):
            check_size(file)


def main():
    parser = argparse.ArgumentParser(description="Package the Rust desktop release and check its size")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--identity", default="-")
    parser.add_argument("--notarize", action="store_true")
    parser.add_argument("--arch", default="arm64", choices=("arm64", "x64"))
    args = parser.parse_args()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    windows = sys.platform == "win32" or (args.binary is not None and args.binary.suffix == ".exe")
    binary = args.binary or ROOT / "target/release" / ("librium.exe" if windows else "librium")
    check_size(binary)
    output = args.output or ROOT / "dist" / f"v{version}"
    output.mkdir(parents=True, exist_ok=True)
    if windows:
        if "webview2loader.dll" in windows_imports(binary):
            raise ValueError("The Windows release requires the statically linked MSVC WebView2 loader")
        executable = output / f"Librium.{version}.exe"
        shutil.copy2(binary, executable)
        check_size(executable)
    elif sys.platform == "darwin":
        if args.notarize and args.identity == "-":
            parser.error("Notarization requires a Developer ID signing identity")
        package_macos(binary, version, output, args.identity, args.arch, args.notarize)
    else:
        parser.error("Packaging macOS requires macOS")


if __name__ == "__main__":
    main()
