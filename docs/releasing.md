# Releasing (manual steps first)

The release workflow builds and smoke-tests artifacts on a version tag.
Publishing is deliberately not wired up until the owner completes these
one-time manual steps — none of them can be committed to the repo:

1. **Reserve the name `mountkeeper`** on crates.io, PyPI and npm
   (a search found nothing, which does not prove it is free).
2. Crates.io: create the first API token for each new crate
   (`mountkeeper-core`, then `mountkeeper`), publish once manually, then
   configure OIDC trusted publishing for the GitHub repo/environment.
3. PyPI: configure trusted publishing (OIDC) for this repo/workflow.
4. npm: CLI ≥ 11.5.1 with trusted publishing; publish platform packages
   first, then the root package. npm releases are not atomic — every step
   must be safe to re-run (see the napi-rs release guide).
5. Test on a real shared NFS machine with `--scan-only` before enabling
   move publishing.

After that: cut `vX.Y.Z`, watch the workflow, publish in order
crates.io → PyPI → npm, each idempotently.

One version number across all packages (workspace `version`).
