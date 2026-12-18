# Disposable deployment acceptance

This is an opt-in test. It creates branches, commits, PRs, comments and workflow changes and can incur inference charges. Use only a dedicated test project, a disposable private GitHub repository, test identities and an approved inference budget or subscription allocation. Do not point the service at production.

## Preparation

1. Follow the [installation and permissions guide](README.md). Use a fresh state directory. Disable the native Linear state automation. Subscribe a human to the test issues. Set concurrency to one, the poll interval to five seconds and retention to zero days for this exercise only.
2. Seed `main` with a small library, tests and an isolated GitHub Actions job named `test`. Trigger it on pushes to job branches. Have checks run without writing build artifacts into the developer workspace. Require that job, protected branches and a human review. Check the GitHub rules for both the SSH key and the API identity. Neither may update main or bypass protection. Do not test by attempting a real merge as the service.
3. Make a Linear issue with a deterministic task such as preserving both entries in a two-field index conversion. Supply input and expected output examples, require a regression test and add the opt-in label. Leave it in Backlog. Give it an unfinished non-factory blocker. Use `factory doctor` under the service user and record CLI versions. Start `factory run` with JSON logs and keep a second terminal open for `factory status`.
4. For a repeatable review cycle, use copies of the prompts outside the worktree. In the test developer prompt request that the first pass leave the named regression test for the second pass. In the reviewer prompt require checking that test by name, with blocking severity if missing. Ensure existing CI passes the controlled omission. Keep the original acceptance criteria unchanged. This is a test fixture. Remove these changes after the exercise.

## Evidence to collect

| Exercise | Expected evidence |
| --- | --- |
| Move the issue to Todo, then complete its blocker | No launch while blocked. One kickoff, one branch and one linked PR after completion |
| Follow the PR head through CI | The actual required job passes before a fresh review. The Linear comment includes head, base, round, finding ID and evidence |
| Observe rework | Same developer checkout, explicit finding disposition, new head, same PR, regression test and fresh CI. Check session continuity or explicit context reconstruction |
| Restart after review approval | Same review and PR identity, no second approval or duplicate comments. Confirm Human Review, readiness evidence, notification and human-only merge authority |
| Request another change in a human comment and move to Rework | New candidate and independent review. The old verdict cannot pass the new gate |
| Queue a second issue and stop the daemon during development | Graceful stop terminates children. For crash recovery use a disposable host and kill only the daemon process. On restart verify no concurrent writers. Inspect retained files if Blocked, then explicitly requeue. Compare markers, PR numbers and attempt history |
| Exercise pause and cancellation | Run `factory pause --cancel-active` during a stalled attempt. Verify no launches. Resume, then permanently cancel a separate test issue with `factory cancel ISSUE-ID`. Verify the checkout remains |
| Exercise rate limiting | Use the offline fixture tests below, or point a disposable developer role at a test CLI implementing the same help and structured rate-limit protocol. Verify delayed attempts, persisted cooldown across restart and eventual Blocked. Do not intentionally exhaust a live account |
| Merge the first PR as a human | Verify the recorded PR is merged, Linear moves to Done and a clean published checkout is removed on a later poll. Dirty work must be retained |

For the optional rate-limit fixture with the Codex developer role, copy the following executable shell script to an operator-owned path outside the workspace. Point the developer role at the fixture and replace its `codex_auth_dir` with `api_key_env = "TWILLOM_FIXTURE_KEY"`. Set that variable to a dummy value and keep the test config separate. It handles capability probes and exercises the real supervisor without making inference requests.

```sh
#!/bin/sh
case "$*" in
  --version) echo "test rate limit fixture" ;;
  *--help*) echo "SESSION_ID --all --cd --dangerously-bypass-approvals-and-sandbox --ephemeral --json --output-schema --skip-git-repo-check --ignore-user-config --ignore-rules --model" ;;
  *) cat >/dev/null
     echo '{"type":"turn.failed","error":{"message":"rate limit","retry_after":15}}'
     exit 1 ;;
esac
```

Record failures as well as passes. If the first review misses the controlled omission, the live feedback loop remains unverified. Keep credentials, prompts and raw event payloads out of the report. Stop the service, revoke test credentials and archive the disposable project after the run.

## Local verification map

| SPEC sections | Implementation and offline proof |
| --- | --- |
| 1–3 and 12 | One package and foreground daemon. Typed contracts, SQLx migrations, job generations, attempts, reviews with findings, publications and process locks. See `tests/recovery.rs`, `tests/supervision.rs` and `tests/workflow.rs` |
| 4–6 | TOML allowlist and limits, team-specific state lookup, queue ordering, dependency evidence, leases, retry and operator controls. See `tests/config.rs`, `tests/scheduler.rs`, `tests/recovery.rs` and daemon cases in `tests/workflow.rs` |
| 7–8 | Schema validation, session isolation, timeouts, telemetry, read-back and idempotent handoffs. See `src/agents/tests.rs`, `tests/gate.rs`, `src/linear/tests.rs` and `tests/workflow.rs` |
| 9–11 | Isolated repositories and snapshots, safe push, strict PR and CI observations, human-only merge and explicit credential forwarding. The operator supplies any host isolation. See `src/workspace/tests.rs`, `src/github/tests.rs`, `src/agents/tests.rs` and `tests/workflow.rs` |
| 13–15 | JSON logs, CLI, example service, CI, local tests and this opt-in procedure. Host policy, remote permissions, billing and notification delivery require operator validation |
| 16–17 | Single-node defaults. No deferred web, fleet, planning or multi-tracker features |
