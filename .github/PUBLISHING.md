# Publishing rust-agent-tool

## One-time setup

1. In GitHub **Settings → Environments**, create `crates-io`. Allow deployments from the `main` branch only. Optionally require a reviewer.
2. In the [crate settings](https://crates.io/crates/rust-agent-tool/settings), add a GitHub Actions trusted publisher for repository `nexifle/rust-agent-tool`, workflow filename `publish.yml`, and environment `crates-io`.

GitHub Actions exchanges its OIDC identity for a temporary crates.io token. No long-lived registry secret is needed.

## Release

1. Merge the desired version in Cargo.toml, Cargo.lock and the README install example into `main`.
2. Open [CI and crates.io](https://github.com/nexifle/rust-agent-tool/actions/workflows/publish.yml), select **Run workflow**, choose `main`, and enter the exact version without a leading `v`.
3. Check the run and approve the deployment if required. Confirm the version on [crates.io](https://crates.io/crates/rust-agent-tool/versions).

Pull requests and pushes to main only run checks. A manual run publishes the selected commit after verification. It creates no Git tag or GitHub release. Published versions cannot be overwritten.
