# Looma specification

Looma is a single-host software factory. It turns a delegated Linear issue into one GitHub pull request through Codex development, independent Codex review, rework and CI. A human reviews and merges the PR.

## Runtime

A single Rust controller runs under Docker Compose. It reads a private `settings.toml`, uses the host Docker Sandboxes daemon over its dedicated Unix socket, and keeps SQLite and trusted bare Git repositories in the Compose volume. Docker Sandboxes runs a mountless microVM for each issue. That sandbox retains its checkout, local artifacts and Codex sessions through clarification, rework and controller restarts.

The controller authenticates as a Linear application actor. Issue and agent-session webhooks wake work in the configured team and project scope. Delegation starts or resumes issues in the configured queue, development or review states. Delegation in Backlog waits for a move into the configured queue state. Issues with unfinished blockers show an ephemeral waiting activity. If Looma tracks a blocker, its PR must be merged, and a blocker in the same repository must have landed on the configured base branch. Apalis limits concurrent issue deliveries and owns durable delivery, acknowledgements, worker heartbeats and retries.

## Linear bindings

The controller shares one `looma::linear::LinearClient` through `Arc`. The client owns its HTTP connection pool, app OAuth token renewal, the workspace and app user IDs, and the webhook signing secret when configured. The app requests `read`, `write`, `app:assignable` and `app:mentionable` with the client-credentials grant. It discovers identity through `viewer` and `organization` and checks both on renewal. Typed issue queries filter on the delegate, and issue and comment payloads preserve the human assignee or author separately. Queries, mutations and cursor handling live in the binding. [Linear GraphQL API](https://linear.app/developers/graphql), [Linear GraphQL schema](https://studio.apollographql.com/public/Linear-API/variant/current/schema/reference), [Linear OAuth](https://linear.app/developers/oauth-2-0-authentication)

The engine routes authenticated webhooks into its existing Apalis issue deliveries. It coalesces pending wakeups by issue and uses authoritative GraphQL reads before acting on a changed issue. The Linear client classifies verified events, filters app-authored comments and checks thread ownership, reply authors and status preconditions. The engine decides whether each notification should affect a job. Clarification stays in the Linear issue thread. Human issue comments and sidebar prompts feed the same developer workflow. The Linear client verifies sidebar activity ownership and the engine accepts sidebar prompts from the current assignee of a delegated, actionable issue. The client stores session associations in SQLite even before a workflow checkpoint exists, and restores them at startup. The engine owns cancellation. Session creation is acknowledged before the session receives workflow progress. A failed acknowledgement or association write returns 503 so Linear can retry the webhook. Ephemeral actions and thoughts show the current execution step and concise Codex progress. Permanent activities mark milestones, use an elicitation to direct the assignee to a clarification thread on the issue, and close the session with a response or error. Routine PR and CI polling leaves completed sessions alone. [Agent interaction](https://linear.app/developers/agent-interaction), [Agent signals](https://linear.app/developers/agent-signals)

The Axum server defaults to `0.0.0.0:8080` and accepts `POST /webhooks/linear`. The handler passes the original body bytes and the `Linear-Signature` and `Linear-Delivery` headers to the typed binding. Verification checks the signature, timestamp within 60 seconds and workspace. Invalid requests receive an empty 404. The handler acknowledges supported events with an empty 200 once it submits them to the engine, and gives unsupported authenticated events the same 200. A full handoff returns 503. The webhook handoff is in memory. Accepted session associations are durable before the webhook returns success. [Linear webhooks](https://linear.app/developers/webhooks)

## Codex App Server execution

The controller uses the typed binding in `looma::agent::codex`. Each issue gets a dedicated sandbox with a persistent checkout and one App Server stdio connection. The developer and reviewer share the checkout and process, with separate saved threads and a read-only reviewer policy. The controller owns all routing, review decisions and recovery. Structured output schemas constrain the developer and reviewer responses, and completion events supply the terminal turn status.

Use Docker's pinned official Codex kit to create a mountless sandbox and launch App Server over piped standard input and output. Standard error goes to the controller's standard error. Provisioning and starting a connection are separate operations so a later controller can reuse the recorded sandbox ID.

Each repository can list published OCI mixin references in `mixins`, which defaults to an empty list. On creation Looma appends them as `{ "ref": "…" }` entries in `POST /v0/sandboxes` alongside the pinned Codex kit and its existing OpenAI credential binding. Docker resolves and composes the kits and runs their lifecycle hooks. Mixins are applied only at creation. Looma reuses existing issue sandboxes regardless of changes to the list. [Sandbox creation schema](https://docs.docker.com/reference/api/sandboxes/latest/schemas/SandboxCreateRequest/)

```sh
sbx secret set openai --oauth
sbx create --name <sandbox-name> codex
sbx exec -i --no-progress <sandbox-name> codex app-server --listen stdio://
```

Docker's OpenAI OAuth proxy supplies inference credentials to the kit. The binding relies on the kit's provider configuration, including `sandboxd`, and consumes pushed rate-limit snapshots. It makes no account or rate-limit discovery calls. Linear and GitHub credentials stay in the controller. The `report_progress` dynamic tool publishes a best-effort activity to the current Linear session. Issue comments carry clarification questions, review findings and significant outcomes. [Docker Codex kit](https://docs.docker.com/sandboxes-cli/agents/codex/)

The binding targets **Codex 0.179.0**. Regenerate its local schema reference with that exact version. Looma's Serde types project the fields it uses from the generated schemas. Extra fields and unrelated notifications are tolerated. The schema bundle is local generated output and is independent of compilation. [Codex App Server protocol](https://learn.chatgpt.com/docs/app-server?translationFallback=ko-KR), [Codex 0.179.0 release](https://github.com/openai/codex/releases/tag/rust-v0.179.0)

```sh
codex --version
codex app-server generate-json-schema --out ./schemas --experimental
```

`CodexAppServer::spawn` completes the initialization handshake with experimental APIs enabled. The binding correlates concurrent replies by request ID and exposes one ordered, bounded stream for typed notifications and server requests. The caller drains it concurrently with RPCs and dispatches tool calls without blocking the stream. Each call provides a single-use typed reply handle. Unsupported server requests receive a method-not-found error. An abandoned or full message stream closes the connection when delivery fails. Pending RPCs fail on disconnect. Explicit shutdown closes the pipes and reaps the subprocess while the sandbox persists.

The controller persists each thread ID before starting its first turn. On restart it resumes the thread and checks its history for the saved attempt. A completed result can be recovered before retrying an interrupted turn. Sidebar input can steer an active developer turn using its thread and turn IDs. Input that misses the turn, arrives during independent review, or arrives while awaiting CI or human review enters the next developer turn on the retained thread. The developer and reviewer receive accepted sidebar input as task context.

## Workflow

| Phase | Behavior |
| --- | --- |
| Queued and developing | Move the issue to In Progress. Start or resume its developer session and capture a nonempty candidate with test evidence. |
| Reviewing | Start or resume the independent read-only reviewer thread. Bind the verdict to the exact candidate and base. |
| Waiting for human input | Post one question to Linear. Release the Apalis worker until a webhook reports a reply in that thread from the current assignee. React to the accepted reply with 👍 when possible, announce resumption, and resume the requesting thread. Both agents receive the answer in their task context. |
| Publishing | Push the approved commit, create or update the PR against the configured base, then move the issue to In Review. |
| Awaiting CI | Check configured CI names against the current PR head. Failed checks return to development and independent review. Base changes require fresh review. |
| Ready for human review | Post the PR link for each completed review cycle and publish a terminal Linear response. Retry failed session activity delivery through the pending readiness notice. Continue observing the PR and its checks and retain the sandbox and both Codex threads for feedback. |
| Blocked or cancelled | Retain the sandbox. Moving a blocked issue to Todo or restoring eligible delegation resumes work. |
| Merged | Observe the human merge in GitHub, move the issue to Done when delegated, and remove the recorded worker after Linear reports Done. |

Both threads are reused across rework. Review findings keep IDs across iterations. The developer reports addressed or disputed IDs, and the reviewer rechecks them. Review findings and failed checks are posted in Linear. Replies to review findings enter developer context and receive a 👍 when accepted. Human feedback starts a fresh independent review cycle before publication. The developer and reviewer receive Linear issue discussion and saved clarifications as task context. Agent output is parsed as typed JSON. An approval with actionable findings, or one for a different head or base, cannot authorize publication. Review and CI rework have configurable round limits.

Delegation removal, inactive status and Linear session stop requests interrupt active turns. To resume after a session stop, move the delegated issue to the configured queue state. Looma confirms cancellation with a terminal response and reports blocked jobs with a terminal error. Both use the existing pending notice when recorded as workflow outcomes. The worker filesystem is retained. Manually marking an unmerged issue Done retains its worker. A completed merge is terminal for the issue.

## Persistence and boundaries

The `engine` module owns workflow decisions, scheduling and checkpoints. It uses `git` for workspace provisioning and synchronization, candidate capture and commits, branch publication, and pull request and CI observations. `git::github` owns GitHub API authentication, pull request identity and check interpretation. The engine checkpoints publication before pushing and checks that the Linear issue is still actionable between the push and the pull request write. It decides when a candidate needs fresh review, when CI results require rework and when a pull request is ready for human review. The `agent` module runs Codex and manages its sessions. The `linear` module owns Linear API access and webhook handling.

One SQLite checkpoint per issue holds workflow state, sandbox and branch identity, agent thread and active attempt IDs, review evidence, clarifications, pending Linear updates and the PR reference. Apalis uses the issue ID as the delivery key. Saved thread history lets the next controller reconcile a completed turn or retry an interrupted turn. Linear webhooks discover work and wake issue changes and replies. Internal scheduling continues unfinished checkpoints and monitors GitHub CI, PR state and merges. Those timers use the saved Linear issue state until a webhook or a specific workflow action calls for a fresh read. Pending Linear comments keep a stable marker so a retry can find a comment posted before a network failure or restart. Pushed quota snapshots suspend Codex dispatch across issues until the reported reset. The cooldown survives controller restart.

Linear and GitHub credentials stay in the controller. The guest receives a host-managed OpenAI credential binding and has no controller filesystem or socket mounts. Leave host SSH forwarding and shared skills disabled. The reviewer has a separate thread and a read-only tool policy inside the same issue microVM.

The controller fetches the configured base over GitHub HTTPS and sends a Git bundle into the guest. It imports bounded candidate object packs with Git's strict object validation into the controller-owned bare repository. Git hooks, external diff programs and text conversion are disabled in the controller. It rejects changes to GitHub workflows and publishes only the reviewed commit through a refspec naming the issue branch. Human merging stays in GitHub.

See [README.md](README.md) for setup and database upgrades and [ACCEPTANCE.md](ACCEPTANCE.md) for runtime evidence and opt-in checks.
