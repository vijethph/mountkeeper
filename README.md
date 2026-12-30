# mountkeeper

A Linux tool that finds NFS mounts, ranks what uses the space, and safely
links or moves items to a local workspace.

```
mountkeeper                                    # TUI
mountkeeper mounts [--json]                    # NFS mounts, no stat() of mount points
mountkeeper scan [PATH] [--timeout 30s] [--json]
mountkeeper link SRC... --to DIR [--dry-run]
mountkeeper move SRC... --to DIR [--link-back] [--dry-run] [--yes]
mountkeeper history
mountkeeper recover [--yes]
```

**Key facts**

- A symlink does *not* reduce NFS load — reading through it still hits the
  server. Only a move does.
- Scans are breadth-first, resumable (`--resume`), and protect the server:
  4 workers per server, a 30s run budget, and a stall circuit breaker. A hung
  NFS call is abandoned, never waited on by the UI.
- The cache lives on local disk only (SQLite, 0700 dir / 0600 files). Cached
  data is display-only; every action re-reads items live.
- Moves are journalled copy → verify (blake3) → commit → set-aside → re-check
  → remove, so at every crash point a complete verified copy exists.
  `recover` finishes safely after a crash. Read-only is enforced in the core
  (`--scan-only` cannot reach write code), and actions refuse to run as root.

Exit codes: 0 ok · 1 runtime · 2 usage · 3 partial · 4 stalled · 5 refused.

## Layout

Monorepo: `crates/mountkeeper-core` (library), `crates/mountkeeper`
(binary + TUI, also exposes `run(argv)`), `bindings/python` (PyO3),
`bindings/node` (napi-rs). One version everywhere.

```python
import mountkeeper
for mount in mountkeeper.discover():
    report = mountkeeper.scan(mount.mount_point, timeout=30)
plan = mountkeeper.plan_move(["/mnt/nas/me/data"], "/scratch/me")
print(plan.warnings)
plan.apply()
```

```ts
import { discover, scan, planMove } from "mountkeeper";
for (const mount of await discover()) {
  const report = await scan(mount.mountPoint, { timeoutMs: 30_000 });
}
const plan = await planMove(["/mnt/nas/me/data"], "/scratch/me");
await plan.apply();
```

## Development

`just ci` runs everything local: fmt, clippy (`-D warnings`), tests,
`cargo deny`, Ruff/Pyright/pytest, Vitest. Rust edition 2024, MSRV 1.89
(bumped from the plan's 1.88 because current rusqlite needs ≥1.89).
Python ≥3.11 (`abi3`), Node ≥22.

Docs: [architecture](docs/architecture.md) · [safety model](docs/safety.md) ·
[releasing](docs/releasing.md) · man page `docs/mountkeeper.1`.

Status: v0.1. Core, CLI, TUI and both bindings implemented and tested
locally (including fault-injection and crash-recovery tests). Real-NFS
verification (`tests/nfs/run.sh`, needs root) and registry publishing are
manual owner steps — see docs/releasing.md.

Licence: MIT OR Apache-2.0.
