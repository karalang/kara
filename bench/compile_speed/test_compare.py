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
        self.paired = Path(temp.name) / "paired.json"
        self.write(self.baseline, timings())
        self.original = self.baseline.read_bytes()

    def write(self, path, results):
        path.write_text(json.dumps({"results": results}))

    def compare(self, *args):
        return subprocess.run(
            [sys.executable, str(COMPARE), "--latest", str(self.latest), *args],
            capture_output=True, text=True, check=False,
        )

    def gate(self, *args):
        return self.compare("--baseline", str(self.baseline), "--markdown", str(self.report), *args)

    def write_paired(self, synthetic=(1, 1), seed=(1, 1)):
        self.paired.write_text(json.dumps({"workloads": {
            w: [{"base": b, "head": h, "rustc": 1.0}] * n
            for w, n, (b, h) in (("synthetic", 10, synthetic), ("seed_kata", 30, seed))
        }}))

    def paired_gate(self):
        return self.gate("--fallback-status", "--paired", str(self.paired))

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

    def test_fallback_status_only_valid_static_failure(self):
        self.write(self.latest, timings())
        self.assertEqual(self.gate("--fallback-status").returncode, 0)
        self.write(self.latest, timings(seed_kata=1.31))
        self.assertEqual(self.gate("--fallback-status").returncode, 3)
        self.write(self.latest, timings()[1:])
        self.assertEqual(self.gate("--fallback-status").returncode, 2)

    def test_paired_gate_accepts_noisy_base_not_pr_regression(self):
        self.write(self.latest, timings(seed_kata=1.6))
        self.write_paired(seed=(1.55, 1.60))
        out = self.paired_gate()
        self.assertEqual(out.returncode, 0, out)
        report = self.report.read_text()
        self.assertIn("Compile-speed gate (30%", report)
        self.assertIn("Same-run fallback", report)
        self.assertIn("Same-run decision: PASS", report)
        self.assertEqual(self.baseline.read_bytes(), self.original)

    def test_paired_gate_refuses_static_failure_with_healthy_base(self):
        self.write(self.latest, timings(seed_kata=1.6))
        for proposed in (1.2, 1.4):
            with self.subTest(proposed=proposed):
                self.write_paired(seed=(1.1, proposed))
                self.assertEqual(self.paired_gate().returncode, 1)
                self.assertIn("base passes static", self.report.read_text())

    def test_paired_gate_refuses_real_same_host_regression(self):
        self.write(self.latest, timings(seed_kata=2.0))
        self.write_paired(seed=(1.5, 2.0))
        self.assertEqual(self.paired_gate().returncode, 1)
        self.assertIn("PR regression", self.report.read_text())

    def test_paired_gate_checks_other_workloads_too(self):
        self.write(self.latest, timings(seed_kata=1.6))
        self.write_paired(seed=(1.5, 1.6), synthetic=(0.75, 1.0))
        self.assertEqual(self.paired_gate().returncode, 1)
        self.assertIn("PR regression", self.report.read_text())
        self.write_paired(seed=(1.5, 1.6), synthetic=(1.2, 1.4))
        self.assertEqual(self.paired_gate().returncode, 1)
        self.assertIn("base passes static", self.report.read_text())

    def test_paired_gate_refuses_missing_or_invalid_measurements(self):
        self.write(self.latest, timings(seed_kata=1.6))
        for damage in ("missing", "short", "incomplete", "bad", "duplicate_workload"):
            self.write_paired(seed=(1.5, 1.6))
            data = json.loads(self.paired.read_text())
            rows = data["workloads"]
            if damage == "missing":
                del rows["synthetic"]
            elif damage == "short":
                rows["seed_kata"].pop()
            elif damage == "incomplete":
                del rows["seed_kata"][0]["rustc"]
            elif damage == "bad":
                rows["seed_kata"][0]["base"] = float("nan")
            else:
                rows["other"] = rows["synthetic"]
            self.paired.write_text(json.dumps(data))
            with self.subTest(damage=damage):
                self.assertEqual(self.paired_gate().returncode, 2)
                self.assertIn("Invalid benchmark data", self.report.read_text())

    def test_paired_gate_refuses_invalid_original_static_data(self):
        self.write(self.latest, timings()[1:])
        self.write_paired(seed=(1.5, 1.6))
        self.assertEqual(self.paired_gate().returncode, 2)

    def test_paired_gate_refuses_unnecessary_second_leg(self):
        self.write(self.latest, timings())
        self.write_paired()
        self.assertEqual(self.paired_gate().returncode, 2)
        self.assertIn("without a static failure", self.report.read_text())

    def test_paired_gate_exact_threshold_passes(self):
        self.write(self.latest, timings(seed_kata=2.0))
        self.write_paired(seed=(1.5, 1.5 * 1.30))
        self.assertEqual(self.paired_gate().returncode, 0)
