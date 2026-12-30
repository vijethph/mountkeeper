# Safety model

Six rules shape the design (see the implementation plan, §Summary):

1. **A symlink does not reduce NFS load.** Reading through it still hits the
   server. Only a move does. Link plans and the TUI say so.
2. **Hung NFS calls cannot be cancelled.** Workers are isolated and abandoned
   on stall; the UI thread never blocks on a listing.
3. **Read-only is enforced in the core.** `--scan-only` sessions physically
   cannot mint a `WritePermit`, so write code is unreachable in that mode.
   Actions also refuse to run as root.
4. **Moving shared data can break other users and hosts.** A link back to
   local disk dangles everywhere else. Moves require trees wholly owned by
   the current user, refuse mount points and special files, and warn that
   open files on other hosts are invisible to mountkeeper.
5. **The cache must be on local disk** (SQLite locking over NFS is unreliable).
6. **At every crash point, at least one complete verified copy exists.**
   Move = planned → copying → verified → committed → set_aside → removed →
   done, journalled *before* each step. Copy hashes while reading (blake3),
   re-reads to verify, fsyncs, commits with a no-replace rename, sets the
   source aside, re-checks inode/size/mtime, then removes. `recover` cleans
   partial copies and finishes removals only on request (`--yes`).

Other rules: destination must be local with enough space and not inside the
source; symlinks/hard links/xattrs preserved, setuid/setgid stripped;
control characters stripped from file names before display; cache files
0600 in a 0700 directory; `unsafe_code = "forbid"` in the core; no network
calls or telemetry.

## Performance targets (untested on real NFS yet)

Mount list < 200ms · key response < 50ms during a scan · control returns
within timeout + 2s against a dead server · < 200MB for a 1M-entry scan.
Verify on a real shared machine with `--scan-only` first.
