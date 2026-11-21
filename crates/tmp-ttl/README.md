# tmp-ttl

The Linux backend preserves the existing `tmp-ttl` CLI, registry format, and descriptor-based cleanup safeguards. It requires Linux 5.6 or later and mounted `/proc`.

On macOS and Windows, `create`, `register`, `allow-root`, `renew`, `forget`, and `list` use a separate portable registry. `sweep` and `daemon` return an unsupported error on those platforms; they never recursively delete paths. The portable registry lives at `$XDG_STATE_HOME/tmp-ttl-portable` (or `~/.local/state/tmp-ttl-portable`) on Unix and `%LOCALAPPDATA%/tmp-ttl-portable` on Windows. It uses separate registry and lock filenames when `--state-dir` is set, so it does not migrate or overwrite the Linux registry.

The portable `tmp-ttl-portable-v1` schema stores `roots` and `entries` containing `path`, `root`, `expires_at`, `token`, and `last_error`. It omits Linux device/inode identity and cleanup journal fields, so it is not compatible with or migrated into the Linux registry.

The Rust library exports `tmp_ttl::run(Vec<OsString>) -> anyhow::Result<()>`. Pass the complete argv vector, including the executable name. The `tmp-ttl` binary remains available as a compatibility wrapper.

The tool only enrolls directories explicitly created or registered through it. Existing unregistered directories are not discovered or enrolled.
