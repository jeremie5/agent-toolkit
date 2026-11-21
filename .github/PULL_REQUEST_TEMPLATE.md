## Summary

<!-- Describe the change and its user-visible effect. -->

## Validation

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo test --workspace --locked -- --test-threads=1`
- [ ] `python3 -B -m unittest discover -s compat -p 'test_*.py'` when changing the dispatcher HTTP bridge
- [ ] `python3 -B -m unittest discover -s compat/research-relay` when changing Research Relay compatibility behavior
- [ ] Dispatcher Python SDK suite from `CONTRIBUTING.md` when changing the server or client integration

<!-- Note any checks that could not run and why. -->
