#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")"
if [[ $(id -u) == 0 ]]; then
  echo 'Install as your ordinary user, without sudo.' >&2
  exit 1
fi
tmp_ttl_manifest="$(cargo locate-project --workspace --message-format plain)"
tmp_ttl_workspace_root="$(cd -- "$(dirname -- "$tmp_ttl_manifest")" && pwd)"
if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  case "$CARGO_TARGET_DIR" in
    /*) tmp_ttl_target_dir="$CARGO_TARGET_DIR" ;;
    *) tmp_ttl_target_dir="$tmp_ttl_workspace_root/$CARGO_TARGET_DIR" ;;
  esac
else
  tmp_ttl_target_dir="$tmp_ttl_workspace_root/target"
fi
export CARGO_TARGET_DIR="$tmp_ttl_target_dir"
cargo build --release --locked --package tmp-ttl --manifest-path "$tmp_ttl_manifest"
install -d "$HOME/.local/bin" "$HOME/.config/systemd/user" "${CODEX_HOME:-$HOME/.codex}/skills/tmp-ttl"
install -m 755 "$CARGO_TARGET_DIR/release/tmp-ttl" "$HOME/.local/bin/tmp-ttl.new"
mv -f "$HOME/.local/bin/tmp-ttl.new" "$HOME/.local/bin/tmp-ttl"
install -m 644 systemd/tmp-ttl.service "$HOME/.config/systemd/user/tmp-ttl.service"
install -m 644 "$tmp_ttl_workspace_root/.agents/skills/tmp-ttl/SKILL.md" "${CODEX_HOME:-$HOME/.codex}/skills/tmp-ttl/SKILL.md"
systemctl --user daemon-reload
systemctl --user enable tmp-ttl.service
systemctl --user restart tmp-ttl.service
systemctl --user is-active tmp-ttl.service
