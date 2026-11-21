#!/usr/bin/env python3
"""Install the local skill and stdio MCP adapter without initializing a queue."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import uuid
import venv


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dispatcher", required=True, type=Path,
                        help="Existing validated dispatcher binary to copy")
    parser.add_argument("--prefix", type=Path, default=Path.home() / ".local")
    parser.add_argument("--codex-home", type=Path,
                        default=Path(os.environ.get("CODEX_HOME", Path.home() / ".codex")))
    parser.add_argument("--codex", default="codex", help="Codex CLI executable")
    parser.add_argument("--update", action="store_true", help="Replace this installed skill/adapter")
    options = parser.parse_args()
    source = Path(__file__).resolve().parent
    workspace = source.parents[3]
    binary_source = options.dispatcher.resolve(strict=True)
    if not os.access(binary_source, os.X_OK):
        parser.error("--dispatcher must be executable")
    skill = options.codex_home / "skills/agent-dispatcher"
    if skill.exists() and not options.update:
        parser.error("Skill already installed; inspect it before using --update")
    cli = shutil.which(options.codex)
    if cli is None:
        parser.error("Codex CLI is required for MCP registration")
    # Do not replace a previously installed CLI or an immutable active job binary.
    link = options.prefix / "bin/agent-dispatcher"
    if (link.exists() or link.is_symlink()) and not options.update:
        parser.error("CLI already installed; inspect it before using --update")
    prefix = options.prefix.resolve()
    runtime = prefix / "share/agent-dispatcher"
    digest = hashlib.sha256(binary_source.read_bytes()).hexdigest()
    binary = runtime / "bin" / f"agent-dispatcher-{digest[:12]}"
    binary.parent.mkdir(parents=True, exist_ok=True)
    if binary.exists():
        if hashlib.sha256(binary.read_bytes()).hexdigest() != digest:
            parser.error("Installed immutable binary has a different checksum")
    else:
        shutil.copy2(binary_source, binary)
        binary.chmod(0o755)
    environment = runtime / "integration-venv"
    if not (environment / "bin/python").exists():
        venv.EnvBuilder(with_pip=True).create(environment)
    python = environment / "bin/python"
    subprocess.run([str(python), "-m", "pip", "install", "--quiet",
                    "--disable-pip-version-check", "-r", str(source / "requirements.txt")],
                   check=True)
    register = [str(python), str(source / "register.py"), "--config",
                str(options.codex_home.resolve() / "config.toml")]
    if options.update:
        register.append("--update")
    preflight_settings = {"command": str(python), "args": [], "env": {}}
    subprocess.run([*register, "--check"], input=json.dumps(preflight_settings),
                   text=True, check=True)
    adapter = runtime / "server.py"
    shutil.copy2(source / "server.py", adapter)
    # Copy this skill's maintained files, leaving unrelated custom additions intact.
    shutil.copytree(workspace / ".agents/skills/agent-dispatcher", skill, dirs_exist_ok=options.update)
    link.parent.mkdir(parents=True, exist_ok=True)
    # Atomic pointer update; the old content-addressed binary remains available.
    temporary_link = link.with_name(f"agent-dispatcher-install-{uuid.uuid4().hex}")
    try:
        temporary_link.symlink_to(binary)
        temporary_link.replace(link)
    finally:
        temporary_link.unlink(missing_ok=True)
    registration_env = {**os.environ, "CODEX_HOME": str(options.codex_home.resolve())}
    # MCP hosts can strip the session bus variables inherited by a normal shell.
    # Persist this local user's bus location so systemctl --user works there too.
    runtime_dir = os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
    bus = os.environ.get("DBUS_SESSION_BUS_ADDRESS", f"unix:path={runtime_dir}/bus")
    settings = {"command": str(python), "args": [str(adapter), "--dispatcher", str(binary)],
                "env": {"XDG_RUNTIME_DIR": runtime_dir, "DBUS_SESSION_BUS_ADDRESS": bus}}
    subprocess.run(register, input=json.dumps(settings), text=True, check=True)
    subprocess.run([cli, "mcp", "get", "agent-dispatcher"], check=True,
                   capture_output=True, env=registration_env)
    print(f"Installed skill: {skill}")
    print(f"Installed MCP adapter: {adapter}")
    print(f"Dispatcher SHA-256: {digest}")


if __name__ == "__main__":
    main()
