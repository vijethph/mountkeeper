# Releasing mountkeeper

This file lists every step that publishes mountkeeper version 0.1.0. Read the
whole file first. Clear the blockers in the first section. Then publish in
this order: crates.io, PyPI, npm.

One version number applies to all packages. The workspace `version` in the
root `Cargo.toml` controls the two Rust crates and the two binding crates.
You must also set the same version in `bindings/python/pyproject.toml` and in
`bindings/node/package.json` before you tag a release.

## Facts at the time of writing (30 December 2026)

- The name `mountkeeper` returns 404 on crates.io, on PyPI, and on npm. The
  name is free at this moment. A 404 result does not reserve the name. The
  first successful publish reserves the name.
- Four npm platform names also return 404: `mountkeeper-linux-x64-gnu`,
  `mountkeeper-linux-arm64-gnu`, `mountkeeper-linux-x64-musl`, and
  `mountkeeper-linux-arm64-musl`.
- `cargo login` is complete on this machine. The file
  `~/.cargo/credentials.toml` exists. This state enables the manual first
  publish to crates.io from this machine.
- The GitHub repository is `vijethph/mountkeeper`. The branch
  `feat/mountkeeper-v0.1` holds the code. The remote branch `origin/main`
  holds only the initial commit.
- The workflow file `.github/workflows/release.yml` builds artifacts and
  smoke-tests them. The file contains no publish job yet.

## Blockers to clear before the first publish

### 1. Decide the license text

The root `Cargo.toml` declares `MIT OR Apache-2.0`. The `LICENSE` file holds
only the MIT text. The files `bindings/node/package.json` and
`bindings/python/pyproject.toml` also declare `MIT OR Apache-2.0`.

Pick one option and apply that option to every file:

- MIT only. Change the workspace `license` value to `MIT`. Change the
  `license` field in `bindings/node/package.json` to `MIT`. Change the
  license text in `bindings/python/pyproject.toml` to `{ text = "MIT" }`.
- MIT OR Apache-2.0. Add the full Apache-2.0 text as `LICENSE-APACHE` in the
  repository root. Keep the `LICENSE` file for the MIT text.

Do not publish to crates.io until the declaration and the files agree.

### 2. Merge the branch and push to GitHub

Trusted publishing identifies the workflow by repository and file name. The
workflow file must exist in the GitHub repository. Merge
`feat/mountkeeper-v0.1` into `main`. Push `main` to GitHub. Work from a clean
tree after the merge.

Pin each GitHub Action by commit SHA in the workflow files when you add the
publish jobs. The current files use version tags such as `@v4`. A comment in
`.github/workflows/ci.yml` marks this task.

### 3. Add publish jobs to the release workflow

The current `release.yml` has three build jobs: `binaries`, `wheels`, and
`node`. No job publishes. Add one publish job per registry. Keep each publish
job separate from the build jobs. A publish job downloads the built artifacts
and uploads them. Give the `id-token: write` permission only to the publish
jobs.

### 4. Fix the cross-build matrix

The `binaries` job builds four Rust targets on one x86_64 runner. The runner
has no cross linker for aarch64 and no musl toolchain. The aarch64 and musl
builds will fail until you add a cross toolchain step (for example the
`cross` container tool or a setup-cross-toolchain action). Add the toolchain
step and test the matrix on a branch before you tag.

The `wheels` job builds one wheel for the runner architecture and glibc. A
complete release needs wheels for manylinux and musllinux, for x86_64 and
aarch64, plus a source distribution. Build each wheel in the matching
container. The `PyO3/maturin-action` container images provide these
environments.

The `node` job builds only the host target. A complete release needs one
build per Linux target from the npm section below. Build each target in its
own job or matrix row. Run the Vitest smoke test in the x86_64 GNU job. Run a
load test for each target if you can. At minimum, confirm that each `.node`
file name matches the pattern
`mountkeeper.<platform-arch-abi>.node`.

### 5. Restrict the napi-rs targets and set the repository field

The file `bindings/node/package.json` sets `"triples": { "defaults": true }`.
The generated loader in `bindings/node/index.js` then requires about 28
platform packages. The list includes Android, Darwin, FreeBSD, Windows, and
WASI packages. mountkeeper supports Linux only. The core code uses Unix APIs
and will not build for those targets.

Change the `napi` section of `bindings/node/package.json` to list only the
four Linux triples. Use this form:

```json
"napi": {
  "name": "mountkeeper",
  "triples": {
    "additional": [
      "x86_64-unknown-linux-gnu",
      "aarch64-unknown-linux-gnu",
      "x86_64-unknown-linux-musl",
      "aarch64-unknown-linux-musl"
    ]
  }
}
```

Remove a `defaults` key if the field accepts only one of `defaults` or
`additional` in your CLI version. Regenerate the loader and the type
declarations. Confirm that `bindings/node/index.js` requires only the four
Linux platform packages.

Add a `repository` field to `bindings/node/package.json`. npm provenance
requires the repository URL to match the GitHub repository that runs the
workflow.

```json
"repository": {
  "type": "git",
  "url": "git+https://github.com/vijethph/mountkeeper.git"
}
```

Set the `license` field to the license you chose in step 1.

### 6. Run the real NFS smoke test

Run this command as root on a machine that has an NFS server:

```sh
sudo bash tests/nfs/run.sh
```

The script exports a local directory over NFSv4, mounts the export, and runs
`mounts` and `scan` against the live mount. A machine without passwordless
sudo needs an interactive password. Run a `--scan-only` trial on a real
shared machine before you enable moves for other users.

## Publish to crates.io

Trusted publishing cannot create a new crate. Publish the first version of
each crate manually with the API token from `cargo login`. Publish
`mountkeeper-core` first. The binary crate `mountkeeper` depends on
`mountkeeper-core` version `0.1.0` from crates.io.

1. Make sure that the token can publish. Open
   https://crates.io/me/settings/tokens. Confirm that the token for this
   machine has the publish permission. Make a new token if the permission is
   missing. Run `cargo login` again with the new token.
2. Dry-run the library crate. Read the file list in the output. Confirm that
   the `LICENSE` file travels with the package.

   ```sh
   cargo publish -p mountkeeper-core --dry-run
   ```

3. Publish the library crate.

   ```sh
   cargo publish -p mountkeeper-core
   ```

4. Wait two or three minutes. Open https://crates.io/crates/mountkeeper-core.
   Confirm that the page shows version 0.1.0.
5. Dry-run the binary crate, then publish it.

   ```sh
   cargo publish -p mountkeeper --dry-run
   cargo publish -p mountkeeper
   ```

6. Test the result in an empty directory. This install compiles from source
   and can take several minutes.

   ```sh
   cargo install mountkeeper
   mountkeeper mounts --json
   ```

### Add trusted publishing for crates.io

Do this step after the manual publish succeeds. Repeat the website steps for
both crates. Each crate has its own trusted publisher configuration.

1. Create a GitHub environment named `release` in the repository settings at
   `https://github.com/vijethph/mountkeeper/settings/environments`. Add a
   required reviewer if you want a manual approval at publish time.
2. Open the crate page on crates.io. Open the crate Settings tab. Open the
   Trusted Publishing section. Click Add. Select GitHub Actions. Enter the
   owner `vijethph`, the repository `mountkeeper`, the workflow file name
   `release.yml`, and the environment name `release`. Save.
3. Add a publish job to `.github/workflows/release.yml`. The job requests a
   short-lived token through OIDC and passes the token to `cargo publish`.
   Tokens from trusted publishing expire after 30 minutes.

   ```yaml
   publish-crates:
     runs-on: ubuntu-24.04
     environment: release
     permissions:
       id-token: write
       contents: read
     steps:
       - uses: actions/checkout@v4
       - uses: rust-lang/crates-io-auth-action@v1
         id: auth
       - run: cargo publish -p mountkeeper-core
         env:
           CARGO_REGISTRY_TOKEN: ${{ steps.auth.outputs.token }}
       - run: cargo publish -p mountkeeper
         env:
           CARGO_REGISTRY_TOKEN: ${{ steps.auth.outputs.token }}
   ```

4. Test the job on the next version tag. Confirm that the job does not use a
   repository secret. Delete the crates.io token secret from the repository
   if a secret exists.

## Publish to PyPI

Use a pending trusted publisher. A pending publisher creates the project on
first use. A pending publisher does not reserve the name before first use.
Another user can take the name in the interval. Publish soon after you create
the pending publisher.

1. Create a GitHub environment named `pypi` in the repository settings. Add a
   required reviewer. PyPI recommends manual approval for this environment.
2. Open https://pypi.org/manage/account/publishing/. Create a pending
   publisher with these values: project name `mountkeeper`, owner
   `vijethph`, repository `mountkeeper`, workflow name `release.yml`,
   environment `pypi`. Click Add.
3. Build the distributions. Build wheels for manylinux and musllinux on
   x86_64 and aarch64, and build a source distribution. Store the files as a
   workflow artifact in the build jobs.

   ```sh
   maturin build --release --interpreter python3.11 \
     --manifest-path bindings/python/Cargo.toml
   ```

4. Add a publish job to `.github/workflows/release.yml`. The job runs in the
   `pypi` environment and holds only the `id-token: write` permission.

   ```yaml
   publish-pypi:
     runs-on: ubuntu-24.04
     environment:
       name: pypi
       url: https://pypi.org/p/mountkeeper
     permissions:
       id-token: write
     steps:
       - uses: actions/download-artifact@v4
         with:
           name: python-package-distributions
           path: dist/
       - uses: pypa/gh-action-pypi-publish@release/v1
   ```

5. Test the result in a fresh virtual environment.

   ```sh
   python3 -m venv /tmp/mk-test
   /tmp/mk-test/bin/pip install mountkeeper
   /tmp/mk-test/bin/python -c "import mountkeeper; print(mountkeeper.discover())"
   ```

If trusted publishing fails on the first attempt, use the manual fallback.
Create an API token in the PyPI account settings. Scope the token to the
`mountkeeper` project if the project exists. Upload with `twine upload
dist/*`. Store the token only in a GitHub secret if a workflow must use it.
Revoke the token after you switch the workflow to trusted publishing.

## Publish to npm

npm trusted publishing binds to a package that already exists. You cannot
configure a trusted publisher for a new package name. The first publish of
the root package and of each platform package therefore needs a classic
automation token. After the bootstrap publish, configure trusted publishing
for each of the five packages.

The loader in `bindings/node/index.js` requires these platform packages:
`mountkeeper-linux-x64-gnu`, `mountkeeper-linux-arm64-gnu`,
`mountkeeper-linux-x64-musl`, and `mountkeeper-linux-arm64-musl`. Confirm
the list in the generated loader after you restrict the triples. Publish the
platform packages first. Publish the root package last. The root package
lists the platform packages as optional dependencies.

1. Create an automation token at https://www.npmjs.com/settings/<your
   username>/tokens. An automation token publishes without a two-factor
   prompt. Store the token as the `NPM_TOKEN` secret in the GitHub
   repository. Never commit the token to the repository.
2. Build one `.node` file per Linux target. Collect the files with the napi
   CLI. Create one package directory per platform package.

   ```sh
   cd bindings/node
   pnpm exec napi create-npm-dirs
   pnpm exec napi artifacts --output-dir artifacts
   ```

   The `napi artifacts` command needs every target file in the artifacts
   directory. A missing file produces a warning, not an error. Confirm that
   each platform directory holds exactly one `.node` file with the expected
   suffix before you publish.
3. Publish the platform packages with the automation token. The
   `napi prepublish` command publishes each platform directory. The command
   does not publish the root package.

   ```sh
   cd bindings/node
   NODE_AUTH_TOKEN=$NPM_TOKEN pnpm exec napi prepublish -t npm
   ```

   Run `pnpm exec napi prepublish --help` if a flag error occurs. Use the
   flags that your installed CLI version accepts.
4. Publish the root package.

   ```sh
   cd bindings/node
   NODE_AUTH_TOKEN=$NPM_TOKEN npm publish --access public
   ```

5. Test the result in an empty directory.

   ```sh
   mkdir /tmp/mk-node-test && cd /tmp/mk-node-test
   npm init -y
   npm install mountkeeper
   node -e "import('mountkeeper').then(m => m.discover()).then(console.log)"
   ```

   The import form depends on the generated loader. Use the CommonJS form
   that the generated `index.js` supports if the import fails.
6. Configure trusted publishing for each package. Open the package page on
   npmjs.com for the root package and for each platform package. Open
   Settings. Open Trusted Publisher. Select GitHub Actions. Enter the owner
   `vijethph`, the repository `mountkeeper`, the workflow file name
   `release.yml`, and the environment name `npm` if you use one.
7. Delete the expired configuration risk: a new trusted publisher
   configuration expires if the first publish through that configuration does
   not occur within two days. Configure the publishers and run the next
   publish within two days.
8. Change the workflow for trusted publishing. Remove `NODE_AUTH_TOKEN` from
   the publish step. Add `id-token: write` to the publish job. Add a
   `setup-node` step with `registry-url: https://registry.npmjs.org`. Use
   npm CLI 11.5.1 or newer. npm generates provenance attestations
   automatically for trusted publishes from a public repository.
9. Delete the `NPM_TOKEN` secret from the GitHub repository after a trusted
   publish succeeds.

npm versions are immutable. A failure after the platform packages publish
leaves a partial release. Do not publish the same version again. Fix the
cause, increase the patch version in every version file, and publish the new
version. The `napi prepublish` step is safe to run again for a new version.

## Cut a release

1. Merge all work into `main`. Push `main` to GitHub.
2. Run the full local checks. The command `just ci` runs format checks,
   clippy, the Rust tests, cargo deny, Ruff, Pyright, pytest, and Vitest.

   ```sh
   just ci
   ```

3. Run the NFS smoke test from blocker step 6.
4. Set the target version in the root `Cargo.toml`, in
   `bindings/python/pyproject.toml`, and in `bindings/node/package.json`.
   Commit the change. Example for 0.1.0: tag `v0.1.0`.
5. Create and push the tag. The tag triggers `.github/workflows/release.yml`.

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

6. Watch the workflow run. Confirm that each build job produces its artifacts
   and that each publish job completes.
7. Publish in order if a publish job does not run automatically: crates.io
   first, then PyPI, then npm. The crates must exist before `cargo install`
   can resolve the binary crate dependency.
8. Test each registry product in a clean environment: `cargo install
   mountkeeper`, a fresh Python virtual environment with `pip install
   mountkeeper`, and a fresh Node.js directory with `npm install mountkeeper`.
9. If a step fails after a version reaches a registry, do not reuse that
   version number. Fix the cause. Increase the patch version in all three
   version files. Tag the new version and repeat from step 5.
