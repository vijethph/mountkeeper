# mountkeeper v0.1 — task list (from tmp/mountkeeper implementation plan.md)

- [ ] Phase 0: workspace, toolchain, lints, justfile, CI, deny.toml
- [ ] Phase 1: Mount/Error/MountProvider, Linux mountinfo parser (octal escapes, IPv6, dedup, autofs), `mounts` CLI
- [ ] Phase 2: scanner (BFS queue, DirLister, hard links, snapshot skip, boundaries, per-server/budget/stall circuit breaker)
- [ ] Phase 3: SQLite store, safe cache location, per-dir transactions, resume/frontier, cache age
- [ ] Phase 4: CLI scan/link/move/history/recover flags, config, exit codes, versioned JSON
- [ ] Phase 5: TUI (Event->update->view, mounts/browser/confirm/progress/history/help, responsive, scan-only badge)
- [ ] Phase 6: link action + WritePermit, journal, dry-run
- [ ] Phase 7: move state machine (preflight/copy/verify/commit/set-aside/recheck/remove/link-back/recover), crash tests, feature flag
- [ ] Phase 8: Python (PyO3) + Node (napi-rs) bindings, stubs/types, tests
- [ ] Phase 9: README/docs/man/completions/CI/release workflows (publishing itself = manual user action)
- [ ] Final: full test suite, clippy/fmt, review pass

Manual user actions (stop & report at end): reserve names on crates.io/PyPI/npm, first crates.io tokens, OIDC trusted-publishing setup, real shared NFS machine test, real NFS server CI VM.
