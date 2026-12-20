"""Stage native tool binaries and generate package manager files from release archives."""
import hashlib
from pathlib import Path
import re
import sys
import tarfile
import zipfile

TARGETS = {
    "osx-arm64": "macos-aarch64.tar.gz",
    "linux-x64": "linux-x86_64.tar.gz",
    "linux-arm64": "linux-aarch64.tar.gz",
    "win-x64": "windows-x86_64.zip",
}


def stage(root, version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Expected a stable release version")
    base = f"https://github.com/Pouchware/pockettsql/releases/download/v{version}"
    hashes = {}
    for rid, suffix in TARGETS.items():
        archive = root / "assets" / f"pockettsql-{suffix}"
        hashes[rid] = hashlib.sha256(archive.read_bytes()).hexdigest()
        dest = root / "native" / rid
        dest.mkdir(parents=True, exist_ok=True)
        if rid == "win-x64":
            with zipfile.ZipFile(archive) as src:
                name = "pockettsql-server.exe"
                (dest / name).write_bytes(src.read(name))
        else:
            with tarfile.open(archive) as src:
                name = "pockettsql-server"
                member = src.getmember("./" + name)
                if not member.isfile():
                    raise ValueError(name)
                (dest / name).write_bytes(src.extractfile(member).read())
                (dest / name).chmod(0o755)

    def source(rid, indent):
        return (f'url "{base}/pockettsql-{TARGETS[rid]}"\n'
                + " " * indent + f'sha256 "{hashes[rid]}"')

    (root / "pockettsql.rb").write_text(f'''class Pockettsql < Formula
  desc "Lightweight T-SQL server backed by SQLite"
  homepage "https://pockettsql.com/"
  version "{version}"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    depends_on arch: :arm64
    {source("osx-arm64", 4)}
  end

  on_linux do
    if Hardware::CPU.arm?
      {source("linux-arm64", 6)}
    else
      {source("linux-x64", 6)}
    end
  end

  def install
    bin.install "pockettsql-server", "pockettsql-migrate"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/pockettsql-server --version")
  end
end
''')
    folder = root / "manifests/p/Pouchware/PocketTSQL" / version
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "Pouchware.PocketTSQL.yaml").write_text(f'''PackageIdentifier: Pouchware.PocketTSQL
PackageVersion: {version}
PackageLocale: en-US
Publisher: Pouchware
PackageName: PocketTSQL
PackageUrl: https://pockettsql.com/
License: MIT OR Apache-2.0
ShortDescription: Lightweight T-SQL server backed by SQLite for local development and testing.
Installers:
  - Architecture: x64
    InstallerType: zip
    NestedInstallerType: portable
    NestedInstallerFiles:
      - RelativeFilePath: pockettsql-server.exe
        PortableCommandAlias: pockettsql-server
      - RelativeFilePath: pockettsql-migrate.exe
        PortableCommandAlias: pockettsql-migrate
    InstallerUrl: {base}/pockettsql-{TARGETS["win-x64"]}
    InstallerSha256: {hashes["win-x64"].upper()}
ManifestType: singleton
ManifestVersion: 1.9.0
''')


if __name__ == "__main__":
    stage(Path(sys.argv[1]), sys.argv[2])
