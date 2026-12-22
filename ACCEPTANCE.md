# Looma acceptance

## Runtime compatibility

The Docker REST proof used Docker Sandboxes v0.57.0 revision `9d19048e5ee8fb0caeefbb564ec858260a6ce6dc` (build `49778848696.1`), from the Ubuntu 24.04 amd64 package with SHA-256 `7179415fa8229c616911689676be06fc02939f40e89c3b0d3dfdf8e85ff3b6c1`. It was temporarily extracted on an Arch Linux x86-64 host exposing KVM, with Docker Engine 29.10.1 and Compose 5.8.1. Use Docker's documented supported Linux distribution for deployment.

An unprivileged Compose container reached the authenticated local daemon and created a real mountless microVM. The local REST proof covered list, inspect, synchronous execution, asynchronous process start and cursor output, signal cancellation, binary file upload/download, stop/start with retained files, the guest's Docker Engine, and deletion. The ignored Rust lifecycle test passed against that daemon through Looma's Reqwest client. A second live test transferred a base bundle and a candidate pack through the VM, confirmed that a guest Git hook did not run, and pushed the exact imported commit to a disposable local repository. A persistent Compose probe reconnected after a daemon restart changed the socket inode. The final controller image built locally, started under Compose, opened its SQLite volume and reached the real daemon during `doctor`. Startup reached the expected credential check with no OpenAI secret installed.

## Automated checks

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --release
```

The standard suite excludes the three opt-in live tests. The mock suite uses local TCP/Unix listeners, fake external services, temporary SQLite and Git repositories. It covers draft publication before review, exact candidate binding, CI rework on one PR, GitHub App token caching and refresh, OAuth renewal, authenticated webhook routing, delegated Todo dispatch, threaded clarification, Linear feedback, session cancellation, restart recovery and shared quota resets. A scripted stdio peer exercises App Server turn recovery and dynamic tool calls. Run it in an environment that allows local listener binds.

## Opt-in live checks

Point the tests at a disposable, signed-in local sandbox daemon.

```sh
export LOOMA_SANDBOX_TEST_SOCKET=/absolute/path/to/sandboxd.sock
cargo test --test sandbox real_local_microvm_lifecycle -- --ignored
cargo test --lib real_worker_transfers_and_publishes_only_git_objects -- --ignored
```

The next test makes live model calls using the selected OpenAI credential in the daemon. It exercises developer writes, the progress tool, a read-only reviewer on the same checkout, and developer thread continuation after restarting the App Server and sandbox.

```sh
export LOOMA_SANDBOX_TEST_OPENAI_ID=openai
cargo test --test sandbox real_codex_threads_share_a_checkout_and_resume_after_restart -- --ignored
```

To verify the full service, use a test Linear workspace/app and a disposable GitHub repository. Delegate a Todo issue, exercise one clarification, verify the App creates a draft PR and that a required check failure returns to development without running the reviewer. Confirm new checks run on the updated draft, independent review appears on the matching commit, and Looma marks the PR ready after both gates pass. Restart the controller while waiting for the clarification and check that it retains the worker ID, resumes the requesting session and updates the existing PR. Manually merge, then verify Linear completion and worker deletion. A second canceled issue should retain its stopped worker.

Live model turns, Linear app installation and GitHub delivery require service credentials and a test destination. The publish workflow must run on GitHub to produce a GHCR release.
