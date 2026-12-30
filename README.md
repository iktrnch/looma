# Looma

Looma works through Linear as an assignable software developer. Delegate a Todo issue to Looma and it implements the change, runs local tests and opens a draft PR. It commissions an independent Codex review when required CI passes and marks the PR ready after approval. Review findings live on GitHub. Looma reports progress and requests clarification in Linear. A human decides whether to merge.

## Deploy

Looma runs as one Docker Compose service. Keep three files together on the controller host.

| File | Purpose |
| --- | --- |
| [`compose.yml`](compose.yml) | Runs the controller and persists its state. |
| `settings.toml` | Holds app credentials and maps Linear issues to GitHub repositories. Start from [`looma.example.toml`](looma.example.toml). |
| `github-app.pem` | Contains the GitHub App private key. Compose mounts it read-only. |

> [!IMPORTANT]
> If Looma is already running, follow [Upgrade an existing controller](#upgrade-an-existing-controller) first. Keep your existing settings, key and state volume.

### 1. Prepare Docker Sandboxes

Use an x86-64 Linux host with hardware virtualization, `/dev/kvm`, Docker Engine and Docker Compose. The published image targets `linux/amd64`. Run the sandbox daemon as a dedicated user with KVM access.

[Install Docker Sandboxes](https://docs.docker.com/sandboxes-cli/install/) and pin `docker-sbx` to [v0.57.0](https://github.com/docker/sbx-releases/releases/tag/v0.57.0). Looma uses the experimental local API and `sbx exec -i`. See [acceptance evidence](ACCEPTANCE.md) for the tested Ubuntu 24.04 build.

Run these commands as the daemon user on a new host.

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

Check that the client and daemon both report v0.57.0. Complete the network policy prompts and approve the OpenAI domains requested by the kit. For an API key, use `sbx secret set openai` in place of the OAuth command. If the daemon assigns a different secret ID, set `sandbox.credential` to that ID. Keep the credential itself in Docker Sandboxes. [Docker Codex authentication](https://docs.docker.com/sandboxes-cli/agents/codex/) · [Local API setup](https://docs.docker.com/sandboxes-api/connect/)

### 2. Connect Linear and GitHub

Route both webhook paths through an HTTPS reverse proxy. Use `http://127.0.0.1:5661` from the host or `http://looma:5661` from a proxy on the same Compose network. Preserve the request body and signature headers.

| App | Public webhook URL | Subscribe to |
| --- | --- | --- |
| Linear | `https://<your-host>/webhooks/linear` | Issues, issue comments and agent sessions |
| GitHub | `https://<your-host>/webhooks/github` | Issue comment, pull request review comment, pull request review, pull request, check run, check suite and status |

**Linear.** As a workspace admin, create an OAuth application named Looma and enable **Client credentials tokens**. Give the app access to each target team. Looma requests `read`, `write`, `app:assignable` and `app:mentionable` and renews its own app token. Save the client ID, client secret and webhook signing secret. Verify that Looma appears in the assignment menu. [Linear agents](https://linear.app/developers/agents) · [Client credentials](https://linear.app/developers/oauth-2-0-authentication#client-credentials-tokens) · [Webhooks](https://linear.app/developers/webhooks)

**GitHub.** Create a GitHub App, choose a webhook secret and generate a private key. Save the key as `github-app.pem`. Grant **read and write** access to Contents, Pull requests and Issues. Grant **read** access to Checks and Commit statuses. GitHub grants Metadata read access automatically. Install the app on each target owner and select the repositories. Record the numeric App ID and the installation ID from each installation's settings URL. [App permissions](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app) · [Installations](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)

### 3. Configure the controller

Copy the example once and restrict both files to the controller user.

```sh
cp -n looma.example.toml settings.toml
chmod 600 settings.toml github-app.pem
```

Fill in `settings.toml`. Keep both private files out of source control.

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

- Add one `[[repositories]]` entry per mapping. Omit `linear_project_id` only if Looma should handle the entire team. A team can have one team-wide mapping or several distinct project mappings.
- Set `required_checks` to the exact GitHub check names. Enable draft PRs and configure CI to publish those checks on each draft PR head. Configure branch protection and leave merging to a human.
- The Linear webhook secret is required. Leaving the GitHub webhook secret empty disables GitHub notifications, including PR discussion events. Polling still checks tracked PRs for changes.

### 4. Start Looma

Use an image built from the same version as your Compose file. To deploy from a checkout before publication, run `docker build -t looma:local .` and set `LOOMA_IMAGE=looma:local` in `.env`.

```sh
docker compose up -d
docker compose logs -f looma
```

Every startup runs the `doctor` checks before opening port 5661 or processing issues. Looma checks its configuration, database, sandbox daemon and credential, Linear mappings and GitHub access. A failed check exits the controller. Compose retries under its `unless-stopped` policy. Look for `Listening for webhooks` in the logs.

To check the deployment separately without dispatching work, run `docker compose run --rm looma doctor`. This command opens the state database and can apply migrations.

Delegate a Todo issue with a human assignee to Looma. Verify that it starts a Linear session. If an eligible issue missed its initial webhook, move it out of Todo and back into Todo.

### Optional settings

Only set values that differ from these defaults. Restart Looma after changing settings. Recreate the container after changing Compose mounts or environment variables.

| Setting | Default |
| --- | --- |
| `linear.todo_state`, `development_state`, `review_state`, `blocked_state` | `Todo`, `In Progress`, `In Review`, `Blocked` |
| `linear.terminal_states` | `["Done", "Canceled"]`, in completion and cancellation order |
| Repository `key`, `base_branch` | The name after `/` in `github_repo`, and `main` |
| `github.private_key` | `/run/secrets/looma-github-app.pem` |
| `sandbox.socket`, `sandbox.credential` | `/run/looma/sandboxes/sandboxd.sock`, `openai` |
| `service.listen`, `service.max_concurrent_issues` | `0.0.0.0:5661`, `2` |
| `service.poll_interval_seconds` | `30` seconds for recovery of tracked jobs and the fallback delay for API rate limits |
| `workflow.max_review_rounds`, `max_ci_rework_rounds`, `max_transient_retries` | `5`, `3`, `3` |

Status names must match every configured Linear team exactly. Give repositories with the same name distinct `key` values. Keep each key stable across upgrades and repository renames to preserve saved work.

For example, to override just the sandbox credential ID and the review status, edit the existing `[linear]` section and add a `[sandbox]` section.

```toml
[linear]
# Keep the existing credentials here.
review_state = "Code Review"

[sandbox]
credential = "my-openai-credential-id"
```

### Host overrides

Set these in the deployment directory's `.env` or the shell used to run Compose.

| Variable | When to set it |
| --- | --- |
| `LOOMA_UID` | The daemon socket owner differs from UID 1000. Use its numeric UID and give it read access to the settings and PEM. Keep the UID stable for the state volume. |
| `LOOMA_SANDBOX_SOCKET_DIR` | The socket directory from `sbx daemon status --json` differs from `$HOME/.local/state/sandboxes/sandboxes/sandboxd`. Mount the directory so Looma can reconnect after socket replacement. If the filename differs, also set `sandbox.socket` to the container path. |
| `LOOMA_SBX_BINARY` | The host executable is outside `/usr/bin/sbx`. Use its absolute path. |
| `LOOMA_GITHUB_PRIVATE_KEY` | The host key is outside `./github-app.pem`. The container path stays the same. |
| `LOOMA_WEBHOOK_HOST`, `LOOMA_WEBHOOK_PORT` | The proxy needs a different host binding from `127.0.0.1:5661`. If you override the internal listener port, match it with `LOOMA_WEBHOOK_CONTAINER_PORT`. |
| `LOOMA_IMAGE` | Use a versioned tag, digest or local image in place of `ghcr.io/iktrnch/looma:latest`. |

### Add repository mixins

To add tools to a repository's issue sandboxes, publish a Docker Sandbox v3 mixin to a registry the daemon can pull from. For example, run this from the Looma checkout with a Docker Hub namespace you can push to. [Docker mixin publishing guide](https://docs.docker.com/sandboxes/kits/author/tool-mixins/)

```sh
docker login
docker buildx build ./kits/rust -f ./kits/rust/rust.yaml \
  -t docker.io/your-namespace/rust-mixin:1.0.0 --push
```

Add the published tag or digest under the matching `[[repositories]]` entry in `settings.toml`.

```toml
mixins = ["docker.io/your-namespace/rust-mixin:1.0.0"]
```

Omit `mixins` to use the pinned Codex workload alone. Docker resolves the mixins and runs their lifecycle hooks. Use published references for Looma because the `v0.57.0` REST API could not resolve locally cached `sbx-kit-src:` tags. Restart Looma after editing settings. The new list applies only when a sandbox is created, and existing issue sandboxes keep their original mixins. [Docker sandbox kit usage](https://docs.docker.com/sandboxes-cli/use-kits/)

### Upgrade an existing controller

1. Stop the controller and back up the `looma-state` volume before running `doctor` or starting the new image. This volume holds SQLite and bare Git repositories. Keep the same Compose project name.
2. Update `compose.yml` and the image together. Remove the old `service.listen` entry to use port 5661 and update your reverse proxy. Clear old `LOOMA_WEBHOOK_PORT` and `LOOMA_WEBHOOK_CONTAINER_PORT` overrides unless you need them.
3. Keep any repository `key` that differs from the repository name. Leave custom statuses, credentials, models, mixins and limits in place. Values that match the defaults can be omitted.
4. Run `docker compose pull`, then `docker compose up -d` and check the logs.

The SQLite delivery queue starts empty on the first upgrade from Apalis. Looma keeps existing checkpoints and reconciles eligible work at startup. Outstanding Apalis deliveries are not imported. Trigger a fresh Linear event for pending issues without a checkpoint.

For older token-based installs, replace `github.token` with the GitHub App configuration above. Saved PRs and branches are reused. The existing forward migration keeps the latest checkpoint per issue and removes the historical workflow audit and operator-control tables. Issues previously using `codex exec` start App Server threads on their next turn using the retained sandbox, checkout and workflow context. No database reset is required. Take issues out of delegation before upgrading if they were stopped only through the old operator CLI.

Remove `service.min_free_mb`, `workflow.lease_seconds` and `workflow.max_retry_backoff_seconds` from older settings if present. Active work uses Linear delegation and statuses. Legacy native checkouts remain on disk and require manual recovery before their unpublished work can be moved into a sandbox.

The [publish workflow](.github/workflows/publish.yml) runs on version tags or manual dispatch. If you build locally, rebuild the image and skip the pull.

## Use Looma in Linear

- Add the desired outcome, acceptance criteria and relevant testing instructions to an issue. Give it a human assignee, delegate it to Looma, and move it to Todo when its blockers are complete.
- When Looma asks a question, reply directly to that Linear comment as the current issue assignee. Both agents receive the saved answer.
- Raise requirements in Linear and discuss implementation on the GitHub PR. The Linear agent sidebar shows progress and has a stop control.
- Collaborators with write access or higher can give instructions on managed PRs. Looma replies inline where possible and runs changed code through CI and independent review.
- Review and merge the PR linked from Linear in GitHub. Looma reuses the issue's sandbox, branch and PR for rework.
- Move the issue to Canceled or remove its Looma delegation to stop execution and retain its work. A completed issue with a confirmed merged PR is eligible for automatic sandbox deletion. A manually completed issue with no merged PR retains its work.

Only Looma's controller can access the host management socket and its Linear/GitHub credentials. Workers keep their checkouts, package installations, artifacts and Codex sessions on their microVMs. Each active issue has one App Server process with separate developer and read-only reviewer threads. The controller resumes saved thread IDs after a process restart. The optional `[codex]` model and reasoning effort provide defaults for both roles. Override them in `[codex.developer]` and `[codex.reviewer]`.

## Develop and verify

```sh
cargo fmt --all
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

See [SPEC.md](SPEC.md) for workflow invariants and [ACCEPTANCE.md](ACCEPTANCE.md) for the local runtime test and remaining live acceptance checks.
