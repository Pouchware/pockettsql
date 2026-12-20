import hashlib
import io
from pathlib import Path
import tarfile
import tempfile
import unittest
import zipfile

from setup import TARGETS, install


class SetupTest(unittest.TestCase):
    def test_archives(self):
        for target, suffix in TARGETS.items():
            with self.subTest(target=target), tempfile.TemporaryDirectory() as folder:
                stream = io.BytesIO()
                windows = suffix.endswith(".zip")
                names = ["pockettsql-" + app + (".exe" if windows else "")
                         for app in ("server", "migrate")]
                if windows:
                    with zipfile.ZipFile(stream, "w") as archive:
                        for name in names:
                            archive.writestr(name, name)
                else:
                    with tarfile.open(fileobj=stream, mode="w:gz") as archive:
                        for name in names:
                            info = tarfile.TarInfo("./" + name)
                            info.size = len(name)
                            archive.addfile(info, io.BytesIO(name.encode()))
                data = stream.getvalue()
                filename = "pockettsql-" + suffix
                digest = hashlib.sha256(data).hexdigest()
                files = {"SHA256SUMS": f"{digest}  {filename}\n".encode(), filename: data + b"x"}
                with self.assertRaisesRegex(ValueError, "Checksum"):
                    install(target, files.__getitem__, Path(folder))
                self.assertFalse(list(Path(folder).iterdir()))
                files[filename] = data
                install(target, files.__getitem__, Path(folder))
                for name in names:
                    self.assertEqual((Path(folder) / name).read_text(), name)


if __name__ == "__main__":
    unittest.main()
