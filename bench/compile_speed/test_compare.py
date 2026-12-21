"""Exercise the benchmark gate CLI without building either compiler."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

COMPARE = Path(__file__).with_name("compare.py")


def timings(synthetic=1.0, seed_kata=1.0):
    return [
        {"command": f"{compiler}:{workload}", "mean": mean}
        for workload, ratio in (("synthetic", synthetic), ("seed_kata", seed_kata))
        for compiler, mean in (("karac", ratio), ("rustc", 1.0))
    ]


class CompileSpeedGate(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.latest = Path(temp.name) / "latest.json"
        self.baseline = Path(temp.name) / "baseline.json"
        self.report = Path(temp.name) / "gate.md"
        self.write(self.baseline, timings())
        self.original = self.baseline.read_bytes()

    def write(self, path, results):
        path.write_text(json.dumps({"results": results}))

    def compare(self, *args):
        return subprocess.run(
            [sys.executable, str(COMPARE), "--latest", str(self.latest), *args],
            capture_output=True, text=True, check=False,
        )

    def gate(self):
        return self.compare("--baseline", str(self.baseline), "--markdown", str(self.report))

    def refresh(self, *args):
        return self.compare(
            "--write-baseline", str(self.baseline), "--refresh-on", "synthetic",
            "--drift-out", str(self.report), *args,
        )

    def test_rejects_empty_or_incomplete_measurements(self):
        for rows, message in (
            ([], "no benchmark measurements"),
            (timings()[2:], "missing workloads: synthetic"),
            (timings()[1:], "missing measurements: karac:synthetic"),
        ):
            with self.subTest(message=message):
                self.write(self.latest, rows)
                out = self.gate()
                self.assertEqual(out.returncode, 1, out)
                self.assertIn(message, self.report.read_text())
                self.assertEqual(self.refresh().returncode, 1)
                self.assertEqual(self.baseline.read_bytes(), self.original)

    def test_rejects_invalid_means_and_duplicate_measurements(self):
        for mean in (0, -1, float("inf"), float("nan"), True, "1"):
            with self.subTest(mean=mean):
                rows = timings()
                rows[0]["mean"] = mean
                self.write(self.latest, rows)
                out = self.compare("--ratios-only")
                self.assertEqual(out.returncode, 1, out)
                self.assertIn("positive, finite mean", out.stderr)
        self.write(self.latest, timings() + timings()[:1])
        self.assertIn("duplicate result for karac:synthetic", self.gate().stderr)

    def test_empty_baseline_is_only_valid_for_initialization(self):
        self.write(self.baseline, [])
        self.write(self.latest, timings())
        self.assertEqual(self.gate().returncode, 1)
        self.assertEqual(self.refresh().returncode, 0)
        self.assertEqual(self.baseline.read_bytes(), self.latest.read_bytes())
        self.assertEqual(self.gate().returncode, 0)

    def test_rejects_incomplete_committed_baseline(self):
        self.write(self.baseline, timings()[2:])
        self.write(self.latest, timings())
        out = self.gate()
        self.assertEqual(out.returncode, 1, out)
        self.assertIn("baseline.json: missing workloads: synthetic", out.stderr)

    def test_existing_additional_workload_cannot_disappear(self):
        self.write(
            self.baseline,
            timings() + [
                {"command": f"{compiler}:backend", "mean": 1}
                for compiler in ("karac", "rustc")
            ],
        )
        self.write(self.latest, timings())
        self.assertIn("missing workloads: backend", self.gate().stderr)
        self.assertIn("missing workloads: backend", self.refresh().stderr)

    def test_two_slowdowns_do_not_ratchet_the_baseline(self):
        self.write(self.latest, timings(synthetic=1.20))
        self.assertEqual(self.gate().returncode, 0)
        self.assertEqual(self.refresh().returncode, 0)
        self.assertIn("review required", self.report.read_text())
        self.assertEqual(self.baseline.read_bytes(), self.original)

        self.write(self.latest, timings(synthetic=1.44))
        out = self.gate()
        self.assertEqual(out.returncode, 1, out)
        self.assertIn("+44.0%", self.report.read_text())

    def test_non_trigger_regression_blocks_whole_refresh(self):
        self.write(self.latest, timings(synthetic=0.80, seed_kata=1.01))
        self.assertEqual(self.refresh().returncode, 0)
        self.assertIn("review required for higher ratios: seed_kata", self.report.read_text())
        self.assertEqual(self.baseline.read_bytes(), self.original)

    def test_improvements_refresh_and_explicit_override_allows_reset(self):
        self.write(self.latest, timings(synthetic=0.80))
        self.assertEqual(self.refresh().returncode, 0)
        self.assertEqual(self.baseline.read_bytes(), self.latest.read_bytes())
        self.write(self.latest, timings(synthetic=1.20))
        self.assertEqual(self.refresh("--allow-regression").returncode, 0)
        self.assertEqual(self.baseline.read_bytes(), self.latest.read_bytes())
        self.assertIn("explicit override", self.report.read_text())

    def test_exact_threshold_still_passes(self):
        self.write(self.latest, timings(synthetic=1.30))
        self.assertEqual(self.gate().returncode, 0)
