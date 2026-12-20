"""Install only the two executables from the action's matching release."""
import hashlib
import io
import os
from pathlib import Path
import re
import tarfile
import tempfile
from urllib.request import urlopen
import zipfile

TARGETS = {
    ("Linux", "X64"): "linux-x86_64.tar.gz",
    ("Linux", "ARM64"): "linux-aarch64.tar.gz",
    ("macOS", "ARM64"): "macos-aarch64.tar.gz",
    ("Windows", "X64"): "windows-x86_64.zip",
}


def install(target, fetch, folder):
    archive = "pockettsql-" + TARGETS[target]
    sums = fetch("SHA256SUMS").decode().splitlines()
    digest = next(line.split()[0] for line in sums if line.split()[1:] == [archive])
    data = fetch(archive)
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"Checksum mismatch for {archive}")
    windows = target[0] == "Windows"
    stream = io.BytesIO(data)
    with (zipfile.ZipFile(stream) if windows else tarfile.open(fileobj=stream)) as src:
        for name in ("pockettsql-server", "pockettsql-migrate"):
            if windows:
                name += ".exe"
                binary = src.read(name)
            else:
                member = src.getmember("./" + name)
                if not member.isfile():
                    raise ValueError(name)
                binary = src.extractfile(member).read()
            path = folder / name
            path.write_bytes(binary)
            path.chmod(0o755)


if __name__ == "__main__":
    manifest = Path(__file__).resolve().parents[1] / "Cargo.toml"
    version = re.search(r'^version = "(\d+\.\d+\.\d+)"$', manifest.read_text(), re.M)[1]
    base = f"https://github.com/Pouchware/pockettsql/releases/download/v{version}"

    def download(name):
        with urlopen(f"{base}/{name}", timeout=90) as response:
            return response.read()

    target = (os.environ["RUNNER_OS"], os.environ["RUNNER_ARCH"])
    if target not in TARGETS:
        raise SystemExit(f"Unsupported PocketTSQL runner: {target}")
    folder = Path(tempfile.mkdtemp(dir=os.environ["RUNNER_TEMP"]))
    install(target, download, folder)
    with open(os.environ["GITHUB_PATH"], "a", encoding="utf-8") as output:
        print(folder, file=output)
