# Architecture

```
 CLI / TUI        Python (PyO3)        Node (napi-rs)
      \                 |                  /
       +------- mountkeeper-core (Rust) -----+
       |  mounts    -> MountProvider       |
       |  scan      -> DirLister, events   |
       |  store     -> SQLite (local disk) |
       |  actions   -> plan, apply, journal|
       +-----------------------------------+
```

- The core has no terminal code. It returns typed results and sends scan
  events over a bounded channel. Plain threads and channels (no Tokio);
  filesystem calls block anyway.
- Two extension traits only: `MountProvider` (mount discovery) and
  `DirLister` (directory listing; also the test seam for hangs/EIO/ESTALE).
- `crates/mountkeeper-core` is the library; `crates/mountkeeper` is the
  binary plus `run(argv)` used by both bindings so `pip`/`npm` installs
  also provide the `mountkeeper` command.
- Scanner: breadth-first custom queue (top-level totals appear early and the
  queue is the resume frontier). `read_dir` + lstat, never follows symlinks,
  hard links counted once by `(dev, ino)`, `.snapshot`/`.zfs` skipped by
  default, nested mount points are boundaries.
- Timeouts: a 30s run budget stops scheduling and saves the frontier
  (`Partial`). A 5s stall threshold trips a per-server circuit breaker
  (`Stalled`); a hung worker thread is abandoned, never joined — the kernel
  call cannot be cancelled, but process exit kills the thread.
- Cache: SQLite (WAL, foreign keys, `user_version` migrations) on local disk
  only — `$XDG_CACHE_HOME/mountkeeper` if that is local per the mount table,
  else `/var/tmp/mountkeeper-$UID`. Mode 0700, owner-checked, symlink-refused.
  One transaction per directory; the `frontier` table is the resume queue.
  Cached data is display-only: every action re-reads items live.
- Journal: operations table in `$XDG_STATE_HOME/mountkeeper/journal.db`
  (same locality rules). A corrupt cache is rebuilt; a corrupt journal
  stops all actions.

## Exit codes

0 success · 1 runtime error · 2 usage · 3 partial scan · 4 stalled · 5 refused by a safety rule.
