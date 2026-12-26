from pathlib import Path
import subprocess
import tempfile
import unittest

MIRROR = Path(__file__).resolve().parent.parent / "apps/rust/runtime/mirror.sh"


def run(directory, files):
    subprocess.run(["sh", "-c", '. "$1"; shift; mirror "$@"', "sh", str(MIRROR), str(directory), *map(str, files)], check=True)


class MirrorTests(unittest.TestCase):
    def test_files_the_tree_lacks_are_removed(self):
        with tempfile.TemporaryDirectory() as work:
            work = Path(work)
            tree, crate = work / "tree", work / "crate"
            tree.mkdir()
            crate.mkdir()
            for name in ("main.rs", "pig.rs"):
                (tree / name).write_text(name)
                (crate / name).write_text("old")
            (crate / "lan.rs").write_text("another tree's file")
            run(crate, [tree / "main.rs", tree / "pig.rs"])
            self.assertEqual(sorted(path.name for path in crate.iterdir()), ["main.rs", "pig.rs"])

    def test_an_empty_glob_clears_the_directory_and_a_missing_one_is_fine(self):
        with tempfile.TemporaryDirectory() as work:
            crate = Path(work) / "crate"
            crate.mkdir()
            (crate / "stale.json").write_text("{}")
            run(crate, [Path(work) / "tests/*.json"])
            self.assertEqual(list(crate.iterdir()), [])
            run(Path(work) / "absent", [])


if __name__ == "__main__":
    unittest.main()
