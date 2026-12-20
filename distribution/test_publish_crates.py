import hashlib
from pathlib import Path
import tempfile
import unittest
from publish_crates import remaining


class PublicationTest(unittest.TestCase):
    def test_resume(self):
        with tempfile.TemporaryDirectory() as folder:
            a, b = [Path(folder) / f"pockettsql-{n}-0.1.0.crate" for n in ("types", "parser")]
            a.write_bytes(b"published")
            row = dict(cksum=hashlib.sha256(a.read_bytes()).hexdigest(), yanked=False)

            def lookup(name, version):
                self.assertEqual(version, "0.1.0")
                return row if name.endswith("-types") else None

            self.assertEqual(remaining([a, b], lookup), (["pockettsql-parser"], ["--exclude", "pockettsql-types"]))
            self.assertEqual(remaining([a], lookup)[0], [])
            row["yanked"] = True
            with self.assertRaises(SystemExit):
                remaining([a], lookup)
            row["yanked"] = False
            a.write_bytes(b"different")
            with self.assertRaises(SystemExit):
                remaining([a], lookup)


if __name__ == "__main__":
    unittest.main()
