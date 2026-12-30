# mountkeeper

[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust: 1.89+](https://img.shields.io/badge/Rust-1.89%2B-orange.svg)](rust-toolchain.toml)
[![Platform: Linux](https://img.shields.io/badge/Platform-Linux-blue.svg)](#prerequisites)

mountkeeper is a Linux tool for NFS (Network File System) mounts. mountkeeper
lists your NFS mounts, scans them, and ranks directories and files by size.
mountkeeper can also link an item into a local workspace, or move the item to
local disk.

The name `mountkeeper` checked free on crates.io, PyPI, and npm on
30 December 2026. The first release is not published yet. Build from source
for now. The Installation section gives the steps.

## Table of contents

- [About the project](#about-the-project)
- [Built with](#built-with)
- [Getting started](#getting-started)
- [Usage](#usage)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [License](#license)
- [Contact](#contact)
- [Acknowledgments](#acknowledgments)

## About the project

Many home directories sit on an NFS server. You often do not know which
folder uses the space. mountkeeper reads `/proc/self/mountinfo`. mountkeeper
does not call `stat` on a mount point during discovery. A dead server thus
cannot hang the first screen.

A scan walks directories in breadth-first order. mountkeeper shows the top
level totals first. mountkeeper counts allocated bytes
(`st_blocks * 512`). You can switch to apparent size in the TUI. mountkeeper
counts a hard link only once. mountkeeper skips `.snapshot` and `.zfs`
directories by default. mountkeeper treats a nested mount point as a
boundary and does not enter it.

mountkeeper limits the load on a server. A scan uses four workers per server
by default. A run budget stops new work after 30 seconds by default. The scan
then marks the mount as partial and saves the queue. You can resume the scan
later. If one directory call does not return within five seconds, mountkeeper
marks the mount as stalled and stops work for that server. mountkeeper cannot
cancel a hung kernel call. mountkeeper abandons the worker thread instead.

The cache sits on local disk. mountkeeper stores the cache in
`$XDG_CACHE_HOME/mountkeeper` if that path is local. Otherwise mountkeeper
uses `/var/tmp/mountkeeper-$UID`. The cache directory has mode `0700`. The
cache files have mode `0600`. Cached results serve display only. Every action
reads the selected items again, live.

A link does not reduce NFS load. A read through a symlink still reaches the
server. Only a move reduces the load. A move copies the item to local disk,
hashes the copy with blake3, reads the copy back to verify the hash, and then
removes the source. mountkeeper writes each state to a journal before it acts
on that state. At each crash point, at least one complete and verified copy
exists. The `recover` command cleans partial copies after a crash.

mountkeeper refuses actions as root. The `--scan-only` mode cannot reach the
write code at all. A move also requires that one user owns the whole tree.

The command returns these exit codes: `0` for success, `1` for a runtime
error, `2` for a usage error, `3` for a partial scan, `4` for a stalled mount,
and `5` for a refusal by a safety rule.

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Built with

- [Rust](https://www.rust-lang.org/) edition 2024, with MSRV (minimum supported Rust version) 1.89
- [ratatui](https://ratatui.rs/) and [crossterm](https://github.com/crossterm-rs/crossterm) for the terminal interface
- [clap](https://docs.rs/clap) for the command line interface
- [SQLite](https://www.sqlite.org/) through [rusqlite](https://docs.rs/rusqlite) for the cache and the journal
- [PyO3](https://pyo3.rs/) for the Python bindings
- [napi-rs](https://napi.rs/) for the Node.js bindings

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Getting started

### Prerequisites

You need a Linux machine with x86_64 or aarch64. You need Rust 1.89 or newer
to build from source. The file `rust-toolchain.toml` pins the toolchain.

You need Python 3.11 or newer only for the Python bindings. You need Node.js
22 or newer only for the Node.js bindings.

### Installation

1. Clone the repository.

   ```sh
   git clone https://github.com/vijethph/mountkeeper.git
   cd mountkeeper
   ```

2. Build the command. The build places the binary at
   `target/release/mountkeeper`.

   ```sh
   cargo build --release -p mountkeeper
   ```

3. Run the command from that path, or copy the binary to a directory in your
   `PATH`.

   ```sh
   ./target/release/mountkeeper mounts
   ```

The release is not on crates.io, PyPI, or npm yet. Do not run
`cargo install mountkeeper`, `pip install mountkeeper`, or
`npm install mountkeeper` until the first release appears in the registry.

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Usage

Run `mountkeeper` with no command to start the TUI. The TUI lists mounts
first. Press Enter on a mount to scan it. In the browser, Enter opens a
directory, Space selects an item, `l` links the selection, and `m` moves the
selection. The keys `c` and `r` continue or restart a scan.

```sh
mountkeeper                                    # TUI
mountkeeper mounts [--json]                    # NFS mounts, no stat() of mount points
mountkeeper scan [PATH] [--timeout 30s] [--json]
mountkeeper link SRC... --to DIR [--dry-run]
mountkeeper move SRC... --to DIR [--link-back] [--dry-run] [--yes]
mountkeeper history
mountkeeper recover [--yes]
```

The Python bindings expose the same operations. The example calls
`discover`, `scan`, and `plan_move`.

```python
import mountkeeper

for mount in mountkeeper.discover():
    report = mountkeeper.scan(mount.mount_point, timeout=30)

plan = mountkeeper.plan_move(["/mnt/nas/me/data"], "/scratch/me")
print(plan.warnings)
plan.apply()
```

The Node.js bindings also expose the same operations. The example uses
`await` because the bindings run blocking work off the event loop.

```ts
import { discover, scan, planMove } from "mountkeeper";

for (const mount of await discover()) {
  const report = await scan(mount.mountPoint, { timeoutMs: 30_000 });
}
const plan = await planMove(["/mnt/nas/me/data"], "/scratch/me");
await plan.apply();
```

Run the local test suite before you change code. The `just ci` recipe runs
format checks, clippy, the Rust tests, cargo deny, Ruff, Pyright, pytest, and Vitest. You
need `just` installed for that recipe. You can also run `cargo test` for the
Rust tests only.

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Roadmap

No dates attach to this list. The items below come from the project plan.

- Windows SMB support through a second `MountProvider` implementation
- macOS support through `getmntinfo`
- Cloud storage through a separate storage trait
- Scheduled cleanup through a systemd user timer that reports first and moves
  only under an approved policy

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Contributing

Contributions are welcome. Open an issue for a bug report. Open a pull
request for a fix.

1. Fork the project and create a branch: `git checkout -b feature/YourFeature`.
2. Make the change. Run `cargo test` and `just ci` if you have `just`.
3. Commit the change: `git commit -m 'Add some feature'`.
4. Push the branch: `git push origin feature/YourFeature`.
5. Open a pull request.

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## License

Distributed under the MIT License. See the `LICENSE` file for the full text.

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Contact

Project link: https://github.com/vijethph/mountkeeper

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>

## Acknowledgments

- [SQLite documentation on network file systems](https://sqlite.org/useovernet.html), for the reason the cache stays on local disk
- The Rust, ratatui, PyO3, and napi-rs projects, for the libraries in the Built with section

<p align="right">(<a href="#mountkeeper">back to top</a>)</p>
