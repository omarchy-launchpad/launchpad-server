# Launchpad server

[![CI and release](https://github.com/omarchy-launchpad/launchpad-server/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/omarchy-launchpad/launchpad-server/actions/workflows/ci.yml)

Per-user Linux guest server for [Omarchy Launchpad](https://github.com/omarchy-launchpad/omarchy-remote-launchpad). The initial CLI supports help and version checks. Remote session handling is tracked under OML-22.

## Build and check

Install Rust with rustup. The repository pins the compiler version.

```sh
cargo run --locked -- --version
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

## Linux artifacts and releases

CI builds static x86-64 and ARM64 binaries on native Linux runners. Pull requests and pushes to `main` produce smoke-tested archives and SHA-256 checksum files. Builds from `main` and version tags carry GitHub build attestations.

To publish, update the version in `Cargo.toml` and `Cargo.lock`, land the change on `main`, and push the matching `v<version>` tag. CI verifies that the tag points to a commit on `main`, checks both archives and their provenance, and publishes them to [GitHub Releases](https://github.com/omarchy-launchpad/launchpad-server/releases).

To verify a downloaded archive on Linux, run these commands from its directory. Use the ARM64 filename on ARM64.

```sh
sha256sum --check launchpad-server-v0.1.0-linux-x86_64.tar.gz.sha256
gh attestation verify launchpad-server-v0.1.0-linux-x86_64.tar.gz \
  --repo omarchy-launchpad/launchpad-server \
  --signer-workflow omarchy-launchpad/launchpad-server/.github/workflows/ci.yml
```
