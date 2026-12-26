"""What docker-compose.yml and the Dockerfile promise a user who runs them as shipped.

Shutdown, log rotation and settings of the two services, the health checks of
the two images, and the command a container runs when it is given none.
"""

import json
import subprocess
import unittest
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]


class TestOpsWiring:
    def test_compose_has_grace_period_and_log_rotation_on_both_services(self):
        compose = (REPO / "docker-compose.yml").read_text()
        defaults, services = compose.split("services:\n", 1)
        assert "x-hardening: &hardening" in defaults
        assert 'max-size: "10m"' in defaults
        assert 'max-file: "3"' in defaults
        assert "stop_grace_period: 90s" in defaults
        for service in ("telegram-backup", "telegram-viewer"):
            section = services.split(f"  {service}:\n", 1)[1].split("  telegram-viewer:\n", 1)[0]
            assert section.startswith("    <<: *hardening\n")
            assert "    stop_grace_period:" not in section and "    logging:" not in section

    def test_compose_loads_dotenv_into_both_containers(self):
        """The README path is `cp .env.example .env; docker compose up -d` —
        but compose uses .env only to interpolate ${VAR} references in the
        file. Without env_file, every documented variable missing from an
        environment: block is silently inert inside the container; worst is
        DISPLAY_CHAT_IDS, where a viewer shared assuming restriction
        restricts nothing."""
        compose = (REPO / "docker-compose.yml").read_text()
        backup, viewer = compose.split("  telegram-viewer:\n")
        # Backup: wholesale env_file — every documented variable reaches it.
        assert backup.count("env_file:") == 1
        assert backup.count("- path: .env") == 1
        assert backup.count("- path: telegram.env") == 1
        assert backup.count("required: false") == 2
        # Viewer: DELIBERATELY no env_file (capture credentials must not enter
        # the exposed container) — instead every documented viewer setting has
        # an explicit pass-through entry.
        viewer = "\n".join(line for line in viewer.splitlines() if not line.lstrip().startswith("#"))
        assert "env_file:" not in viewer
        assert "      <<: *viewer-defaults" in viewer.splitlines()
        shared = compose.split("x-viewer-defaults: &viewer-defaults", 1)[1].split("\n\n", 1)[0]
        viewer_keys = {line.strip().partition(":")[0] for line in (shared + "\n" + viewer).splitlines()}
        for var in (
            "DISPLAY_CHAT_IDS",
            "CORS_ORIGINS",
            "SECURE_COOKIES",
            "PUSH_NOTIFICATIONS",
            "VAPID_PRIVATE_KEY",
            "VAPID_PUBLIC_KEY",
            "VAPID_CONTACT",
            "AUTH_PROXY_HEADER",
            "AUTH_PROXY_ADMIN_USERS",
            "AUTH_PROXY_DEFAULT_ACCESS",
        ):
            assert var in viewer_keys, f"viewer allowlist missing {var}"

    def test_compose_points_realtime_pushes_at_the_viewer_service(self):
        """The in-container localhost:8080 default only fits bare metal; on
        the shipped split-container stack every push would be refused and
        real-time updates silently degrade to refresh-to-see."""
        compose = (REPO / "docker-compose.yml").read_text()
        backup, viewer = compose.split("  telegram-viewer:\n")
        assert "VIEWER_HOST: ${VIEWER_HOST:-telegram-viewer}" in backup
        assert "VIEWER_HOST: 0.0.0.0" in viewer
        assert "VIEWER_PORT: ${VIEWER_PORT:-8000}" in backup
        assert 'VIEWER_PORT: "8000"' in viewer


class TestImageWiring:
    def test_each_target_has_its_own_healthcheck(self):
        dockerfile = (REPO / "Dockerfile").read_text()

        def target(stage):
            section = dockerfile.split(f" AS {stage}\n", 1)[1].split("\nFROM ", 1)[0]
            assert section.count("HEALTHCHECK ") == 1, stage
            return section

        assert 'CMD ["archive-tg", "check-health"]' in target("backup")
        assert 'CMD ["/usr/local/bin/check-viewer"]' in target("viewer")
        assert 'CMD ["archive-tg", "viewer"]' in target("viewer")

    @pytest.mark.parametrize(
        ("port", "url", "expected"),
        [
            (None, None, "http://127.0.0.1:8000/api/health"),
            ("", None, "http://127.0.0.1:8000/api/health"),
            ("  ", None, "http://127.0.0.1:8000/api/health"),
            (" 9000 ", None, "http://127.0.0.1:9000/api/health"),
            ("  ", "http://viewer:1/health", "http://viewer:1/health"),
        ],
    )
    def test_native_viewer_check_reads_the_port_as_the_viewer_does(self, tmp_path, port, url, expected):
        script = (REPO / "Dockerfile").read_text().split("/usr/local/bin/check-viewer\n", 1)[1].split("\nEOF\n", 1)[0]
        for name, body in {"curl": 'for url; do :; done; echo "$url" >"$SEEN"', "jq": "cat >/dev/null"}.items():
            (tmp_path / name).write_text(f"#!/bin/sh\n{body}\n")
            (tmp_path / name).chmod(0o755)
        seen = tmp_path / "seen"
        env = {"PATH": f"{tmp_path}:/usr/bin:/bin", "SEEN": str(seen)}
        env |= {k: v for k, v in {"VIEWER_PORT": port, "HEALTHCHECK_URL": url}.items() if v is not None}
        subprocess.run(["sh", "-c", script], env=env, check=True)
        assert seen.read_text() == f"{expected}\n"


class TestDockerDefaultCommand(unittest.TestCase):
    """A container started with no command of its own must archive, not print help.

    Unraid's Community Applications template passes no command, so the old
    default (`python -m telegram_archive`, which prints the CLI help) started a
    container that exited at once with nothing that looked like an error.
    """

    def _default_cmd(self):
        contents = (REPO / "Dockerfile").read_text(encoding="utf-8")
        target, _, remaining = contents.split(" AS backup\n", 1)[1].partition("\nFROM ")
        self.assertFalse(remaining, "backup must be the default build target")
        self.assertIn('ENTRYPOINT ["/usr/local/bin/start-archive"]', target)
        cmd_lines = [line for line in target.splitlines() if line.startswith("CMD ")]
        # HEALTHCHECK's own CMD is indented, so only the image default matches.
        self.assertEqual(len(cmd_lines), 1, "Dockerfile must declare exactly one default CMD")
        return json.loads(cmd_lines[0].removeprefix("CMD "))

    def test_default_command_runs_the_scheduler(self):
        self.assertEqual(self._default_cmd(), ["archive-tg", "schedule"])
