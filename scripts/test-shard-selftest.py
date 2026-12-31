#!/usr/bin/env python3
"""Guard shard coverage, platform weights, and the CI-only profile override."""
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

    def test_windows_balance_preserves_coverage(self):
        old = pathlib.Path.cwd()
        try:
            os.chdir(ROOT)
            targets = {p.stem for p in pathlib.Path("tests").glob("*.rs")}
            for n in (1, 2, 4, 8):
                for windows in (False, True):
                    shards, _, lib_shard = SHARD.assign(n, windows=windows)
                    self.assertEqual(SHARD.assign(n, windows=windows)[0], shards)
                    self.assertIn(lib_shard, range(n))
                    counts = collections.Counter(t for shard in shards for t in shard)
                    self.assertEqual(set(counts), targets)
                    for t in targets:
                        self.assertEqual(counts[t], n if t in SHARD.REPLICATED else 1)
            with mock.patch.object(sys, "platform", "win32"):
                self.assertEqual(SHARD.assign(4), SHARD.assign(4, windows=True))
            for platform in ("linux", "darwin", "unknown"):
                with mock.patch.object(sys, "platform", platform):
                    self.assertEqual(SHARD.assign(4), SHARD.assign(4, windows=False))
        finally:
            os.chdir(old)

    def test_non_windows_assignment_retains_legacy_ties(self):
        # Pin a small fixture to the previous non-Windows algorithm, including
        # equal-weight ordering and the once-only lib/doc bundle.
        targets = [
            pathlib.Path("tests") / f"{name}.rs"
            for name in (
                "fmt_round_trip", "docs_conformance", "core_strict_check",
                "foo", "bar", "cli",
            )
        ]
        baseline = (
            [
                ["fmt_round_trip"],
                ["fmt_round_trip", "docs_conformance"],
                ["fmt_round_trip", "bar", "core_strict_check"],
                ["fmt_round_trip", "cli", "foo"],
            ],
            [1933.5, 1374.5, 1276.5, 1276.5],
            0,
        )
        with mock.patch.object(pathlib.Path, "glob", return_value=targets):
            for platform in ("linux", "darwin", "unknown"):
                with mock.patch.object(sys, "platform", platform):
                    self.assertEqual(SHARD.assign(4), baseline)

    def test_platform_dispatch_preserves_cargo_commands(self):
        targets = [
            pathlib.Path("tests") / f"{name}.rs"
            for name in ("fmt_round_trip", "docs_conformance", "core_strict_check", "foo", "bar", "cli")
        ]
        completed = subprocess.CompletedProcess([], 0)
        # Exercise the actual platform-based assignment in main, not a mocked
        # assign return; preserve formatter partition, lib/doc once and the
        # same Cargo flags/profile on every call. No Cargo is launched.
        for platform, level in (("win32", "1"), ("linux", "2"), ("darwin", "1")):
            with mock.patch.object(pathlib.Path, "glob", return_value=targets), \
                 mock.patch.object(sys, "platform", platform), \
                 mock.patch.dict(os.environ, {"KARA_CI_KARAC_OPT_LEVEL": level}, clear=True), \
                 mock.patch.object(SHARD.subprocess, "run", return_value=completed) as run:
                shards, _, lib_shard = SHARD.assign(4)
                prefix = ["cargo", "--config", f"profile.dev.package.karac.opt-level={level}"]
                for i in range(4):
                    run.reset_mock()
                    with mock.patch.object(sys, "argv", ["test-shard.py", str(i), "4"]):
                        self.assertEqual(SHARD.main(), 0)
                    self.assertEqual(os.environ["FMT_CORPUS_SHARD"], f"{i}/4")
                    expected = []
                    if i == lib_shard:
                        expected.extend([
                            mock.call(prefix + ["test", "--workspace", "--lib", "--bins", "--no-fail-fast"]),
                            mock.call(prefix + ["test", "--workspace", "--doc", "--no-fail-fast"]),
                        ])
                    args = prefix + ["test", "--no-fail-fast"]
                    for target in sorted(shards[i]):
                        args.extend(["--test", target])
                    expected.append(mock.call(args))
                    self.assertEqual(run.call_args_list, expected)

    def test_invalid_shard_coordinates_fail_before_cargo(self):
        for platform in ("win32", "linux", "unknown"):
            with mock.patch.object(sys, "platform", platform), \
                 mock.patch.object(SHARD.subprocess, "run") as run:
                for count in (0, -1):
                    with self.assertRaises(ValueError):
                        SHARD.assign(count)
                for index, count in ((-1, 4), (4, 4), (0, 0)):
                    with mock.patch.object(sys, "argv", ["test-shard.py", str(index), str(count)]):
                        with self.assertRaises(ValueError):
                            SHARD.main()
                run.assert_not_called()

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
