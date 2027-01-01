<h1 align="center">Looma</h1>

<p align="center"><strong>A ten-minute fix shouldn’t cost you an afternoon.</strong></p>

<p align="center">
  <a href="#deploy">Deploy with Docker</a> ·
  <a href="#your-first-issue">Try an issue</a> ·
  <a href="#configuration">Configuration</a> ·
  <a href="SPEC.md">How it works</a>
</p>

Every trip back to a failed check or a review thread pulls you out of your next task. Delegate an issue in Linear and Looma uses Codex to write the fix, run tests and work through feedback on a single GitHub pull request. **You decide when to merge.**

| Where you work | What happens there |
| --- | --- |
| **Linear** | Describe the outcome once. Looma posts progress and asks the assignee about missing requirements in the issue thread. |
| **GitHub** | Follow the draft PR, leave feedback and see the fixes on the same branch. Once CI passes, a separate read-only Codex reviewer checks the change before Looma marks it ready. |
| **Your host** | Each issue gets its own Docker Sandbox microVM. Its checkout and Codex sessions survive controller restarts, so work can pick up where it left off. |

## Deploy

For a new installation, use the [guided setup](docs/onboarding.md). It pulls the published latest image. The manual Compose workflow below uses `ghcr.io/iktrnch/looma:latest` by default. Docker Sandboxes runs on the host.

**Before you start**, you’ll need a Linux x86-64 host with hardware virtualization, access to `/dev/kvm`, Docker Engine and Compose. You’ll also need an HTTPS endpoint for webhooks and permission to register apps in Linear and GitHub.

### Guided setup

On an Ubuntu x86-64 host with KVM, download the [release installer](https://github.com/iktrnch/looma/releases/latest/download/install.sh) into a private installation directory and run `bash install.sh` as a non-root user. Reserve at least 10 GiB on both the home and Docker filesystems. The installer uses Ubuntu packages for missing Docker dependencies and checks the pinned SBX package digest. It explicitly pulls `ghcr.io/iktrnch/looma:latest` before creating a container. A failed pull stops installation. Log out and back in after group changes, then repeat the command.

The installer detects Docker sign-in and network-policy status and starts authentication only when needed. Keep remote setup private with `ssh -L 5662:127.0.0.1:5662 USER@HOST`. Open `http://127.0.0.1:5662` and read the token privately with `docker compose exec looma cat /var/lib/looma/setup/setup-token`. Do not publish this port. Existing installations should follow the upgrade instructions.

Follow the [wizard walkthrough](docs/onboarding.md#connect-the-apps) through restart. Skip the manual setup below when using the wizard.

## Manual deployment

### 1. Prepare the host

[Install Docker Sandboxes](https://docs.docker.com/sandboxes-cli/install/) and pin `docker-sbx` to [v0.57.0](https://github.com/docker/sbx-releases/releases/tag/v0.57.0). Looma uses the experimental local API and `sbx exec -i`. Run the following as a dedicated user with KVM access on a fresh host.

```sh
sbx login
sbx settings set platform.allowExperimentalFeatures true
sbx settings set feature.runtime-backend true
sbx settings set ssh.agentForwardingEnabled false
sbx settings set skills.defaultMode off
sbx daemon restart
sbx daemon status --json
sbx policy init balanced
sbx secret set openai --oauth
```

Check that both client and daemon report v0.57.0. Complete Docker’s network policy prompts and approve the OpenAI domains requested by the kit. To use an API key, replace the last command with `sbx secret set openai`. Keep that credential in [Docker Sandboxes](https://docs.docker.com/sandboxes-cli/agents/codex/).

### 2. Get the deployment files

In a new, private directory, fetch [`compose.manual.yml`](compose.manual.yml) and [`looma.example.toml`](looma.example.toml). Run the remaining commands from that directory.

```sh
curl -fsSLO https://raw.githubusercontent.com/iktrnch/looma/main/compose.manual.yml
curl -fsSLO https://raw.githubusercontent.com/iktrnch/looma/main/looma.example.toml
cp -n looma.example.toml settings.toml
chmod 600 settings.toml
```

### 3. Connect Linear and GitHub

Follow the [Cloudflare Tunnel or Caddy guide](docs/webhooks.md). Forward both paths below through your HTTPS proxy to `http://127.0.0.1:5661`. A proxy on the same Compose network can use `http://looma:5661`. Preserve the request body and signature headers.

| App | Public webhook URL | Events |
| --- | --- | --- |
| Linear | `https://<your-host>/webhooks/linear` | Issues, issue comments, agent sessions |
| GitHub | `https://<your-host>/webhooks/github` | Issue comment, pull request, pull request review, pull request review comment, check run, check suite, status |

**[Linear OAuth app](https://linear.app/developers/agents)**

1. As a workspace admin, create an app named Looma and enable [client credentials tokens](https://linear.app/developers/oauth-2-0-authentication#client-credentials-tokens).
2. Give the app access to the teams you want it to work with. Looma requests `read`, `write`, `app:assignable` and `app:mentionable`.
3. Configure the [webhook](https://linear.app/developers/webhooks) above. Save the client ID, client secret and webhook signing secret.

**[GitHub App](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app)**

1. Create an app, set the webhook URL and choose a webhook secret. Grant **read and write** access to Contents, Issues and Pull requests, plus **read** access to Checks and Commit statuses.
2. Install the app on the repositories you want Looma to work on. Record the numeric **App ID** and the **installation ID** from each installation’s settings URL.
3. Generate a private key. Save it as `github-app.pem` beside `compose.manual.yml` and run `chmod 600 github-app.pem`. Compose mounts it read-only.

### 4. Map a Linear project to a repository

Edit `settings.toml` with your own credentials, IDs and check names. Keep this file and the PEM out of source control.

```toml
[linear]
client_id = "REPLACE_WITH_LINEAR_CLIENT_ID"
client_secret = "REPLACE_WITH_LINEAR_CLIENT_SECRET"
webhook_secret = "REPLACE_WITH_LINEAR_SIGNING_SECRET"

[github]
app_id = 123456
webhook_secret = "REPLACE_WITH_GITHUB_WEBHOOK_SECRET"

[[repositories]]
linear_team_id = "REPLACE_WITH_LINEAR_TEAM_ID"
linear_project_id = "REPLACE_WITH_LINEAR_PROJECT_ID"
github_repo = "your-org/your-repository"
installation_id = 12345678
required_checks = ["test"]
```

> [!IMPORTANT]
> For a repository without CI, set `required_checks = []`. Looma still verifies mergeability, requires independent review and waits for a human to merge. Otherwise, use the exact check names GitHub reports for each **draft** PR commit. If CI only runs when a PR is ready for review, Looma will wait for a check that never starts. Enable draft PRs and configure branch protection before delegating work.

Looma expects `main` and the Linear statuses **Todo**, **In Progress**, **In Review**, **Blocked**, **Done** and **Canceled**. If your workflow differs, [override those values](#configuration) before starting. Check the host overrides there too if your daemon user has a UID other than 1000.

### 5. Start Looma

```sh
docker compose -f compose.manual.yml pull
docker compose -f compose.manual.yml up -d
docker compose -f compose.manual.yml logs -f looma
```

Look for **Listening for webhooks**. Every startup checks the configuration, database, sandbox daemon, OpenAI credential, Linear mappings and GitHub access before accepting work. A failed check exits the controller.

> [!TIP]
> Run `docker compose -f compose.manual.yml run --rm looma doctor` to diagnose startup without dispatching work. It can apply database migrations. If you’re upgrading, [back up your state first](#upgrades).

## Your first issue

Pick a small bug and describe how to verify the fix. Here’s a sample issue for a search page.

> **Keep the search query when moving between pages**
>
> Search for “invoice” and open page two. The results currently reset to all documents. Keep the query in the URL, preserve it when navigating back and add a regression test.

1. **Delegate in Linear.** Keep a human assignee, delegate to Looma and move the issue to **Todo** once its blockers are complete. Follow progress in the agent sidebar.
2. **Answer in context.** The assignee can reply directly to clarification comments in Linear. Collaborators with write access can request code changes on the GitHub PR.
3. **Review and merge.** Check the diff, CI results and reviewer findings. A new commit goes through CI and review again. When you merge, Looma moves the issue to **Done** and cleans up its sandbox.

To stop work and retain the checkout, remove the delegation or move the issue to **Canceled**. If an eligible issue missed its initial webhook, move it out of **Todo** and back in.

## Configuration

<details>
<summary><strong>Repositories, branches and Linear statuses</strong></summary>

Add one `[[repositories]]` entry per mapping. Omit `linear_project_id` to cover an entire team. A project mapping takes precedence over the team default. Projectless issues use the default. Looma asks for clarification if neither applies.

The repository `key` defaults to the name after `/` in `github_repo`. Set distinct keys for repositories with the same name. Preserve existing keys when renaming repositories so Looma can find saved work.

Override only the fields that differ. Add these lines to the corresponding sections in `settings.toml`. Status names must match every mapped team exactly.

```toml
[linear]
todo_state = "Todo"
development_state = "In Progress"
review_state = "In Review"
blocked_state = "Blocked"
terminal_states = ["Done", "Canceled"] # Completed first, canceled second.

[[repositories]]
base_branch = "main"
```

The Linear signing secret is required. An empty `github.webhook_secret` disables GitHub notifications, including PR discussion events. Looma still checks tracked PRs for missed CI and merge updates.

</details>

<details>
<summary><strong>Credentials, concurrency and review limits</strong></summary>

| Setting | Default |
| --- | --- |
| `github.private_key` | `/run/secrets/looma-github-app.pem` |
| `sandbox.socket` | `/run/looma/sandboxes/sandboxd.sock` |
| `sandbox.credential` | `openai` — discover the unique global OpenAI credential, or specify a secret ID to disambiguate |
| `service.listen` | `0.0.0.0:5661` |
| `service.max_concurrent_issues` | `2` |
| `service.poll_interval_seconds` | `30` for recovery of tracked jobs and the fallback delay for API rate limits |
| `workflow.max_review_rounds` | `5` |
| `workflow.max_ci_rework_rounds` | `3` |
| `workflow.max_transient_retries` | `3` |

Set `model` and `reasoning_effort` under `[codex]` to apply them to both roles. Override either field in `[codex.developer]` or `[codex.reviewer]`.

</details>

<details>
<summary><strong>Host paths, networking and image tags</strong></summary>

Set these in the deployment directory’s `.env` or the shell running Compose. Recreate the container with `docker compose -f compose.manual.yml up -d --force-recreate` after changing mounts or settings.

| Variable | When to set it |
| --- | --- |
| `LOOMA_UID` | The daemon socket owner differs from UID 1000. Give that UID read access to both private files and keep it stable for the state volume. |
| `LOOMA_SANDBOX_SOCKET_DIR` | The socket directory from `sbx daemon status --json` differs from `$HOME/.local/state/sandboxes/sandboxes/sandboxd`. Mount the directory so socket replacement remains visible. If the filename differs, also update `sandbox.socket` inside the container. |
| `LOOMA_SBX_BINARY` | The host executable is outside `/usr/bin/sbx`. Use its absolute path. |
| `LOOMA_GITHUB_PRIVATE_KEY` | The host PEM is outside `./github-app.pem`. The container path stays the same. |
| `LOOMA_WEBHOOK_HOST`, `LOOMA_WEBHOOK_PORT` | The proxy needs a different host binding from `127.0.0.1:5661`. |
| `LOOMA_WEBHOOK_CONTAINER_PORT` | You changed the port in `service.listen`. Match that port here. |
| `LOOMA_IMAGE` | Pin a version or digest instead of pulling `ghcr.io/iktrnch/looma:latest`. |

</details>

<details>
<summary><strong>Extra tools for a repository</strong></summary>

Add published [Docker Sandbox v3 mixins](https://docs.docker.com/sandboxes/kits/author/tool-mixins/) under the matching `[[repositories]]` entry. For example, to publish the [Rust mixin](kits/rust) from a Looma checkout, replace `your-namespace` with a Docker Hub namespace you can push to.

```sh
docker login
docker buildx build ./kits/rust -f ./kits/rust/rust.yaml \
  -t docker.io/your-namespace/rust-mixin:1.0.0 --push
```

```toml
mixins = ["docker.io/your-namespace/rust-mixin:1.0.0"]
```

Use a registry tag or digest the daemon can pull. The pinned runtime cannot resolve local `sbx-kit-src:` tags through its REST API. Restart Looma after editing settings. Only new sandboxes receive the tools.

</details>

## Upgrades

For a guided installation, use the [managed upgrade and recovery instructions](docs/onboarding.md#recovery-and-upgrades). The following steps apply to manual deployments.

1. Stop Looma with `docker compose -f compose.manual.yml stop looma`. Back up the `looma-state` volume containing SQLite and the bare Git repositories before running the new image or its `doctor` command.
2. Update [`compose.manual.yml`](compose.manual.yml) and the image together. Keep the Compose project name, state volume, repository keys and private files.
3. Run `docker compose -f compose.manual.yml pull && docker compose -f compose.manual.yml up -d` and check `docker compose -f compose.manual.yml logs -f looma`.

<details>
<summary><strong>Migrating an older installation</strong></summary>

- **Listener.** Remove the old `service.listen` value and outdated port overrides to use 5661. Update your proxy to match.
- **Apalis.** The SQLite queue starts empty. Looma reconciles saved checkpoints on startup. Trigger a fresh Linear event for pending issues without a checkpoint.
- **GitHub tokens.** Replace `github.token` with the GitHub App credentials and per-repository installation IDs. Saved branches and PRs are reused.
- **Legacy workflow.** Remove `service.min_free_mb`, `workflow.lease_seconds` and `workflow.max_retry_backoff_seconds`. Remove delegation before upgrading issues stopped only through the old operator CLI. Migration keeps the latest checkpoint per issue and removes the old audit and operator-control tables.
- **Older workers.** Issues previously using `codex exec` start App Server threads on their next turn with the retained sandbox and checkout. Recover unpublished work in legacy native checkouts manually.

</details>

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo build --locked --release
```

CI runs lint, tests and the release build in parallel on pull requests, merge groups and pushes to `main`. Each job restores its own Rust dependency cache. Only `main` saves caches. The `test` check requires all three Rust jobs and the onboarding image job to pass. Onboarding checks installer fixtures and both Compose files, builds the locked WASM frontend inside the actual image, then tests private setup startup, authentication, assets and restart without provider credentials or an SBX daemon. Release publishing repeats the same image smoke test.

To publish a controller image, update the package version in `Cargo.toml` and `Cargo.lock`, commit both files and push a matching tag such as `v0.2.10`. The release workflow checks the tag, runs CI on that commit and verifies the packaged binary with `--version`. It publishes the same Linux x86-64 image to `ghcr.io/iktrnch/looma` under `v0.2.10`, `0.2.10`, `sha-<short commit>` and `latest`. Each successful release moves `latest`, including releases from older commits.

[Workflow specification](SPEC.md) · [Scheduling](docs/scheduling.md) · [Runtime compatibility and live tests](ACCEPTANCE.md)
