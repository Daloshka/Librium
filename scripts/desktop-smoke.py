import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def ports():
    sockets = []
    try:
        for _ in range(2):
            listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            listener.bind(("127.0.0.1", 0))
            sockets.append(listener)
        return [str(listener.getsockname()[1]) for listener in sockets]
    finally:
        for listener in sockets:
            listener.close()


def main():
    parser = argparse.ArgumentParser(description="Check the packaged desktop UI and its Rust bridge")
    parser.add_argument("--binary", type=Path)
    args = parser.parse_args()
    binary = args.binary or ROOT / "target/release" / ("librium.exe" if sys.platform == "win32" else "librium")
    with tempfile.TemporaryDirectory(prefix="librium-desktop-smoke-", ignore_cleanup_errors=True) as directory:
        ui, proxy = ports()
        env = {
            **os.environ,
            "LIBRIUM_DATA_DIR": directory,
            "LIBRIUM_UI_PORT": ui,
            "LIBRIUM_PROXY_PORT": proxy,
            "LIBRIUM_LANG": "en",
        }
        env.pop("LIBRIUM_RESTORE", None)
        subprocess.run([binary.resolve(), "--desktop-smoke"], env=env, timeout=60, check=True)
        if not (Path(directory) / "history.sqlite3").is_file():
            raise SystemExit("The native desktop did not create its history database")
        settings = json.loads((Path(directory) / "renderer.json").read_text(encoding="utf-8"))
        if settings.get("librium-recent-searches") != '["native smoke"]':
            raise SystemExit("The desktop did not persist its interface settings")
        if settings.get("librium-lang") != "en":
            raise SystemExit("The desktop did not persist its language after switching twice")
    print("Desktop smoke passed")


if __name__ == "__main__":
    main()
