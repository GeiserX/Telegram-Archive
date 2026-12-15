"""Exercise the release workflow offline with fake PyPI uploads and pip downloads."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml

WORKFLOW = Path(__file__).resolve().parents[2] / ".github/workflows/release.yml"


class PublishOrder(unittest.TestCase):
    def dry_run(self, *, upload_ok=True, visible=True):
        jobs = yaml.safe_load(WORKFLOW.read_text())["jobs"]
        # GitHub runs the dependent job only on success. Do not assume that
        # ordering just because the jobs appear in this order in the YAML.
        self.assertIn("pypi", jobs["pypi-bridge"]["needs"])
        self.assertEqual(jobs["pypi-bridge"]["if"], "${{ github.ref_name == 'v10.0.0' }}")
        events = []
        with tempfile.TemporaryDirectory() as tmp:
            # Run the actual visibility step, including retries, without network or delays.
            env = dict(os.environ, RUNNER_TEMP=tmp, GITHUB_REF_NAME="v10.0.0")
            fake = """
python() { echo "$*"; return "$VISIBLE_STATUS"; }
sleep() { :; }
"""
            env["VISIBLE_STATUS"] = "0" if visible else "1"
            for name in ("pypi", "pypi-bridge"):
                job = jobs[name]
                self.assertFalse(job.get("continue-on-error"))
                for step in job["steps"]:
                    if step.get("uses", "").startswith("pypa/gh-action-pypi-publish@"):
                        self.assertFalse(step.get("continue-on-error"))
                        self.assertNotIn("if", step)
                        events.append(step["with"]["packages-dir"])
                        if not upload_ok:
                            return events
                    elif step.get("id") == "verify-native":
                        self.assertFalse(step.get("continue-on-error"))
                        self.assertNotIn("if", step)
                        run = subprocess.run(
                            ["bash", "-eo", "pipefail", "-c", fake + step["run"]],
                            env=env,
                            capture_output=True,
                            text=True,
                            timeout=10,
                        )
                        probes = run.stdout.splitlines()
                        self.assertTrue(probes, run.stderr)
                        for probe in probes:
                            self.assertTrue(probe.startswith("-m pip download "))
                            self.assertIn("archive-tg==10.0.0", probe.split())
                        events.append("probe")
                        if run.returncode:
                            return events
        return events

    def test_native_is_visible_before_shim(self):
        self.assertEqual(self.dry_run(), ["dist", "probe", "bridge"])

    def test_failed_native_upload_stops_release(self):
        self.assertEqual(self.dry_run(upload_ok=False), ["dist"])

    def test_invisible_native_stops_release(self):
        self.assertEqual(self.dry_run(visible=False), ["dist", "probe"])


if __name__ == "__main__":
    unittest.main()
