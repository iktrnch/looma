# Looma

Looma works through Linear as an assignable software developer. Delegate a Todo issue to Looma and it implements the change, runs local tests and opens a draft PR. It commissions an independent Codex review when required CI passes and marks the PR ready after approval. Review findings live on GitHub. Looma reports progress and requests clarification in Linear. A human decides whether to merge.

## Deploy

### 1. Prepare the Linux host

Use an x86-64 host with hardware virtualization enabled, available `/dev/kvm`, Docker Engine and Docker Compose. Run the Docker Sandboxes daemon under a dedicated host user with access to KVM. Docker documents support for Ubuntu 24.04 and newer. Looma's prebuilt controller targets `linux/amd64`. [Install Docker Sandboxes](https://docs.docker.com/sandboxes-cli/install/)

Pin the host's `docker-sbx` package to [`v0.57.0`](https://github.com/docker/sbx-releases/releases/tag/v0.57.0), revision `9d19048e5ee8fb0caeefbb564ec858260a6ce6dc`. Looma uses the local lifecycle and file transfer APIs and runs Codex App Server over `sbx exec -i`. This was tested against the Ubuntu 24.04 amd64 release artifact. See [acceptance evidence](ACCEPTANCE.md) for the verified operations and environment.

Run the following as the user who will own the sandbox daemon.

```sh
sbx login
sbx settings set platform.allowExperimentalFeatures true
sbx settings set feature.runtime-backend true
sbx settings set ssh.agentForwardingEnabled false
sbx settings set skills.defaultMode off
sbx daemon restart
sbx daemon status --json
sbx policy init balanced
```

Complete Docker's network policy setup if it prompts you. The compatibility run used the Balanced preset. The `v0.57.0` pin exposes the public API with the experimental runtime enabled. Check the daemon's own documentation before changing the runtime version. [Docker local API setup](https://docs.docker.com/sandboxes-api/connect/) · [Docker Sandboxes host access settings](https://docs.docker.com/sandboxes-cli/configuration/settings/)

Store the Codex credential in the host daemon's secret store. Choose OpenAI OAuth for a supported ChatGPT login or enter an API key with `sbx secret set openai`. Complete any Docker kit domain approvals for the OpenAI service. If Docker reports a credential ID other than `openai`, put the ID returned by the local REST `GET /v0/secrets` in `settings.toml` under `sandbox.credential`. [Docker Codex authentication](https://docs.docker.com/sandboxes-cli/agents/codex/) · [Docker API secret bindings](https://docs.docker.com/sandboxes-api/go-sdk/secrets/)

```sh
sbx secret set openai --oauth
```

### 2. Register Looma in Linear

1. As a workspace admin, create an OAuth application named Looma in the workspace that will use it and enable **Client credentials tokens**.
2. Set `linear.client_id` and `linear.client_secret` in `settings.toml`. On startup, Looma exchanges these credentials for an app-actor token and renews it automatically.
3. Looma requests `read`, `write`, `app:assignable` and `app:mentionable`. The `write` scope enables session activity publishing. The app can initially access public teams. Configure any additional team access on the application's details page and verify that Looma appears in the assignment menu.
4. Set `linear.webhook_secret` to the Linear signing secret. Configure the app to send issue, issue comment and agent session events to `https://<your-host>/webhooks/linear`. Point an HTTPS reverse proxy at the Compose port, which defaults to `127.0.0.1:8080` on the host. `service.listen` sets the controller address and port inside the container. If you change the port, set `LOOMA_WEBHOOK_CONTAINER_PORT` to the same value. `LOOMA_WEBHOOK_HOST` and `LOOMA_WEBHOOK_PORT` set the host bind address and port. [Linear webhook setup](https://linear.app/developers/webhooks)
5. Set the workflow status names in `settings.toml` to the exact names in each configured team. Mark the completion and cancellation statuses in `terminal_states` in that order.

Client credentials create an app user for the workspace without an extra Linear seat. When you select Looma from the assignment menu, Linear sets its **delegate** and preserves the human assignee. Keep an active human assignee on the issue so Looma knows whose clarification replies to accept. [Linear application agents](https://linear.app/developers/agents) · [Client credentials](https://linear.app/developers/oauth-2-0-authentication#client-credentials-tokens)

### 3. Give the controller access to GitHub

Create a GitHub App and generate a private key. Set `github.app_id` to the numeric App ID and `github.private_key` to the absolute path of the PEM in the controller. Install the App on every configured owner or organization, select the repositories Looma will use, and set each repository's `installation_id` to the numeric ID in that installation's settings URL. A single App can have multiple installations. Installations on other owners require an App that those owners can install. [GitHub App installation authentication](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)

Grant these repository permissions.

| Permission | Access |
| --- | --- |
| Contents | Read and write |
| Pull requests | Read and write |
| Issues | Read and write for PR conversation and reactions |
| Checks | Read |
| Commit statuses | Read |
| Metadata | Read, granted automatically |

Enable the App webhook and set its payload URL to `https://<your-host>/webhooks/github`. Set the same secret in `github.webhook_secret` and route the endpoint through the HTTPS proxy used for Linear. Subscribe to **Issue comment**, **Pull request review comment**, **Pull request review**, **Pull request**, **Check run**, **Check suite**, and **Status**. Accept any updated installation permissions in GitHub. Leaving the secret empty disables GitHub webhooks. [GitHub webhook events and permissions](https://docs.github.com/en/webhooks/webhook-events-and-payloads)

Use Linear issue discussion for requirements and clarifications and GitHub PR discussion for implementation questions, code review and feedback. Linear’s agent sidebar reports workflow progress. Looma accepts instructions on managed PRs from collaborators with effective write access or higher and replies inline when the thread supports it. Changes from collaborators go through CI and independent review. Conversation that leaves the commit unchanged preserves readiness. [GitHub collaborator permissions](https://docs.github.com/en/rest/collaborators/collaborators#get-repository-permissions-for-a-user)

Configure branch protection and list the required check names under each repository's `required_checks`. CI must publish those checks for the PR head while the PR is still in draft, including on branch updates. GitHub must support draft PRs for the configured repositories. Keep a human responsible for merging. [GitHub App permissions](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app) · [GitHub Actions triggers](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow)

### 4. Start the controller

Put [`compose.yml`](compose.yml) and a private copy of [`looma.example.toml`](looma.example.toml) named `settings.toml` in the deployment directory. Fill in the Linear IDs, GitHub repositories and credentials. Omit `linear_project_id` for a team-wide mapping. The same team can have distinct project mappings or one team-wide mapping.

Compose mounts the dedicated directory containing the daemon socket at `/run/looma/sandboxes`. Use the parent directory of the `socket` path from `sbx daemon status --json`. Set `LOOMA_SANDBOX_SOCKET_DIR` in the shell or edit the bind source in `compose.yml` if it differs from the default. If the socket filename differs, update `sandbox.socket` to the corresponding container path. Compose also mounts the host `sbx` executable read-only. Set `LOOMA_SBX_BINARY` to its absolute path if it is installed outside `/usr/bin/sbx`. Native controller runs resolve `sbx` from `PATH`. The container runs with UID 1000 by default. For another daemon user, set `LOOMA_UID` to the daemon socket's numeric owner and ensure that UID can read `settings.toml`. Keep its permissions at `0600` and use a stable UID for an existing state volume.

Save the PEM as `github-app.pem` beside `compose.yml`, or set `LOOMA_GITHUB_PRIVATE_KEY` to its host path. Compose mounts it as a read-only secret at `/run/secrets/looma-github-app.pem`. Ensure the container UID can read the host file. Keep the PEM and settings out of source control.

```sh
chmod 600 settings.toml github-app.pem
docker compose up -d
docker compose logs -f looma
```

Startup validates settings and checks Linear, GitHub and the local Sandboxes API. The Compose volume keeps SQLite and the controller's bare Git repositories across container replacement. Run `docker compose run --rm looma --config /etc/looma/settings.toml doctor` to check setup without dispatching work.

Linear webhooks start eligible Todo issues and wake issue changes and clarification replies. Apalis runs issue steps from its SQLite queue, coalesces active deliveries by issue ID and enforces the configured concurrency. GitHub notifications wake the same issue deliveries. Polling continues as recovery for missed CI, revision and merge notifications. Keep both webhook endpoints reachable while Looma runs. Looma moves a merged issue to Done and cleans up its worker without requiring Linear’s GitHub status automation. For already delegated issues missing a delivery, move them into Todo to send a fresh event. Review and CI budgets are tracked per issue. Codex usage limits pause new turns until the saved cooldown expires.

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

Stop the controller and back up its Compose state volume before starting this version. Replace the old `github.token` setting with the App ID, key file path and per-repository installation IDs above. Saved PRs and branches are reused. The existing forward migration keeps the latest checkpoint per issue and removes the historical workflow audit and operator-control tables. Issues previously using `codex exec` start App Server threads on their next turn using the retained sandbox, checkout and workflow context. Old pending queue deliveries without a checkpoint are discovered again through Linear Todo. No database reset is required. Take issues out of delegation before upgrading if they were stopped only through the old operator CLI.

Remove `service.min_free_mb`, `workflow.lease_seconds` and `workflow.max_retry_backoff_seconds` from older settings if present. Active work uses Linear delegation and statuses. Legacy native checkouts remain on disk and require manual recovery before their unpublished work can be moved into a sandbox.

The [publish workflow](.github/workflows/publish.yml) builds `ghcr.io/iktrnch/looma` and tags the default branch `latest`. Its first successful run publishes the package. A package administrator must set visibility to public for anonymous pulls. Set `LOOMA_IMAGE` to use a versioned tag, an image digest or an image from another namespace. [GHCR access and visibility](https://docs.github.com/en/packages/learn-github-packages/about-permissions-for-github-packages)

### Daemon reconnection

The registered socket path is opened on reconnect. Mount the dedicated daemon directory so socket replacement inside it is visible to the controller. If the daemon itself moves that directory, update the bind source and recreate the controller. The named state volume and issue workers persist across controller replacement.

## Use Looma in Linear

- Add the desired outcome, acceptance criteria and relevant testing instructions to an issue. Give it a human assignee, delegate it to Looma, and move it to Todo when its blockers are complete.
- When Looma asks a question, reply directly to that Linear comment as the current issue assignee. Both agents receive the saved answer.
- Raise requirements in Linear and discuss implementation on the GitHub PR. The Linear agent sidebar shows progress and has a stop control.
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
