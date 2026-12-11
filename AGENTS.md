# Agent Instructions — lazymise

- Workflows live in `mise.toml` / `.mise/tasks/`; run `mise run check` before handoff (the same gate as CI). Cargo artifacts live in `target/`; reports and logs in `outputs/`.
- Read `STRATEGY.md` and the relevant section of `docs/design.md` for behavior changes. `mise` CLI is authoritative; use the external editor.
- Keep rendering pure and I/O behind loader/runner boundaries. Define normal-mode shortcuts in the typed key registry; preserve confirmation scope, redaction, process cleanup and `LAZYMISE_NESTED` propagation.
- `Enter` honors interactive/raw tasks; foreground TTY handoffs must restore input/terminal state. Verify terminal behavior with isolated integration tests.
- Install to the user's global bin only on explicit request.
