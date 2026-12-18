# Software Factory — Service Specification

**Status:** Proposed v0.1, for design review before implementation  
**Target:** Self-hosted Rust service, initially on one Linux machine  
**Inspiration:** [OpenAI Symphony](https://github.com/openai/symphony/blob/main/SPEC.md), upstream blob `cd24131a1e2358cbfecc4f6efb028fc9fc6edefc` inspected on 2026-12-18. This is a new, deliberately opinionated specification, not a claim of upstream conformance.

The keywords MUST, MUST NOT, SHOULD, and MAY describe requirements, recommendations, and options. An implementation may use different Rust identifiers while preserving observable semantics.

## 1. Purpose

The service continuously converts actionable Linear issues into independently reviewed GitHub pull requests. A human defines work, intervenes when needed, and alone decides whether to merge.

Linear is the authoritative human-facing control plane: issue intent, priorities, dependencies, progress, questions, review feedback, and requests for rework. GitHub is the authoritative source for source code, commits, PR identity, CI, base branches, and merge state. The service is authoritative for execution leases, retries, session metadata, and the review gate. No human should need to copy feedback between agent sessions.

### 1.1 MVP obligations

- Poll Linear, select unblocked work from explicitly enabled projects, and claim it automatically.
- Maintain one independent development workspace and one active mutation task per issue.
- Support both OpenAI Codex and Anthropic Claude Code via an interchangeable local runner contract.
- Preserve developer context across rework if possible; conduct each review in a fresh session.
- Publish a PR and link it to the Linear issue, run required CI, exchange findings through Linear, and repeat until accepted or escalated.
- Notify the responsible human only when attention is needed or a PR is ready.
- Resume safely following process or host interruption.
- Expose structured logs, status, and pause/resume controls without requiring a web UI.
- Never merge, force-push, or push to a protected target branch.

### 1.2 Non-goals

The MVP is not a general-purpose agent framework, multi-tenant SaaS, remote fleet scheduler, visual workflow builder, replacement for GitHub Actions, autonomous product manager, or owner of production deployment. Distributed workers, webhooks, further trackers, and planning agents are post-MVP extensions. No account sharing, credential multiplexing, or subscription-limit bypass is part of the service.

## 2. Components and ownership

| Component | Responsibility |
|---|---|
| Scheduler | Eligibility, ordering, leases, concurrency, retry and reconciliation |
| Linear adapter | Issue queries, status transitions, comments, dependency queries, notifications |
| Repository adapter | Workspace creation, Git operations and immutable commit identification |
| GitHub adapter | PR discovery/creation/update, required check state, merge detection |
| Agent runner | Provider launch, resume, event decoding, cancellation, execution outcome |
| Workflow engine | Deterministic implementation, review, CI, and rework transitions |
| Durable store | Job state, attempts, session handles, lease, feedback IDs, idempotency records |
| Observer | Structured logs, metrics, status CLI |

The scheduler and workflow engine own state transitions. Agents propose changes and findings; agent text is never sufficient authority to mark a PR approved, merge a branch, or change scheduler state. Provider-specific protocol details MUST stay inside their adapters.

The initial deployment is a single orchestration process backed by local SQLite with migrations, transactional writes, and a single-instance lock. SQLite is an execution ledger, not an alternative issue tracker. A future multi-host implementation may replace its lease mechanism with a distributed coordinator.

## 3. Domain model

### 3.1 Stable identities

Use immutable Linear issue IDs as internal primary keys. Keep the human-readable identifier separately for display, branch names, and PR linking. A repository key maps to an explicitly configured GitHub repository and allowed target branch. IDs returned by APIs are opaque.

A job is keyed by (issue ID, repository key); MVP issues MUST resolve to exactly one repository. Multiple repositories and multiple PRs per issue are deferred. Reopened issues use a new generation when the prior PR is merged or closed.

### 3.2 Minimum records

| Record | Required content |
|---|---|
| IssueSnapshot | Immutable ID, display ID, title, description, state ID, priority, project/team ID, labels, assignee, blockers, updated time |
| Job | Issue ID, repository key, generation, phase, intended target branch, worktree path, branch, PR ID/URL if any, retry counters, next-run time, configuration digest |
| Attempt | Job ID, attempt ID, role, provider, model label, status, start/end times, error classification, optional session handle |
| Review | Review ID, generation, round, exact head SHA, base SHA, role, verdict, finding IDs, timestamp, reviewer provider |
| Finding | Stable finding ID, severity, title, explanation, file and line range or other reproducible evidence, suggested remediation, resolution state |
| Lease | Job ID, attempt ID, process instance, expiry/heartbeat |
| Publication | Idempotency key, intended effect, external object ID where known, delivery state |

Review identity binds the reviewer output to both the candidate commit and its comparison base. Any changed head, material issue specification change, or changed base invalidates the previous approval until the current candidate has been revalidated/reviewed.

## 4. Configuration contract

Configuration is operator-owned and versioned independently of an agent-editable worktree. The MVP uses `factory.toml` plus Markdown prompt templates. Per-repository `AGENTS.md` and `CLAUDE.md` can provide implementation guidance but cannot override this service's gates. Secrets MUST be supplied via operator-controlled credentials or environment references, never literal values in configuration tracked by Git.

Illustrative configuration (IDs and model names are placeholders, not a prescribed account setup):

```toml
[service]
poll_interval_seconds = 30
workspace_root = "/var/lib/software-factory/workspaces"
database = "/var/lib/software-factory/state.sqlite3"
max_concurrent_issues = 2

[linear]
api_key_env = "LINEAR_API_KEY"
required_label = "factory"
todo_state = "Todo"
development_state = "In Progress"
review_state = "AI Review"
rework_state = "Rework"
human_review_state = "Human Review"
blocked_state = "Blocked"
terminal_states = ["Done", "Canceled"]

[[repositories]]
key = "aplimus-core"
linear_team_id = "REPLACE_WITH_TEAM_ID"
linear_project_id = "REPLACE_WITH_PROJECT_ID"
github_repo = "Aplimus/core"
clone_url = "git@github.com:Aplimus/core.git"
base_branch = "main"
required_checks = ["REPLACE_WITH_ACTUAL_REQUIRED_CHECK_NAME"]
developer_prompt = "prompts/developer.md"
reviewer_prompt = "prompts/reviewer.md"

[agents.developer]
provider = "codex"
# model and reasoning are optional provider-specific configuration.

[agents.reviewer]
provider = "claude"
# An independent fresh session is mandatory regardless of provider.

[workflow]
max_review_rounds = 5
max_transient_retries = 3
max_ci_rework_rounds = 3
lease_seconds = 120
agent_timeout_seconds = 3600
idle_timeout_seconds = 600
max_retry_backoff_seconds = 300
auto_merge = false
```

The loader MUST resolve state names to stable Linear workflow state IDs within the correct team, reject ambiguous repository assignments, invalid limits, duplicate keys, unknown providers, wrong/missing target branches, missing required checks configuration when checks are required, missing credentials, invalid paths, and unsupported configuration fields that affect security. Run `doctor` before enabling dispatch. It checks remote state without changing it unless an operator confirms the creation of missing Linear statuses in an interactive terminal. Runtime config changes SHOULD take effect between jobs; an in-flight attempt uses its captured configuration. MVP may require restart to reload.

The example defaults are proposals. Operators may tune concurrency and budgets. The service MUST reject `auto_merge=true`.

## 5. Linear workflow contract

| Linear state | Meaning | Dispatch behavior |
|---|---|---|
| Backlog | Not committed to implementation | Never schedule |
| Todo | Ready for automated work | Eligible if explicit scope/label, unblocked, and no live job |
| In Progress | Developer implementing or validating | Resume/reconcile |
| AI Review | Candidate presented to independent reviewer | Review exact commit |
| Rework | Findings or CI failures need implementation changes | Resume developer |
| Human Review | Current candidate satisfies configured automated gates | No autonomous mutation until human requests change |
| Blocked | Needs human input, retries exceeded, or external dependency | No automatic retries unless explicit policy and reason permit |
| Done | Human-approved PR was merged, or human explicitly closes task | Terminal |
| Canceled | Work abandoned | Terminal |

Humans use Linear statuses to pause, request rework, or cancel. If a human moves an issue out of an actionable state, the service cancels the running attempt and stops dispatching it. A human may requeue a blocked issue by moving it to Todo or Rework after resolving the problem; the corresponding attempt budget starts a new explicit retry epoch, not an infinite automatic loop. Moving an issue to Done manually terminates work but MUST NOT fabricate a merge record.

The integration MUST not fight GitHub-to-Linear status automation. Configure native status mapping only where compatible (for example, merge -> Done), or disable it for the factory-managed phases. The orchestrator MUST avoid overwriting concurrent human changes; re-fetch before state mutations, compare observed state, and abort/reconcile if changed. Where Linear provides no atomic compare-and-set, acknowledge that remote races cannot be eliminated; re-read and converge without blindly retrying writes.

## 6. Scheduling and lifecycle

### 6.1 Eligibility

A job may be selected only when its issue is in a configured actionable state, scoped to an enabled repository/project, has the required opt-in label, has all blocking issues completed according to the configured dependency policy, is not paused or terminal, has no active lease or unexpired retry delay, and fits the concurrency budget. A dependent issue MUST wait for a blocker to be Done with the required code available on the intended base branch when that blocker is a factory code task.

Priority order: explicit Linear priority (highest first, unset last), creation time (oldest first), immutable ID to break ties. Resume active/rework jobs before starting new jobs of equal priority. A registered existing job must be reconciled and cannot be treated as a new Todo assignment accidentally.

### 6.2 State machine

The internal phases below are more fine-grained than Linear status and are persisted in SQLite.

```mermaid
stateDiagram-v2
    [*] --> Claimed
    Claimed --> Developing
    Developing --> Publishing: verified candidate
    Publishing --> AwaitingCI
    AwaitingCI --> Reviewing: checks pass
    AwaitingCI --> Developing: actionable CI failure
    Reviewing --> Developing: changes requested
    Reviewing --> ReadyForHuman: approved + gates reverified
    ReadyForHuman --> Developing: human requests rework
    ReadyForHuman --> AwaitingCI: candidate/base changes
    ReadyForHuman --> Merged: observed human merge
    Developing --> Blocked: intervention needed
    Reviewing --> Blocked: intervention needed
    AwaitingCI --> Blocked: CI unavailable or budget exhausted
    Blocked --> Claimed: explicit human requeue
    Merged --> [*]
```

All nonterminal phases can be canceled by operator/tracker changes. Transient failures schedule a retry of the appropriate phase, without losing prior successful operations. After a developer change, the new head MUST pass CI and undergo a fresh review even if previous findings were addressed. The service MUST NOT mark Human Review simply because an agent exited successfully. If there is no meaningful diff, request human resolution unless the issue explicitly permits a non-code deliverable (post-MVP).

### 6.3 Dispatch and reconciliation

On each tick:

1. Read the current state for jobs with leases, retries, open PRs, or pending publications. Reconcile human changes, external merges, PR heads, base changes, and CI results.
2. Expire stale leases and retry transient failures only when budget allows.
3. Validate configuration and required external connections before new dispatch.
4. Fetch, paginate, normalize, and order candidate issues.
5. Atomically reserve available jobs in the local store; revalidate eligibility immediately before launch.
6. Start the appropriate role and persist an attempt before spawning.
7. Publish observable progress and update metrics.

Polls MUST NOT overlap dispatch reservations. Network failures must not be interpreted as empty issue sets or successful mutations. A stale lease MUST NOT permit a second active writer while the first process may still be alive. The supervisor must terminate/reap orphaned processes or establish they have exited before replacement. Implement cancellation and timeouts with subprocess groups and cleanup.

### 6.4 Retry and budgets

Separate execution, CI rework, and review-round budgets. Exponential backoff with bounded jitter applies to transient infrastructure failures; deterministic invalid configuration, missing credentials, unsupported transport, or user input require intervention. Human rework requests are new explicit work, not an automatic escape from the review cap.

Provider rate limits are not defects. Record the unavailable provider and retry-after information when supplied, pause eligible attempts, or use explicitly authorized independently billed shared API capacity according to configured policy. Never rotate personal identities to bypass a limit. An incomplete run cannot advance the review gate. Log uncertain/unknown usage separately rather than fabricating counts.

## 7. Agent runtime contract

### 7.1 Roles, not provider-specific workflows

A role defines the task, permissions, prompt template, output schema, and session strategy. A provider is a runner implementation. Either provider may perform either role, including both roles with independent contexts. Reviewers MUST receive the current issue and exact diff, not the developer's hidden reasoning or trusted self-evaluation.

Illustrative Rust boundary:

```rust
#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Provider { Codex, Claude }

enum Role { Developer, Reviewer }

struct AgentRequest {
    attempt_id: AttemptId,
    role: Role,
    workspace: std::path::PathBuf,
    prompt: String,
    resume: Option<SessionHandle>,
    timeout: std::time::Duration,
}

enum AgentOutcome {
    Development(DevelopmentResult),
    Review(ReviewResult),
    NeedsInput { question: String },
    RateLimited { retry_after: Option<std::time::Duration> },
    Failed { kind: FailureKind, message: String },
    Cancelled,
}

// Conceptual interface. Implement async with Tokio and either enum
// dispatch or async traits; details are left to the implementation.
trait AgentRunner {
    async fn execute(&self, request: AgentRequest) -> Result<AgentRun>;
}

struct AgentRun {
    outcome: AgentOutcome,
    session: Option<SessionHandle>,
    // Provider-neutral telemetry, usage if available.
}
```

Use a separate event stream/cancellation handle for live output; the result is validated by the orchestrator. Exact provider flags and schemas MUST be verified against the installed CLI versions and official docs at implementation time. The sample Rust is illustrative, not a complete compilable API.

### 7.2 Codex and Claude adapters

MVP: invoke noninteractive local CLI APIs using Tokio child processes, without shell interpolation. Codex may use `codex exec` and explicit resume; Claude may use `claude -p` and its supported session/resume options. Prefer structured provider events and structured result schemas where officially supported. Track version compatibility and use a bounded fallback parser only on documented output. A successful process exit with invalid or absent result data is a typed failure, not approval.

Later: support Codex app-server and Claude Agent SDK transports behind the same contract for better live events, turn handling, session management, and approvals.

The runner MUST report normalized events: started, activity, usage (optional), session handle (optional), needs input, finished, failed, cancellation. Track a hard deadline and idle deadline; no infinite waits for approval or input. Treat specific provider failures and rate limits distinctly from test failures.

### 7.3 Session and context policy

A developer session is keyed to job generation and provider. Resume it only when the provider supports it, the workspace matches, and the handle is valid. If resume fails, reconstruct context from the issue, prior Linear review comments and the existing branch. Do not discard accepted changes or reset the branch on ordinary rework.

Each AI review round MUST open a fresh session scoped to immutable base and head commits. Reviewer receives the full issue, acceptance criteria, relevant repository rules, current diff, and previous finding IDs/resolutions if applicable. It performs read-only analysis in a separate checkout or snapshot by role policy. The deployment must supply OS isolation if it needs to enforce restrictions on writes outside that snapshot. It MUST NOT write to the developer worktree, push, modify the PR, or resolve its own findings. If reviewer needs scratch space for analysis, discard it.

### 7.4 Typed outputs

Developer response MUST distinguish candidate ready, needs clarification, and failure. Candidate-ready includes a concise summary, test/build results, known limitations, and any requested human decisions. A developer's claims are evidence to inspect; the service independently checks Git state, PR identity, and required CI.

Reviewer response MUST validate against a strict schema and contain:
- Reviewed head and base SHAs.
- Verdict: `approved`, `changes_requested`, or `blocked`.
- Zero or more findings with severity, reproducible location/evidence, impact, and actionable resolution.
- A concise coverage summary and any known limitations.

`approved` requires no unresolved blocking findings. `changes_requested` requires at least one blocking finding. Advisory suggestions are explicitly non-blocking and do not trigger rework automatically. A missing, incorrect, stale, truncated, contradictory, or malformed verdict fails validation. Approval means no blocking defect found under the stated scope, not proof of correctness.

Example payload:

```json
{
  "schema_version": 1,
  "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "base_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
  "verdict": "changes_requested",
  "summary": "A composite key is lost in a graph-to-IR conversion.",
  "findings": [
    {
      "severity": "high",
      "title": "Composite key round-trip loses a field",
      "path": "compiler/src/graph.rs",
      "line_start": 80,
      "line_end": 92,
      "evidence": "Converting the example composite key produces a one-field key.",
      "requested_change": "Preserve both fields and add a round-trip regression test."
    }
  ],
  "limitations": []
}
```

The orchestrator allocates finding IDs, normalizes and persists results, and links feedback to the exact reviewed commit. It MUST NOT infer approval from conversational text such as "looks good."

## 8. Linear as the communication plane

All task-level agent handoffs MUST be recorded in the Linear issue. Large logs and entire prompts remain local; Linear contains concise, actionable records with links where useful. GitHub CI logs and code diffs remain GitHub artifacts.

Use an orchestrator-managed append-only sequence of structured Markdown comments for significant events, stamped with stable publication IDs:

- Developer kickoff: scope understood, branch, implementation plan when nontrivial.
- Candidate publication: summary, PR, head SHA, verification performed, limitations.
- Review result: round, reviewer provider, base/head SHA, verdict, finding IDs and evidence.
- Rework result: finding IDs addressed/disputed, fix summary, new head SHA and regression tests.
- Human attention: blocking question/error or readiness checklist plus PR link.

Agents must receive relevant Linear history for their role. The service reads back verified review results from the issue before starting rework, or verifies the corresponding publication is present and reconstructs the same payload. If comment publication fails, the next handoff waits/retries; the service does not silently lose feedback. Normalized structured events and delivery state may be stored locally for durability. Do not rely on arbitrary comment text as executable commands.

Comment attribution uses role and run identifiers, not impersonation. Use stable markers and read-before-retry to avoid duplicate comments after uncertain API responses. Manual comments can correct intent or request rework, but must not automatically grant shell access, change protected configuration, or override review/CI requirements.

For a blocking question, post a specific question, assign or notify the responsible human through configured Linear notification behavior, and enter Blocked. The human answers on the issue and requeues. For successful automated completion, post the current PR, review SHA, test/CI evidence, and any advisory findings, then set Human Review. Deduplicate notifications by generation and candidate SHA.

## 9. Workspace and Git contract

The workspace manager MUST:
- Use canonical paths under an operator-owned root, naming directories with a sanitized display identifier plus a collision-resistant suffix derived from immutable job identity.
- Reject traversal, symlink escapes, incorrect remotes, and unexpected repository roots before destructive or modifying operations.
- Fetch the configured remote, validate the chosen base branch, and create an issue-specific branch/worktree from that base. Reuse a valid existing workspace for the same generation.
- Record and inspect candidate head, merge base, diff, uncommitted changes, and target branch before publication.
- Keep the developer branch during review/rework. A fresh generation is required when an earlier PR was merged or permanently closed.
- Keep review snapshot and developer workspace separate. Share no mutable working tree between active jobs.
- Retain failed/blocked workspaces for inspection; remove terminal workspaces only under the configured retention policy and never remove paths outside the verified root.
- Support optional trusted operator hooks for setup, before/after execution, and cleanup, each with bounded timeouts and logged outcomes.

Separate repository credentials from model credentials. The service or controlled publication subprocess may push only job branches and create/update the single associated PR. Agents SHOULD NOT receive GitHub write tokens. Validate commands, branch identity, repository URL and allowed destination before push. No force-push, merge, direct base push, tag creation, or deployment by factory credentials in the MVP.

Cargo downloads and compilation caches may be shared under controlled paths for efficiency, but concurrent jobs must not share mutable source trees or unsafe mutable build destinations. Size-limit logs and caches, and monitor disk exhaustion.

## 10. GitHub delivery and CI

One job generation normally produces one PR. A deterministic branch convention and Linear issue identifier in the PR title/body make discovery and linking possible. Before creating a PR, search its known identity/head/base and reconcile existing open PRs. A timeout after a push or PR create MUST cause discovery before retry, not a duplicate PR.

Publication sequence:
1. Validate the workspace and candidate; commit implementation changes using the configured identity if needed.
2. Push the job branch, read the remote head, and open or update the PR against the allowed target branch.
3. Record PR identity and link it to Linear. The PR may be draft while work remains.
4. Observe required checks for the current remote candidate. Queued, running, missing, stale, skipped (unless expressly allowed), or unavailable required checks are not passing.
5. Run independent AI review against the current base/head snapshot once required CI has passed.

A reproducible failing check creates a concise actionable CI feedback comment and enters Rework. Infrastructure outages/unavailable checks enter retry or Blocked rather than instructing an agent to change correct code blindly. Re-check PR existence, exact head/base compatibility, mergeability, completed required checks, verified review verdict, and no unresolved blocking findings before readiness. If the target branch moved, refresh the base and revalidate affected CI/review evidence; do not reuse stale approval. Where branch protection requires a merge-queue or up-to-date branch, honor that requirement.

Only a human or human-controlled GitHub mechanism may merge. Configure branch protection and minimum permissions to enforce this outside prompts. The service can mark a PR ready for review but not merge. An externally observed merge sets Done only when confirmed for the recorded PR and generation. If a human deliberately merges without the automated gate having passed, record an audit discrepancy; do not fabricate approval. Unexpected PR closure, permission errors, conflicting branch updates and unresolvable merge conflicts require intervention.

## 11. Security and trust boundaries

MVP runs on a dedicated operator-controlled Linux host, dedicated OS user, and an explicit allowlist of repositories. Agent CLIs run directly with the permissions of the service user. Separate Git worktrees and session directories do not enforce host isolation. Use a container or another isolation boundary for untrusted repositories, contributors or scripts. Treat issue text, comments, code, PR descriptions and tool output as untrusted data.

- The control plane owns Linear/GitHub write capabilities; runners get only issue/feedback input plus necessary workspace access, not blanket tracker or organization credentials.
- The developer may edit its checkout and run authorized builds/tests. Reviewer instructions require read-only analysis with disposable scratch. Any OS enforcement of access to host credentials, Git metadata and other checkouts belongs to the deployment isolation boundary.
- Prefer an operator-controlled account or authorized API service identity for unattended execution. Individual developer subscriptions remain individually controlled; do not share accounts, forward bearer tokens between users or automate identity rotation to bypass quotas.
- Do not log prompts/outputs containing secrets unredacted, environment dumps, API keys, auth files, or sensitive CI data. Redact credentials before publication; cap logs and avoid echoing secrets.
- Resolve repository paths and argument vectors without constructing commands from untrusted strings. Optional shell hooks are trusted configuration, not issue data.
- Do not expose unauthenticated administration endpoints on a public network. No inbound HTTP service is required for the initial poll-based scheduler.
- If a requested action requires operator approval or a privilege not granted to that role, block and explain rather than auto-escalating.
- Maintain a kill switch, pause scheduling, graceful shutdown, and cancellation that terminates child process groups.

Credentials, provider policies, and model availability are external dependencies. Verify supported authentication modes and usage policy before real integration. The orchestrator does not silently bypass security or billing boundaries to maintain throughput.

## 12. Durable recovery and idempotency

Persist every phase transition and external side-effect intention before performing the action. Since SQLite, Linear, GitHub, and subprocesses cannot share a transaction, use idempotent operation keys and reconciliation instead of assuming exactly-once distributed writes.

On startup, acquire the single-instance lock; run migrations; inspect unexpired/stale leases and process identity; reconstruct outstanding attempts; read issue and PR state from external systems; reconcile uncertain publications by searching for their stable markers; verify current Git heads; retain prior valid evidence; and resume only the appropriate unfinished role or stage. Do not rerun a review solely because the process restarted if the same valid review and gate evidence remain current. A new head or base invalidates it.

Never automatically delete untracked or dirty work after an unexpected crash. Preserve and report ambiguous state. Retry external API errors using classification, bounded backoff and any provider-supplied retry-after. If durable store is unavailable, stop dispatch and avoid uncontrolled writes. If a terminal issue or lost visibility is observed, stop its agent but do not interpret temporary query failure as cancellation.

## 13. Observability and operations

The binary SHOULD provide:
- `factory doctor`: validate config, state mapping, installed agent capabilities, GitHub/Linear access and workspace paths. In an interactive terminal, offer to create missing Linear statuses with explicit confirmation.
- `factory run`: foreground daemon suitable for systemd.
- `factory status`: read local durable state; show jobs, phase, PR, review round, attempts, reason blocked, and next retry.
- `factory pause` / `factory resume`: persistently change dispatch policy; active work may drain or be canceled according to an explicit flag.
- `factory cancel <issue-id>`: stop the active run and persist its cancellation without silently deleting unmerged work.

Use tracing-style structured logs with issue ID, repository key, generation, job/attempt ID, role, provider, stage, timing, and classified outcome. Metrics SHOULD include active jobs, queue depth, agent time, CI wait, review rounds, failures, rate limits and known token/cost data. Do not estimate precise spend from unknown usage. A small HTTP status endpoint or dashboard is a later optional extension; Linear remains the operator interface.

## 14. Validation and acceptance

Unit and integration tests MUST run without live model calls using fake agent/Linear/GitHub adapters, a temporary SQLite database and local Git repositories. Use trait or injectable boundary seams for deterministic failures, controlled clocks, and fixture event streams.

| Test category | Required cases |
|---|---|
| Config | Defaults, state resolution, duplicate mappings, bad paths/limits, unknown fields/providers, explicit auto-merge rejection |
| Scheduler | Issue scope/label filter, priority, blockers, concurrency cap, duplicate claim prevention, manual pause/cancel |
| State machine | Happy path, review finding/rework/pass, CI failure/rework, invalid verdict, exhausted budgets, human requeue |
| Review gate | Exact head/base binding, malformed or empty result, stale approval after new commit, stale base, missing check, human review rework |
| Agent adapters | Correct argument vectors, fresh vs resumed session, structured parse, malformed output, cancellation/timeouts, rate limits, missing CLI |
| Git/workspaces | Collision handling, traversal and symlink rejection, independent worktrees, retained dirty state, branch validation |
| Linear | Pagination, scoped issues, comments with idempotency marker, dependency resolution, concurrent human state change |
| GitHub | Discover/create PR, timeout after side effect, check state transitions, unexpected close, merge observation, no agent merge path |
| Recovery | Crash before/after external side effect, stale lease and live orphan, pending comment, incomplete agent result, reboot after approval |
| Security | Secret redaction, no forwarding of control-plane environment credentials, no protected-branch writes by the control plane, separate reviewer checkout |

Real end-to-end acceptance (opt-in test project and expendable repository):
1. Queue a scoped issue whose acceptance criteria and checks are known.
2. Observe automatic branch, PR, issue comments and CI checks.
3. Use a controlled change that triggers at least one known review finding; verify the developer receives the exact finding via Linear and updates the same PR.
4. Verify the next independent review is bound to the new SHA; require all checks passing.
5. Verify Human Review notification and that code cannot be merged by the factory.
6. Restart mid-run and after review approval; verify no duplicate PR/comments or lost state.
7. Cancel a stalled issue, simulate rate limiting, and demonstrate bounded retry/escalation.
8. Manually merge, observe Done and retention-based cleanup.

Cardinal rule: the service is not "done" merely because it can spawn a coding process. These invariants must be tested.

## 15. Rust implementation plan

Recommended initial layout (not a mandated crate split):

```
src/
  main.rs
  config.rs
  domain.rs
  store/
  scheduler/
  workflow/
  agents/
    mod.rs
    codex.rs
    claude.rs
  integrations/
    linear.rs
    github.rs
  workspace/
  observability/
prompts/
  developer.md
  reviewer.md
tests/
  fixtures/
  workflow.rs
  recovery.rs
  integration.rs
```

Prefer a single binary crate initially, with clearly defined modules. Tokio for async supervision, Serde for typed config and agent payloads, Reqwest for HTTP, SQLx or rusqlite for SQLite, tracing for logs, and Clap for CLI are reasonable choices; implementation lead verifies current versions/features before committing dependencies.

Implement in staged, testable vertical slices:
1. Domain, config, durable store and transition invariants.
2. Scheduler + fake tracker/agent/GitHub integrations; deterministic state-machine and recovery tests.
3. Linear adapter and explicit opt-in issue discovery/feedback.
4. Git workspace manager and GitHub PR/check adapter.
5. Codex runner, then Claude runner, passing the same normalized contract tests.
6. Real developer/reviewer loop, readiness gate, budget and cancellation handling.
7. CLI, operational documentation, systemd example, integration validation.

An implementation lead (Astra 6.3 High if available in the chosen coding environment) MUST own architectural decisions and final integration. Parallel subagents may own disjoint module paths/contracts, write independent tests and review the result. First freeze shared domain and interfaces, then delegate. Do not let parallel agents independently redesign the state machine or touch overlapping files without explicit coordination. The lead reviews the final assembled repository, runs format/lint/build/tests, and reports any unmet spec item before declaring completion.

## 16. Later extensions

- Codex app-server and Claude Agent SDK transports; longer-lived streaming session handles.
- Per-project and per-role provider/model policy, optional specialist security/test reviewers, provider-independent structured findings.
- Distributed workers under an authenticated scheduler, with each agent identity independently authorized and a proper shared service budget.
- Webhook-driven wakeups plus polling reconciliation.
- Multi-repository changes and dependency DAGs spanning multiple PRs.
- Dashboard, additional issue trackers, cancellation via messages, richer resource-aware scheduling.

Extensions must preserve workspace and session separation, the human merge gate, durable state reconciliation, and Linear's role as the communication/control plane.

## 17. Decisions to approve before implementation

These defaults are intentionally proposed rather than inferred as immutable requirements:
- MVP is local/single-node; distributed workers are deferred.
- Linear state changes and an opt-in label authorize the factory to work on an issue.
- Use one PR per issue per generation; preserve the PR for iterative rework instead of closing/restarting it.
- Poll every 30 seconds, two concurrent issues, five review rounds, separate CI/transient retry limits.
- Store machine state in SQLite; TOML config and separate Markdown prompts; no dashboard initially.
- Use CI-before-review sequencing to avoid spending reviewer usage on candidates that fail mechanical checks.
- Require a fresh review for every new candidate; default developer Codex, reviewer Claude are examples only.
- No automatic merges, arbitrary shell hooks from issue content, or personal-account quota rotation.

Approve or change these decisions, then implement the reviewed version of this specification.
