"""Test the paired runner without spawning either real compiler."""
import itertools
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import same_run


class PairedRunner(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.cwd = Path(self.temp.name)
        self.binaries = {v: self.cwd / v / "karac" for v in ("base", "head")}

    def test_cold_build_and_matching_archive(self):
        artifact = self.cwd / "synthetic"
        artifact.write_text("stale")
        owner = self
        def fake(cmd, cwd, env):
            self.assertEqual(cwd, owner.cwd)
            self.assertFalse(artifact.exists())
            self.assertEqual(cmd, [str(owner.binaries["head"]), "build", "synthetic.kara"])
            self.assertEqual(env["KARAC_RUNTIME"],
                             str(owner.binaries["head"].parent / "libkarac_runtime.a"))
            artifact.write_text("new")
            artifact.chmod(0o700)
            return b"Built: synthetic\n"
        with patch.object(same_run, "checked_run", side_effect=fake):
            elapsed, output = same_run.compile_one("head", "synthetic", self.binaries, self.cwd)
        self.assertGreater(elapsed, 0)
        self.assertEqual(output.read_text(), "new")

    def test_rejects_success_without_new_executable(self):
        artifact = self.cwd / "synthetic"
        artifact.write_text("stale")
        artifact.chmod(0o700)
        with patch.object(same_run, "checked_run", return_value=b"Built: synthetic\n"):
            with self.assertRaisesRegex(RuntimeError, "no native build artifact"):
                same_run.compile_one("base", "synthetic", self.binaries, self.cwd)

    def test_rejects_llvm_less_check_only_build(self):
        artifact = self.cwd / "synthetic"
        def fake(*args):
            artifact.write_text("not a compiler build")
            artifact.chmod(0o700)
            return b"All checks passed.\n"
        with patch.object(same_run, "checked_run", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "no native build artifact"):
                same_run.compile_one("base", "synthetic", self.binaries, self.cwd)

    def test_round_order_rotates_and_excludes_warmups(self):
        invocations = []
        def fake(variant, workload, binaries, cwd):
            invocations.append((workload, variant))
            return (1.0, None)
        with patch.object(same_run, "compile_one", side_effect=fake):
            result = same_run.measure(self.binaries, self.cwd, {"seed_kata": 6, "synthetic": 6})
        for workload, warmups in (("seed_kata", 3), ("synthetic", 1)):
            variants = [v for w, v in invocations if w == workload][3 * warmups:]
            self.assertEqual(set(zip(variants[::3], variants[1::3], variants[2::3])),
                             set(itertools.permutations(("base", "head", "rustc"))))
            rounds = result["workloads"][workload]
            self.assertEqual(len(rounds), 6)
            self.assertTrue(all(set(row) == {"base", "head", "rustc"} for row in rounds))

    def test_oracle_checks_both_compilers(self):
        with patch.object(same_run, "compile_one", return_value=(1.0, self.cwd / "exe")):
            with patch.object(same_run, "checked_run", side_effect=[b"ok", b"ok", b"bad"]):
                with self.assertRaisesRegex(RuntimeError, "synthetic twin divergence for head"):
                    same_run.oracle(self.binaries, self.cwd)
