# Looma acceptance

## Guided installation acceptance

**Release gate remains open.** DEV-26 through DEV-29 and DEV-32 have implementation and automated coverage. DEV-31 adds image startup checks to CI and releases. DEV-30's live shell worker passed create, inspect, start, daemon restart and deletion, but the original missing-worker cause remains unresolved. See [the investigation record](docs/sandbox-investigation.md). No live provider app creation or model smoke request was performed during this rework. The owner will run clean-host and live provider acceptance. The [installation guide](docs/onboarding.md) covers the setup and recovery steps. Earlier runtime proofs below cover individual components.

Local checks on Arch Linux x86-64 used Rust 1.97.1, Trunk 0.22.2, Compose 5.8.1 and Chromium 159. The installed SBX CLI reported v0.57.0. Formatting, strict Clippy, release builds of the workspace and WASM wizard, installer fixtures and Compose configuration checks passed. The automated workspace run passed 298 tests with two opted out. Chromium completed the eight setup steps against fixture API responses. The private listener test used real loopback HTTP with a fixture validation result. It verified response delivery, token removal and persistent mode selection through two simulated starts.

Record each live result below with the revision, UTC time, host and tool versions, expected and observed behavior and any sanitized evidence references. Keep tokens, private keys, payloads, full callback URLs and raw logs out of the record.

| Pending owner check | Acceptance evidence |
| --- | --- |
| Fresh Ubuntu 24.04 x86-64 with KVM | Record kernel, Docker Engine, Compose, SBX client and daemon versions, image ID and revision. Run `bash install.sh`, re-login if required, reach private setup and repeat the command. Confirm no existing container, settings or data were replaced. |
| Private onboarding | Confirm the public root, `/api/setup` and `/github/callback` return 404 during and after setup. Check that external clients cannot reach 5662. Test SSH forwarding, the private token challenge and the two manifest flows with disposable resources. |
| Selection and validation | Map a team default and project override without copying IDs or editing TOML. Confirm a denied grant fails validation, restore access and retry. Verify the disposable worker disappears and no model turn occurs during setup. |
| Operations and recovery | Confirm restart, successful startup checks, closed private listener and successful authentic signed deliveries from each provider. Restart again. Verify the same mappings, state and worker identity survive. |
| Real work | With explicit allowance for model usage, delegate a small Todo issue, exercise clarification, verify a real Codex change and draft PR, CI or the intentional no-CI path, independent review and ready status. Have a human merge. Record the issue, PR, reviewed commit, final Linear state and sandbox deletion. |
| Existing installation | On a disposable copy of a backed-up manual deployment, retain the original mounts and volume, use the new image, verify direct operations startup, saved jobs and repository routing. Repeat startup with the same state. |

Resolve any failed checks and record the retest before release.

## Runtime compatibility

The Docker REST proof used Docker Sandboxes v0.57.0 revision `9d19048e5ee8fb0caeefbb564ec858260a6ce6dc` (build `49778848696.1`), from the Ubuntu 24.04 amd64 package with SHA-256 `7179415fa8229c616911689676be06fc02939f40e89c3b0d3dfdf8e85ff3b6c1`. It was temporarily extracted on an Arch Linux x86-64 host exposing KVM, with Docker Engine 29.10.1 and Compose 5.8.1. Use Docker's documented supported Linux distribution for deployment.

An unprivileged Compose container reached the authenticated local daemon and created a real mountless microVM. The local REST proof covered list, inspect, synchronous execution, asynchronous process start and cursor output, signal cancellation, binary file upload/download, stop/start with retained files, the guest's Docker Engine, and deletion. The ignored Rust lifecycle test passed against that daemon through Looma's Reqwest client. A second live test transferred a base bundle and a candidate pack through the VM, confirmed that a guest Git hook did not run, and pushed the exact imported commit to a disposable local repository. A persistent Compose probe reconnected after a daemon restart changed the socket inode. The final controller image built locally, started under Compose, opened its SQLite volume and reached the real daemon during `doctor`. Startup reached the expected credential check with no OpenAI secret installed.

## Automated checks

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo build --locked --workspace --release
(cd frontend && trunk build --locked --release)
bash -n install.sh
bash tests/install.sh
docker compose -f compose.setup.yml config --quiet
docker compose -f compose.yml config --quiet
docker compose -f compose.manual.yml config --quiet
```

The standard suite excludes the two opt-in live tests. Installer fixtures use Bash, Python 3, jq and a temporary Unix socket. The mock suite uses local TCP/Unix listeners, fake external services, temporary SQLite and Git repositories. It covers draft publication before review, exact candidate binding, CI rework on one PR, GitHub App token caching and refresh, OAuth renewal, authenticated webhook routing, delegated Todo dispatch, threaded clarification, Linear feedback, session cancellation, restart recovery and shared quota resets. A scripted stdio peer exercises App Server turn recovery and dynamic tool calls. Run it in an environment that allows local listener binds.

## Opt-in live checks

Point the tests at a disposable, signed-in local sandbox daemon.

```sh
export LOOMA_SANDBOX_TEST_SOCKET=/absolute/path/to/sandboxd.sock
cargo test --test sandbox real_local_microvm_lifecycle -- --ignored
```

The next test makes live model calls using the selected OpenAI credential in the daemon. It exercises developer writes, the progress tool, a read-only reviewer on the same checkout, and developer thread continuation after restarting the App Server and sandbox.

```sh
export LOOMA_SANDBOX_TEST_OPENAI_ID=openai
cargo test --test sandbox real_codex_threads_share_a_checkout_and_resume_after_restart -- --ignored
```

To verify the full service, use a test Linear workspace/app and a disposable GitHub repository. Delegate a Todo issue, exercise one clarification, verify the App creates a draft PR and that a required check failure returns to development without running the reviewer. Confirm new checks run on the updated draft, independent review appears on the matching commit, and Looma marks the PR ready after both gates pass. Restart the controller while waiting for the clarification and check that it retains the worker ID, resumes the requesting session and updates the existing PR. Manually merge, then verify Linear completion and worker deletion. A second canceled issue should retain its stopped worker.

Live model turns, Linear app installation and GitHub delivery require service credentials and a test destination. The publish workflow must run on GitHub to produce a GHCR release.
