# Looma specification

Looma is a single-host software factory. It turns a delegated Linear issue into one GitHub pull request through Codex development, independent Codex review, rework and CI. A human reviews and merges the PR.

## Runtime

A single Rust controller runs under Docker Compose. It reads a private `settings.toml`, uses the host Docker Sandboxes daemon over its dedicated Unix socket, and keeps SQLite and trusted bare Git repositories in the Compose volume. Docker Sandboxes runs a mountless microVM for each issue. That sandbox retains its checkout, local artifacts and Codex sessions through clarification, rework and controller restarts.

The controller authenticates as a Linear application actor and selects delegated Todo issues by configured team and optional project. Issues with unfinished blockers wait. If Looma tracks a blocker, its PR must be merged, and a blocker in the same repository must have landed on the configured base branch. Apalis limits concurrent issue deliveries and owns durable delivery, acknowledgements, worker heartbeats and retries.

## Workflow

| Phase | Behavior |
| --- | --- |
| Queued and developing | Move the issue to In Progress. Start or resume its developer session and capture a nonempty candidate with test evidence. |
| Reviewing | Move the issue to In Review. Run a read-only reviewer in a fresh Codex context for the review round. Bind the verdict to the exact candidate and base. |
| Waiting for human input | Post one question to Linear. Resume the requesting context after a direct reply from the active human assignee. |
| Publishing | Push the approved commit to the issue branch and create or update the PR against the configured base. |
| Awaiting CI | Check configured CI names against the current PR head. Failed checks return to development and independent review. Base changes require fresh review. |
| Ready for human review | Post the PR link once for the passing head and base. Continue observing the PR and its checks. |
| Blocked or cancelled | Retain the sandbox. Moving a blocked issue to Todo or restoring eligible delegation resumes work. |
| Merged | Observe the human merge in GitHub, move the issue to Done when delegated, and remove the recorded worker after Linear reports Done. |

A development session is reused across rework. Review findings and failed checks are posted in Linear and carried into the developer prompt. Agent output is parsed as typed JSON. An approval with actionable findings, or one for a different head or base, cannot authorize publication. Review and CI rework have configurable round limits.

Removing delegation or moving an issue to an inactive status stops its active turn on the next control check. The worker filesystem is retained. Manually marking an unmerged issue Done retains its worker. A completed merge is terminal for the issue.

## Persistence and boundaries

One SQLite checkpoint per issue holds workflow state, sandbox and branch identity, agent session and active process references, review evidence, pending Linear updates and the PR reference. Apalis uses the issue ID as the delivery key. Stopping the controller leaves active guest turns available for reattachment after restart. Linear polls discover Todo work and reschedule unfinished checkpoints when their prior delivery finishes. Pending Linear comments keep a stable marker so a retry can find a comment posted before a network failure or restart. Codex rate limits persist as a shared cooldown.

Linear and GitHub credentials stay in the controller. The guest receives a host-managed OpenAI credential binding and has no controller filesystem or socket mounts. Leave host SSH forwarding and shared skills disabled. The reviewer has separate session storage and read-only tool policy inside the same issue microVM.

The controller fetches the configured base over GitHub HTTPS and sends a Git bundle into the guest. It imports bounded candidate object packs with Git's strict object validation into the controller-owned bare repository. Git hooks, external diff programs and text conversion are disabled in the controller. It rejects changes to GitHub workflows and publishes only the reviewed commit through a refspec naming the issue branch. Human merging stays in GitHub.

See [README.md](README.md) for setup and database upgrades and [ACCEPTANCE.md](ACCEPTANCE.md) for runtime evidence and opt-in checks.
