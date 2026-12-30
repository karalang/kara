#!/usr/bin/env python3
"""Guard shard coverage and the CI-only compiler-profile override."""
import collections
import importlib.util
import os
import pathlib
import subprocess
import sys
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "test_shard", ROOT / "scripts" / "test-shard.py"
)
SHARD = importlib.util.module_from_spec(SPEC)
sys.dont_write_bytecode = True
SPEC.loader.exec_module(SHARD)


class TestShard(unittest.TestCase):
    def test_profile_default_and_explicit_levels(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(SHARD.cargo_command(), ["cargo"])
            for level in ("1", "2"):
                os.environ["KARA_CI_KARAC_OPT_LEVEL"] = level
                self.assertEqual(
                    SHARD.cargo_command(),
                    ["cargo", "--config", f"profile.dev.package.karac.opt-level={level}"],
                )
            os.environ["KARA_CI_KARAC_OPT_LEVEL"] = "3"
            with self.assertRaises(ValueError):
                SHARD.cargo_command()

    def test_all_calls_use_same_profile_and_preserve_test_flags(self):
        assignment = ([["fmt_round_trip", "example"]], [1], 0)
        finished = subprocess.CompletedProcess([], 0)
        for level in (None, "1", "2"):
            env = {} if level is None else {"KARA_CI_KARAC_OPT_LEVEL": level}
            with mock.patch.dict(os.environ, env, clear=True):
                prefix = ["cargo"] if level is None else [
                    "cargo", "--config", f"profile.dev.package.karac.opt-level={level}"
                ]
                with mock.patch.object(SHARD, "assign", return_value=assignment), \
                     mock.patch.object(sys, "argv", ["test-shard.py", "0", "1"]), \
                     mock.patch.object(SHARD.subprocess, "run", return_value=finished) as run:
                    self.assertEqual(SHARD.main(), 0)
                    self.assertEqual(os.environ["FMT_CORPUS_SHARD"], "0/1")
                    self.assertEqual(run.call_args_list, [
                        mock.call(prefix + ["test", "--workspace", "--lib", "--bins", "--no-fail-fast"]),
                        mock.call(prefix + ["test", "--workspace", "--doc", "--no-fail-fast"]),
                        mock.call(prefix + ["test", "--no-fail-fast", "--test", "example", "--test", "fmt_round_trip"]),
                    ])

    def test_shard_coverage_is_unchanged(self):
        old = pathlib.Path.cwd()
        try:
            os.chdir(ROOT)
            baseline, _, lib_shard = SHARD.assign(4)
            with mock.patch.dict(os.environ, {"KARA_CI_KARAC_OPT_LEVEL": "2"}):
                optimized, _, opt_lib_shard = SHARD.assign(4)
            self.assertEqual(baseline, optimized)
            self.assertEqual(lib_shard, opt_lib_shard)
            counts = collections.Counter(t for shard in optimized for t in shard)
            targets = {p.stem for p in pathlib.Path("tests").glob("*.rs")}
            self.assertEqual(set(counts), targets)
            for target in targets:
                self.assertEqual(counts[target], 4 if target in SHARD.REPLICATED else 1)
        finally:
            os.chdir(old)


if __name__ == "__main__":
    unittest.main()
