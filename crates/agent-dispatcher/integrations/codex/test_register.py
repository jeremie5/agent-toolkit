"""Focused tests for Codex MCP registration preservation."""

import os
from pathlib import Path
import stat
import tempfile
import unittest

import tomlkit

from register import register


SETTINGS = {
    "command": "/opt/agent-dispatcher/venv/bin/python",
    "args": ["/opt/agent-dispatcher/server.py", "--dispatcher", "/opt/agent-dispatcher/bin/cli"],
    "env": {"XDG_RUNTIME_DIR": "/run/user/1000", "DBUS_SESSION_BUS_ADDRESS": "unix:path=/run/user/1000/bus"},
}
HTTP_SETTINGS = {
    "url": "http://127.0.0.1:43851/mcp",
    "http_headers": {"Authorization": "Bearer test-secret-value"},
}


class RegisterTests(unittest.TestCase):
    def setUp(self) -> None:
        scratch = Path(os.environ.get("TMPDIR", tempfile.gettempdir())).resolve()
        if not scratch.is_dir():
            self.fail(f"TMPDIR must be an existing directory: {scratch}")
        self.temp = tempfile.TemporaryDirectory(prefix="agent-dispatcher-register-test-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_add_preserves_other_config_and_new_file_is_private(self) -> None:
        config = self.root / "config.toml"
        config.write_text(
            "# root comment\nmodel = 'example'\n\n"
            "[mcp_servers.other-tool]\n# server comment\ncommand = 'other'\n"
            "unmodeled_setting = { enabled = true }\n",
            encoding="utf-8",
        )

        register(config, SETTINGS)

        text = config.read_text(encoding="utf-8")
        document = tomlkit.parse(text)
        self.assertIn("# root comment", text)
        self.assertIn("# server comment", text)
        self.assertTrue(document["mcp_servers"]["other-tool"]["unmodeled_setting"]["enabled"])
        self.assertEqual(document["mcp_servers"]["other-tool"]["command"], "other")
        self.assertEqual(document["mcp_servers"]["agent-dispatcher"]["args"], SETTINGS["args"])

        new_config = self.root / "new-codex-home" / "config.toml"
        register(new_config, SETTINGS)
        self.assertEqual(stat.S_IMODE(new_config.stat().st_mode), 0o600)

    def test_collision_is_unchanged_and_update_preserves_policy(self) -> None:
        config = self.root / "config.toml"
        original = (
            "[mcp_servers.agent-dispatcher]\n"
            "url = 'https://old.example/mcp'\n"
            "http_headers = { X_Old = 'value' }\n"
            "env_http_headers = { X_Env = 'OLD_HEADER' }\n"
            "http_headers_helper = 'old-helper'\n"
            "bearer_token_env_var = 'OLD_TOKEN'\n"
            "oauth = { client_id = 'old-client' }\n"
            "auth = { mode = 'old-auth' }\n"
            "enabled_tools = ['status', 'wait']\n"
            "default_tools_approval_mode = 'prompt'\n"
            "startup_timeout_sec = 18\ntool_timeout_sec = 47\n"
            "vendor_policy = { keep = true }\ncommand = 'old'\nargs = ['--old']\n"
            "[mcp_servers.agent-dispatcher.env]\nCUSTOM_ENV = 'preserve'\n"
        )
        config.write_text(original, encoding="utf-8")
        original_bytes = config.read_bytes()

        with self.assertRaisesRegex(ValueError, "already registered"):
            register(config, SETTINGS)
        self.assertEqual(config.read_bytes(), original_bytes)

        register(config, SETTINGS, update=True)
        entry = tomlkit.parse(config.read_text(encoding="utf-8"))["mcp_servers"][
            "agent-dispatcher"
        ]
        self.assertEqual(entry["command"], SETTINGS["command"])
        self.assertEqual(entry["args"], SETTINGS["args"])
        self.assertEqual(entry["env"]["CUSTOM_ENV"], "preserve")
        self.assertEqual(entry["env"]["DBUS_SESSION_BUS_ADDRESS"], SETTINGS["env"]["DBUS_SESSION_BUS_ADDRESS"])
        for old_transport_key in (
            "url", "http_headers", "env_http_headers", "http_headers_helper",
            "bearer_token_env_var", "oauth", "auth",
        ):
            self.assertNotIn(old_transport_key, entry)
        self.assertEqual(entry["enabled_tools"], ["status", "wait"])
        self.assertEqual(entry["default_tools_approval_mode"], "prompt")
        self.assertEqual(entry["startup_timeout_sec"], 18)
        self.assertEqual(entry["tool_timeout_sec"], 47)
        self.assertTrue(entry["vendor_policy"]["keep"])

    def test_transport_switch_stdio_http_stdio_preserves_policy_and_drops_incompatible_fields(self) -> None:
        config = self.root / "config.toml"
        config.write_text(
            "[mcp_servers.agent-dispatcher]\n"
            "command = 'old'\nargs = ['--old']\n"
            "url = 'http://127.0.0.1:1234/mcp'\n"
            "http_headers = { Authorization = 'Bearer old-value' }\n"
            "env_http_headers = { X_Env = 'OLD_HEADER' }\n"
            "http_headers_helper = 'old-helper'\n"
            "bearer_token_env_var = 'OLD_TOKEN'\n"
            "oauth = { client_id = 'old-client' }\n"
            "auth = { mode = 'old-auth' }\n"
            "enabled_tools = ['status', 'wait']\n"
            "default_tools_approval_mode = 'prompt'\n"
            "startup_timeout_sec = 18\ntool_timeout_sec = 47\n"
            "vendor_policy = { keep = true }\n"
            "[mcp_servers.agent-dispatcher.env]\nCUSTOM_ENV = 'preserve'\n",
            encoding="utf-8",
        )

        register(config, SETTINGS, update=True)
        entry = tomlkit.parse(config.read_text(encoding="utf-8"))["mcp_servers"][
            "agent-dispatcher"
        ]
        self.assertEqual(entry["env"]["CUSTOM_ENV"], "preserve")
        self.assertEqual(entry["env"]["XDG_RUNTIME_DIR"], SETTINGS["env"]["XDG_RUNTIME_DIR"])
        for http_key in ("url", "http_headers", "env_http_headers", "http_headers_helper",
                         "bearer_token_env_var", "oauth", "auth"):
            self.assertNotIn(http_key, entry)

        config.chmod(0o644)
        register(config, HTTP_SETTINGS, update=True)
        entry = tomlkit.parse(config.read_text(encoding="utf-8"))["mcp_servers"][
            "agent-dispatcher"
        ]
        self.assertEqual(entry["url"], HTTP_SETTINGS["url"])
        self.assertEqual(entry["http_headers"]["Authorization"], "Bearer test-secret-value")
        self.assertEqual(stat.S_IMODE(config.stat().st_mode), 0o600)
        for stdio_key in ("command", "args", "env"):
            self.assertNotIn(stdio_key, entry)

        register(config, SETTINGS, update=True)
        entry = tomlkit.parse(config.read_text(encoding="utf-8"))["mcp_servers"][
            "agent-dispatcher"
        ]
        self.assertEqual(entry["command"], SETTINGS["command"])
        self.assertEqual(entry["args"], SETTINGS["args"])
        self.assertEqual(entry["env"]["DBUS_SESSION_BUS_ADDRESS"],
                         SETTINGS["env"]["DBUS_SESSION_BUS_ADDRESS"])
        for http_key in ("url", "http_headers", "env_http_headers", "http_headers_helper",
                         "bearer_token_env_var", "oauth", "auth"):
            self.assertNotIn(http_key, entry)
        self.assertEqual(entry["enabled_tools"], ["status", "wait"])
        self.assertEqual(entry["default_tools_approval_mode"], "prompt")
        self.assertEqual(entry["startup_timeout_sec"], 18)
        self.assertEqual(entry["tool_timeout_sec"], 47)
        self.assertTrue(entry["vendor_policy"]["keep"])

    def test_invalid_settings_are_rejected_without_file_mutation(self) -> None:
        config = self.root / "config.toml"
        config.write_text("# leave this file untouched\nmodel = 'example'\n", encoding="utf-8")
        original = config.read_bytes()
        invalid_settings = (
            {**HTTP_SETTINGS, "command": "mixed-transport"},
            {"url": "http://localhost:43851/mcp", "http_headers": HTTP_SETTINGS["http_headers"]},
            {"url": "http://127.0.0.1/mcp", "http_headers": HTTP_SETTINGS["http_headers"]},
            {"url": "http://127.0.0.1:65536/mcp", "http_headers": HTTP_SETTINGS["http_headers"]},
            {"url": HTTP_SETTINGS["url"], "http_headers": {"Authorization": "Basic value"}},
            {"url": HTTP_SETTINGS["url"], "http_headers": {"Authorization": "Bearer "}},
            {"url": HTTP_SETTINGS["url"], "http_headers": {"Authorization": 123}},
            {"command": 123, "args": [], "env": {}},
            {"command": "dispatcher", "args": "--flag", "env": {}},
            {"command": "dispatcher", "args": [], "env": {"VALUE": True}},
        )
        for settings in invalid_settings:
            with self.subTest(settings=settings):
                with self.assertRaises(ValueError):
                    register(config, settings, update=True)
                self.assertEqual(config.read_bytes(), original)
                self.assertFalse(config.with_name(f".{config.name}.agent-dispatcher-install.lock").exists())

        missing_parent_config = self.root / "not-created" / "config.toml"
        with self.assertRaises(ValueError):
            register(missing_parent_config, invalid_settings[0], update=True)
        self.assertFalse(missing_parent_config.parent.exists())

    def test_managed_config_symlink_is_preserved(self) -> None:
        target = self.root / "dotfiles" / "config.toml"
        target.parent.mkdir()
        target.write_text("# managed configuration\nmodel = 'example'\n")
        config = self.root / "config.toml"
        config.symlink_to(target)
        register(config, SETTINGS)
        self.assertTrue(config.is_symlink())
        self.assertIn("# managed configuration", target.read_text())
        self.assertEqual(tomlkit.parse(target.read_text())["mcp_servers"][
            "agent-dispatcher"]["command"], SETTINGS["command"])


if __name__ == "__main__":
    unittest.main()
