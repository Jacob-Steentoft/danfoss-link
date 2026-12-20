# Contributing to danfoss-link

Thank you for helping. This page says how to build the workspace, which checks a change must pass and
the rules of the repository.

## Build and check

The workspace is built with a stable Rust toolchain at or above the MSRV (`rust-version` in
`Cargo.toml`). Run these from the repository root; every one must pass:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps
cargo deny check                                   # cargo install cargo-deny
cargo package -p danfoss-link --list               # what crates.io would get
```

No test needs a network, the vendor's relay or a controller: they run against the fake relay and
controller of the `testing` feature (`FakeGrid`) on 127.0.0.1. A few tests are `#[ignore]`d because
they start `openssl` or `python` (an independent TLS server); run them with
`cargo test -p danfoss-link --all-features -- --ignored` when those tools are installed.

## Rules for this repository

1. Nothing about any real home: no real room names, schedules, serial numbers, controller certificates,
   pairing codes, credentials, addresses or tokens, in code, tests, fixtures, docs or commit messages.
   Fixtures describe a made-up house (`crates/danfoss-link/tests/fixtures/synthetic/`); only public
   bytes of the vendor's relay are kept as captures (`tests/fixtures/captured/`).
2. Public items are documented; comments inside code are sparse and never justify. Code and docs say
   what something does; the reasons go into commit messages and pull request descriptions.
3. Never send a write to a real controller from a test or an example's default path. The `control`
   example is a dry run unless `--send` is given.
4. Few, well-known dependencies; pure Rust (no C, no OpenSSL). `cargo deny check` must pass.
5. The checks above pass on every commit.
6. The only file for AI coding assistants is the root `AGENTS.md`. No other instruction files,
   prompts, plans or notes for assistants are added.

## Tests

- Unit tests sit next to the code; integration tests are in `crates/danfoss-link/tests/`.
- What the controller sends is checked against the synthetic fixtures, which have the shapes a
  controller with firmware 4.2.1797 sends. A new observation of a real controller goes into
  `docs/protocol.md` as a fact and into a fixture as made-up data of the same shape.
- The fixtures that come from generator scripts are described in
  `crates/danfoss-link/tests/fixtures/README.md`.
- `.github/supervisor-test.sh` installs the add-on's image under a real Supervisor and Home
  Assistant (Home Assistant's app devcontainer), beside the Mosquitto broker app and `fake_grid`,
  and checks that it waits for a code without one, pairs with the fake's code, gets the broker
  over the Supervisor's socket, shows its thermostats in Home Assistant and stops in time. CI runs
  it (job `supervisor` in `.github/workflows/ci.yml`, which shows how to build the image and a
  static `fake_grid` first); locally it needs Docker that can run privileged containers.
- A bug fix comes with a test that fails without it.

## Commits and pull requests

- One short-lived branch per topic, based on the newest `main`; one pull request per topic.
- A commit message explains why the change is made first, then what it does, and says what was tested
  and what was not.

## Releasing

The crates, the container images and the Home Assistant add-on share one version.

1. Set the new version in the root `Cargo.toml` (`workspace.package.version`), in the two
   `danfoss-link` dependencies of `crates/danfoss-link-bridge/Cargo.toml`, and in
   `danfoss_link_bridge/config.yaml`, and add it to `CHANGELOG.md` and
   `danfoss_link_bridge/CHANGELOG.md`. Commit.
2. Push **only the tag** first: `git tag v0.2.0 && git push origin v0.2.0`. The `Release images`
   workflow checks that the versions match, then builds and pushes
   `ghcr.io/jacob-steentoft/danfoss-link-bridge` and `ghcr.io/jacob-steentoft/danfoss-link-bridge-addon`
   for amd64 and arm64. After the very first release, make both packages public on GitHub.
3. When the images are there, push `main`. Home Assistant reads the add-on's version from `main`,
   so this order keeps it from offering an update whose image does not exist yet.
4. Publish the crates by hand: `cargo publish -p danfoss-link`, then
   `cargo publish -p danfoss-link-bridge`.

### The first release

Until version 0.1.0 is released, `cargo install danfoss-link-bridge` and the images
`ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0` that the guides name do not exist. The first
release goes in this order:

1. Publish the crates: `cargo publish -p danfoss-link`, then `cargo publish -p danfoss-link-bridge`.
2. Push the tag `v0.1.0`: the `Release images` workflow builds and pushes both images.
3. Make both packages on ghcr.io public (the package settings on GitHub).
4. Make the repository public.

## Licence

Contributions are licensed under the MIT licence, like the rest of the project.
