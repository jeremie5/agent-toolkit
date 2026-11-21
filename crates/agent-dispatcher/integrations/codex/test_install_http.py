"""Source-level tests for shared MCP service configuration helpers."""

from pathlib import Path
import tempfile
import unittest

from install_http import service_text
from register import register


class InstallHttpTests(unittest.TestCase):
    def test_service_text_quotes_execstart_args_and_keeps_service_limits(self) -> None:
        text = service_text(
            Path('/opt/python with "quote" $PY_HOME %PY_SPEC'),
            Path("/opt/adapter with spaces/serve_http.py"),
            Path("/opt/dispatcher with spaces/bin"),
            Path("/opt/token file"),
            18764,
            {
                "XDG_RUNTIME_DIR": "/run/user/1000/runtime dir",
                "DBUS_SESSION_BUS_ADDRESS": (
                    'unix:path=/run/user/1000/bus with spaces "quoted" '
                    "$BUS_LITERAL %BUS_SPEC"
                ),
            },
        )

        exec_start = next(line for line in text.splitlines() if line.startswith("ExecStart="))
        self.assertEqual(
            exec_start,
            r'ExecStart="/opt/python with \"quote\" $$PY_HOME %%PY_SPEC" '
            '"/opt/adapter with spaces/serve_http.py" "--dispatcher" '
            '"/opt/dispatcher with spaces/bin" "--token-file" "/opt/token file" '
            '"--port" "18764"',
        )
        self.assertIn('Environment="XDG_RUNTIME_DIR=/run/user/1000/runtime dir"', text)
        self.assertIn(
            r'Environment="DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus with spaces '
            r'\"quoted\" $BUS_LITERAL %%BUS_SPEC"',
            text,
        )
        self.assertIn("MemoryMax=256M\n", text)
        self.assertIn("MemorySwapMax=0\n", text)
        self.assertIn("CPUQuota=50%\n", text)
        self.assertIn("TasksMax=96\n", text)

    def test_service_text_rejects_control_characters_in_arguments_and_environment(self) -> None:
        for control in ("\r", "\n", "\0"):
            with self.subTest(control=repr(control)):
                with self.assertRaises(ValueError):
                    service_text(
                        Path(f"/opt/python{control}bad"),
                        Path("/opt/adapter.py"),
                        Path("/opt/dispatcher"),
                        Path("/opt/token"),
                        18764,
                        {},
                    )
                with self.assertRaises(ValueError):
                    service_text(
                        Path("/opt/python"),
                        Path("/opt/adapter.py"),
                        Path("/opt/dispatcher"),
                        Path("/opt/token"),
                        18764,
                        {"BAD_VALUE": f"value{control}bad"},
                    )

    def test_valid_stdio_preflight_check_does_not_mutate_config(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agent-dispatcher-http-check-") as directory:
            config = Path(directory) / "config.toml"
            config.write_text(
                "# preserve this file\nmodel = 'example'\n"
                "[mcp_servers.other-tool]\ncommand = 'other'\n",
                encoding="utf-8",
            )
            original = config.read_bytes()

            register(
                config,
                {"command": "/usr/bin/python3", "args": [], "env": {}},
                check=True,
            )

            self.assertEqual(config.read_bytes(), original)
            self.assertFalse(
                config.with_name(f".{config.name}.agent-dispatcher-install.lock").exists()
            )

    def test_preflight_check_still_rejects_existing_registration_without_mutation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="agent-dispatcher-http-collision-") as directory:
            config = Path(directory) / "config.toml"
            config.write_text(
                "[mcp_servers.agent-dispatcher]\ncommand = 'existing'\n",
                encoding="utf-8",
            )
            original = config.read_bytes()

            with self.assertRaisesRegex(ValueError, "already registered"):
                register(
                    config,
                    {"command": "/usr/bin/python3", "args": [], "env": {}},
                    check=True,
                )

            self.assertEqual(config.read_bytes(), original)
            self.assertFalse(
                config.with_name(f".{config.name}.agent-dispatcher-install.lock").exists()
            )


if __name__ == "__main__":
    unittest.main()
