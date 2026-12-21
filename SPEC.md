# Looma specification

Looma is a single-host software factory. It turns a delegated Linear issue into one GitHub pull request through Codex development, independent Codex review, rework and CI. A human reviews and merges the PR.

## Runtime

A single Rust controller runs under Docker Compose. It reads a private `settings.toml`, uses the host Docker Sandboxes daemon over its dedicated Unix socket, and keeps SQLite and trusted bare Git repositories in the Compose volume. Docker Sandboxes runs a mountless microVM for each issue. That sandbox retains its checkout, local artifacts and Codex sessions through clarification, rework and controller restarts.

The controller authenticates as a Linear application actor and selects delegated Todo issues by configured team and optional project. Issues with unfinished blockers wait. If Looma tracks a blocker, its PR must be merged, and a blocker in the same repository must have landed on the configured base branch. Apalis limits concurrent issue deliveries and owns durable delivery, acknowledgements, worker heartbeats and retries.

## Linear bindings

The controller shares one `looma::linear::LinearClient` through `Arc`. The client owns its HTTP connection pool, app OAuth token renewal, the workspace and app user IDs, and the webhook signing secret when configured. It discovers identity through `viewer` and `organization` and checks both on renewal. Typed issue queries filter on the delegate, and issue and comment payloads preserve the human assignee or author separately. Queries, mutations and cursor handling live in the binding. [Linear GraphQL API](https://linear.app/developers/graphql), [Linear GraphQL schema](https://studio.apollographql.com/public/Linear-API/variant/current/schema/reference), [Linear OAuth](https://linear.app/developers/oauth-2-0-authentication)

The polling adapter owns clarification author checks, stable progress-comment IDs and the transition preflight. Human feedback and clarification belong on the Linear issue. Session webhooks carry context and stop requests. The client publishes thoughts, actions, completion and errors to the session so users can see progress and intervene from Linear. [Agent interaction](https://linear.app/developers/agent-interaction), [Agent signals](https://linear.app/developers/agent-signals)

The future webhook receiver can configure the signing secret with `with_webhook_secret` and call `verify_webhook` with the original request bytes and the `Linear-Signature` and `Linear-Delivery` headers. The binding authenticates the body, checks its timestamp within 60 seconds of the controller clock and verifies the workspace. It returns the typed issue, comment or session event with metadata and the exact delivery ID. Unsupported categories return an authenticated `Unsupported` event. `webhookId` identifies the configured webhook and is recorded separately. The receiver and the engine's delivery deduplication and coordination are reserved for the next integration pass. [Linear webhooks](https://linear.app/developers/webhooks)

## Codex App Server execution

The controller uses the typed binding in `looma::agent::codex`. Each issue gets a dedicated sandbox with a persistent checkout and one App Server stdio connection. The developer and reviewer share the checkout and process, with separate saved threads and a read-only reviewer policy. The controller owns all routing, review decisions and recovery. Structured output schemas constrain the developer and reviewer responses, and completion events supply the terminal turn status.

Use Docker's official Codex kit to create a mountless sandbox and launch App Server over piped standard input and output. Standard error goes to the controller's standard error. Provisioning and starting a connection are separate operations so a later controller can reuse the recorded sandbox ID.

```sh
sbx secret set openai --oauth
sbx create --name <sandbox-name> codex
sbx exec -i --no-progress <sandbox-name> codex app-server --listen stdio://
```

Docker's OpenAI OAuth proxy supplies inference credentials to the kit. The binding relies on the kit's provider configuration, including `sandboxd`, and consumes pushed rate-limit snapshots. It makes no account or rate-limit discovery calls. Linear and GitHub credentials stay in the controller. The `report_progress` dynamic tool posts a scoped comment through the controller on the current Linear issue. [Docker Codex kit](https://docs.docker.com/sandboxes-cli/agents/codex/)

The binding targets **Codex 0.179.0**. Regenerate its local schema reference with that exact version. Looma's Serde types project the fields it uses from the generated schemas. Extra fields and unrelated notifications are tolerated. The schema bundle is local generated output and is independent of compilation. [Codex App Server protocol](https://learn.chatgpt.com/docs/app-server?translationFallback=ko-KR), [Codex 0.179.0 release](https://github.com/openai/codex/releases/tag/rust-v0.179.0)

```sh
codex --version
codex app-server generate-json-schema --out ./schemas --experimental
```

`CodexAppServer::spawn` completes the initialization handshake with experimental APIs enabled. The binding correlates concurrent replies by request ID and exposes one ordered, bounded stream for typed notifications and server requests. The caller drains it concurrently with RPCs and dispatches tool calls without blocking the stream. Each call provides a single-use typed reply handle. Unsupported server requests receive a method-not-found error. An abandoned or full message stream closes the connection when delivery fails. Pending RPCs fail on disconnect. Explicit shutdown closes the pipes and reaps the subprocess while the sandbox persists.

The controller persists each thread ID before starting its first turn. On restart it resumes the thread and checks its history for the saved attempt. A completed result can be recovered before retrying an interrupted turn.

## Workflow

| Phase | Behavior |
| --- | --- |
| Queued and developing | Move the issue to In Progress. Start or resume its developer session and capture a nonempty candidate with test evidence. |
| Reviewing | Move the issue to In Review. Start or resume the issue’s independent read-only reviewer thread. Bind the verdict to the exact candidate and base. |
| Waiting for human input | Post one question to Linear. Release the Apalis worker while waiting for a direct reply from the current assignee. Resume the requesting thread and include the answer in both agents’ task context. |
| Publishing | Push the approved commit to the issue branch and create or update the PR against the configured base. |
| Awaiting CI | Check configured CI names against the current PR head. Failed checks return to development and independent review. Base changes require fresh review. |
| Ready for human review | Post the PR link once for the passing head and base. Continue observing the PR and its checks. |
| Blocked or cancelled | Retain the sandbox. Moving a blocked issue to Todo or restoring eligible delegation resumes work. |
| Merged | Observe the human merge in GitHub, move the issue to Done when delegated, and remove the recorded worker after Linear reports Done. |

Both threads are reused across rework. Review findings keep IDs across iterations. The developer reports addressed or disputed IDs, and the reviewer rechecks them. Review findings and failed checks are posted in Linear. Issue discussion and GitHub PR feedback are included in task context. Agent output is parsed as typed JSON. An approval with actionable findings, or one for a different head or base, cannot authorize publication. Review and CI rework have configurable round limits.

Removing delegation or moving an issue to an inactive status stops its active turn on the next control check. The worker filesystem is retained. Manually marking an unmerged issue Done retains its worker. A completed merge is terminal for the issue.

## Persistence and boundaries

One SQLite checkpoint per issue holds workflow state, sandbox and branch identity, agent thread and active attempt IDs, review evidence, clarifications, pending Linear updates and the PR reference. Apalis uses the issue ID as the delivery key. Saved thread history lets the next controller reconcile a completed turn or retry an interrupted turn. Linear polls discover Todo work and reschedule unfinished checkpoints when their prior delivery finishes. Pending Linear comments keep a stable marker so a retry can find a comment posted before a network failure or restart. Pushed quota snapshots suspend Codex dispatch across issues until the reported reset. The cooldown survives controller restart.

Linear and GitHub credentials stay in the controller. The guest receives a host-managed OpenAI credential binding and has no controller filesystem or socket mounts. Leave host SSH forwarding and shared skills disabled. The reviewer has a separate thread and a read-only tool policy inside the same issue microVM.

The controller fetches the configured base over GitHub HTTPS and sends a Git bundle into the guest. It imports bounded candidate object packs with Git's strict object validation into the controller-owned bare repository. Git hooks, external diff programs and text conversion are disabled in the controller. It rejects changes to GitHub workflows and publishes only the reviewed commit through a refspec naming the issue branch. Human merging stays in GitHub.

See [README.md](README.md) for setup and database upgrades and [ACCEPTANCE.md](ACCEPTANCE.md) for runtime evidence and opt-in checks.
