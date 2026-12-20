# Looma specification

Looma is a self-hosted software developer for Linear issues. A single controller runs development, independent review, rework, GitHub publication and CI in that order. Human approval and merge happen through GitHub. Linear is the channel for progress, questions, cancellation and requests for further work.

## Deployment

The controller runs as a conventional, unprivileged Docker Compose service on a Linux host. Its state volume contains SQLite and controller-owned bare Git repositories. The operator supplies `compose.yml` and a read-only `settings.toml` to the published controller image. The controller has no host Docker Engine socket and needs no devices or access to KVM.

The host runs Docker Sandboxes directly. Looma uses its local REST API over the daemon's Unix socket. Docker Sandboxes creates microVM-backed issue workers, each with a private filesystem and Docker Engine. The controller checks the daemon's advertised features before starting. The compatibility pin and host configuration are in the [README](README.md). The worker has no host workspace mounts. The controller bind-mounts the dedicated sandboxd directory read-only so it can reconnect to a replacement socket without remounting that directory.

## Identity and work selection

The controller obtains a Linear OAuth client-credentials token for its application actor. It verifies the app user via `viewer`, uses the stable viewer ID to select delegations, and obtains a new token before the current one expires or after unauthorized responses. Application registration and actor scopes are documented in the README. The human assignee remains the issue owner.

An issue is eligible when it is delegated to Looma, in the configured Todo status, belongs to a configured team/project mapping, and has no unfinished execution. Blocking issues must be completed. For a dependency with a Looma job, its PR must also be merged. If the jobs share a repository, the merged commit must be available on the dependent issue's base branch. A team-wide mapping is exclusive of project-specific mappings for that team. Looma uses Linear priority, creation time and issue ID to order work and limits concurrent active issues.

## Execution and persistence

A durable ledger associates the immutable Linear issue ID with the worker ID, branch, candidate, attempt, Codex session, PR, review record and pending clarifications. The deterministic worker name is scoped to this controller's persisted installation ID. The controller reconciles a worker by name after an uncertain creation and checks the recorded worker's identity before reuse. A missing recorded sandbox requires intervention so an empty replacement cannot silently discard work. Start or reattach operations use tagged process records and idempotency keys. A controller restart can recover the outcome of a guest attempt while its process output is still retained.

| Phase | Controller action |
| --- | --- |
| Claimed / Developing | Move to In Progress, prepare or restore the worker, and start or resume the issue's Codex developer session. Commit a nonempty candidate after the agent reports relevant test results. |
| Reviewing | Move to In Review, run an independent reviewer against the exact candidate and its base, and check the candidate again on return. |
| Developing after a finding | Post actionable findings in Linear and resume the original developer session. Before publication, each new candidate needs a new review. |
| Publishing | Push the reviewed commit to the issue branch and create or update the single PR against the configured base. |
| Awaiting CI | Observe required checks for the current PR head. Failed checks trigger development and independent review within the configured limits. An advanced base invalidates prior approval. |
| Ready for human | Post the PR link and review/check evidence in Linear. Wait for a human to merge or request rework. |
| Merged | Observe the merge from GitHub, reconcile Linear to Done when still delegated, and delete the worker only after Linear reports Done. |

The reviewer starts a fresh Codex conversation per review round and uses a separate review session directory and read-only tool policy. An answer to a reviewer question resumes that round's session. The reviewer receives the original issue, repository guidance, current diff, exact head and base and previous findings. The controller accepts a strict structured verdict with exact head/base binding. Findings include evidence, impact and a requested change. Approval requires zero actionable defects. The developer must address or dispute previous blocking finding IDs. Review, CI and transient failure budgets are bounded.

The outbox records desired Linear transitions and unique comment markers before remote writes. The controller checks current issue state and delegation before actions, and retries by reconciling known external state. GitHub branch and PR identity are stable. Looma never merges a PR and never publishes a new branch directly to the configured base.

A worker remains attached to the issue through rework, CI checks, clarification, blocked state, temporary failures and human review. Stopping kills processes but retains the guest filesystem. Canceled or undelegated issues retain their stopped workers. Manually marking an issue Done without a confirmed merge also retains its worker. Reopened work should use the existing PR. After a completed merge, new requests belong in a new issue.

## Clarification

Codex is always non-interactive. Either role may return a structured clarification with one question. Looma posts the question as its app actor using an idempotent comment marker, records the comment ID and requesting session, and releases the worker slot. It accepts a direct reply under that comment, created after the question, authored by the current active human assignee. App, bot, external-user and unrelated comments are disregarded. The accepted reply is stored before a new attempt begins. Multiple questions can occur sequentially, and a controller restart preserves both waiting prompts and accepted replies. Linear establishes the account responsible for a comment. Authentication as that account remains the workspace's responsibility.

## Trust and repository transfer

Linear and GitHub secrets stay in the controller. The worker receives the OpenAI binding from the Docker runtime's credential store. Its creation request contains no operator credentials or host mounts. The daemon must have host SSH forwarding and shared skills disabled. Dependency access follows the daemon's network policy.

The controller fetches the approved base using GitHub HTTPS and sends a Git bundle to the sandbox. It imports only bounded object packs, with strict Git object validation, into a controller-created bare repository. It computes the diff against the trusted base, rejects changes to GitHub workflow definitions and pushes the verified commit through a fixed refspec. Git hooks, text conversion, external diff programs and repository code are disabled for controller-side Git operations. The controller does not check out worker files or import worker Git metadata. Git configuration, subprocess exit status, and model output are independent inputs to the pipeline.

The microVM is the controller's security boundary. The two Codex sessions share that guest's trust boundary. An independent conversation and read-only reviewer tooling limit ordinary reviewer effects, while a privileged process in the guest can still tamper with guest tooling or inspect files. The controller binds the reviewed and published commits and checks exact CI results outside the worker.

## Recovery and acceptance

Legacy native jobs retain their issue, branch and PR identity when the database migrates. Looma continues to observe existing PR merges. The migration blocks native worktrees from entering the new execution path. Unpublished files and old CLI session histories require operator recovery from the old workspace.

See [ACCEPTANCE.md](ACCEPTANCE.md) for the automated checks, the host runtime proof, and live integration coverage.
