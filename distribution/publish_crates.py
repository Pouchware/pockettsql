"""Resume a workspace publication only when registry archives match the local build."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys
from urllib.error import HTTPError
from urllib.request import Request, urlopen


def published(name, version):
    url = f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}"
    try:
        with urlopen(Request(url, headers={"User-Agent": "Pouchware/pockettsql release"}), timeout=30) as response:
            records = [json.loads(line) for line in response]
    except HTTPError as error:
        if error.code == 404:
            return None
        raise
    return next((row for row in records if row["vers"] == version), None)


def remaining(archives, lookup):
    pending, skipped = [], []
    for archive in archives:
        name, version = archive.stem.rsplit("-", 1)
        row = lookup(name, version)
        if row is None:
            pending.append(name)
        elif row["yanked"] or row["cksum"] != hashlib.sha256(archive.read_bytes()).hexdigest():
            raise SystemExit(f"Refusing to skip yanked or different archive: {archive.name}")
        else:
            skipped.extend(["--exclude", name])
    return pending, skipped


if __name__ == "__main__":
    if sys.argv[1:] not in ([], ["--publish"]):
        raise SystemExit("Expected no flags or --publish")
    subprocess.run(["cargo", "package", "--workspace", "--locked", "--no-verify"], check=True)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version=1", "--no-deps"]))
    folder = Path(metadata["target_directory"]) / "package"
    files = [folder / f"{p['name']}-{p['version']}.crate" for p in metadata["packages"]]
    if not files or not all(f.is_file() for f in files):
        raise SystemExit("Missing workspace archive")
    pending, skipped = remaining(files, published)
    print("Pending packages", pending, flush=True)
    if pending and sys.argv[1:] == ["--publish"]:
        subprocess.run(["cargo", "publish", "--workspace", "--locked", "--no-verify", *skipped], check=True)
