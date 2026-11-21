"""Path helpers for adapter tests in standalone and workspace checkouts."""

import os
from pathlib import Path


PACKAGE_ROOT = Path(__file__).resolve().parents[2]


def workspace_root() -> Path:
    for candidate in (PACKAGE_ROOT, *PACKAGE_ROOT.parents):
        manifest = candidate / "Cargo.toml"
        if manifest.is_file() and "[workspace]" in manifest.read_text(encoding="utf-8"):
            return candidate
    return PACKAGE_ROOT


def target_directory() -> Path:
    configured = os.environ.get("CARGO_TARGET_DIR")
    if configured:
        path = Path(configured).expanduser()
        return path.resolve() if path.is_absolute() else (workspace_root() / path).resolve()
    return workspace_root() / "target"


def default_dispatcher_binary() -> Path:
    return target_directory() / "release" / "agent-dispatcher"
