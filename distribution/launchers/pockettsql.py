"""Start the matching PocketTSQL native server."""
import os
from pathlib import Path
import platform
import sys


def main():
    system = {"Darwin": "osx", "Windows": "win", "Linux": "linux"}.get(platform.system())
    cpu = {"amd64": "x64", "x86_64": "x64", "arm64": "arm64", "aarch64": "arm64"}.get(platform.machine().lower())
    name = "pockettsql-server.exe" if system == "win" else "pockettsql-server"
    binary = Path(__file__).parent / "native" / f"{system}-{cpu}" / name
    if not binary.is_file():
        sys.exit(f"Unsupported PocketTSQL platform: {platform.platform()}")
    os.execv(binary, [str(binary), *sys.argv[1:]])
