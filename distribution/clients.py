"""Build local package candidates from staged release binaries without uploading."""
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys

HERE = Path(__file__).resolve().parent


def clients(root, version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError(version)
    out = root / "clients"
    out.mkdir()
    source = out / "source"
    app = source / "pockettsql"
    shutil.copytree(root / "native", app / "native")
    for file in HERE.parent.glob("LICENSE-*"):
        shutil.copy(file, source)
    shutil.copy(HERE / "launchers/pockettsql.py", app / "__init__.py")
    launcher = app / "pockettsql.cjs"
    shutil.copy(HERE / "launchers/pockettsql.cjs", launcher)
    launcher.chmod(0o755)
    description = "Run a local SQLite-backed T-SQL server for SQL Server driver tests"
    (source / "package.json").write_text(json.dumps({
        "name": "pockettsql", "version": version, "description": description,
        "homepage": "https://pockettsql.com", "license": "(MIT OR Apache-2.0)",
        "bin": {"pockettsql": "pockettsql/pockettsql.cjs"},
        "files": ["pockettsql/native", "pockettsql/pockettsql.cjs", "LICENSE-*"],
        "os": ["darwin", "linux", "win32"], "cpu": ["x64", "arm64"],
    }))
    (source / "pyproject.toml").write_text(f'''[build-system]
requires = ["setuptools>=77"]
build-backend = "setuptools.build_meta"
[project]
name = "pockettsql"
version = "{version}"
description = "{description}"
license = "MIT OR Apache-2.0"
requires-python = ">=3.9"
[project.scripts]
pockettsql = "pockettsql:main"
[tool.setuptools]
packages = ["pockettsql", "pockettsql.native"]
include-package-data = false
[tool.setuptools.package-data]
pockettsql = ["native/*/pockettsql-server*"]
''')
    subprocess.run(["npm", "pack", "--ignore-scripts", "--pack-destination", str(out)], cwd=source, check=True)
    subprocess.run([sys.executable, "-m", "pip", "wheel", "--no-deps", "-w", str(out), "."],
                   cwd=source, check=True)


def windows(root, version):
    asset = root / "assets/pockettsql-windows-x86_64.zip"
    digest = hashlib.sha256(asset.read_bytes()).hexdigest()
    url = f"https://github.com/Pouchware/pockettsql/releases/download/v{version}/{asset.name}"
    out = root / "clients"
    (out / "pockettsql.json").write_text(json.dumps({
        "version": version, "description": "SQLite-backed local T-SQL server",
        "homepage": "https://pockettsql.com/", "license": "MIT OR Apache-2.0",
        "architecture": {"64bit": {"url": url, "hash": digest}},
        "bin": ["pockettsql-server.exe", "pockettsql-migrate.exe"],
    }, indent=2))
    tools = out / "chocolatey/tools"
    tools.mkdir(parents=True)
    (tools.parent / "pockettsql.nuspec").write_text(f'''<package><metadata>
  <id>pockettsql</id><version>{version}</version><title>PocketTSQL</title>
  <authors>Pouchware</authors><projectUrl>https://pockettsql.com/</projectUrl>
  <licenseUrl>https://github.com/Pouchware/pockettsql/blob/v{version}/LICENSE-MIT</licenseUrl>
  <description>Run a SQLite-backed T-SQL server for SQL Server driver integration tests.</description>
  <tags>tsql sqlite database testing</tags>
</metadata><files><file src="tools\\**" target="tools"/></files></package>''')
    (tools / "chocolateyinstall.ps1").write_text(f"""$ErrorActionPreference = 'Stop'
if (![Environment]::Is64BitOperatingSystem) {{ throw 'Requires Windows x64' }}
Install-ChocolateyZipPackage -PackageName 'pockettsql' -Url '{url}' -UnzipLocation $PSScriptRoot -Checksum '{digest}' -ChecksumType 'sha256'
""")


if __name__ == "__main__":
    directory = Path(sys.argv[1]).resolve()
    clients(directory, sys.argv[2])
    windows(directory, sys.argv[2])
