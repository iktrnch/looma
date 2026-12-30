---
name: github-actions-cicd
description: Design, implement, audit, debug or optimise GitHub Actions CI/CD workflows. Use for pull request checks, monorepo change detection, slow builds, caching, action security, container publishing, releases and deployment gates.
---

# GitHub Actions CI/CD

Start with the requested outcome. For a review, report findings before proposing edits. For implementation, make the smallest change that meets the objective. Preserve the project's tools and release policy.

## Trace the workflow

1. Read repository instructions, workflow YAML, called workflows, local actions, build scripts, manifests, lockfiles and deployment definitions. Follow each relevant command to its implementation.
2. Map each event to its checkout revision, jobs, dependencies, runner, credentials, outputs and side effects. Identify which inputs a contributor controls. Check required status names, merge queues and environment rules if accessible. Label unknown settings.
3. For a failure, locate the first failing step and reproduce its command with the same toolchain, working directory and inputs. Distinguish queue delays, runner faults, flaky tests and deterministic failures. Preserve evidence before rerunning.
4. For performance work, compare similar runs. Record queue time, time to first useful failure, longest dependent chain, total runner minutes and cache transfer times. Separate cold and warm runs. If history is unavailable, give a measurement plan and label estimates.

## Protect the merge decision

- Run untrusted code in isolated, disposable runners on pull_request. Keep publishing credentials and persistent self-hosted infrastructure out of fork jobs. Treat PR text, branch names, artifacts and caches from untrusted runs as untrusted inputs.
- Start with minimal GITHUB_TOKEN permissions. Grant write scopes only to jobs that need them. Prefer short-lived OIDC credentials with restricted provider trust for deployment. Do not expose tokens in logs, outputs or caches.
- Keep privileged pull_request_target and workflow_run jobs separate from untrusted code. Never execute PR scripts or binaries in them. Pass event text through environment variables, quote shell expansions and validate values before use.
- Verify external actions and reusable workflows against their upstream source. Pin to verified full commit SHAs, annotate the release and provide an update path. Never invent a SHA. Review transitive downloads and workflow ownership.
- Preserve required check names. Trigger required workflows on every applicable event, including merge_group when the queue requires it. Filter expensive jobs inside the workflow. Use the [gate tests](references/checks.md) for conditional dependencies. Never mask failures with blanket retries or continue-on-error.

## Keep builds maintainable and fast

- Use the same install, lint, test and build commands developers run locally. Keep orchestration in YAML. Move complex logic into tested scripts. Share repeated steps with a composite action and repeated job graphs with a reusable workflow. Specify inputs, outputs and secrets explicitly.
- In a monorepo, include shared inputs and transitive dependants in the affected set. Run broader checks when the diff is uncertain. Across repositories, version shared workflows and track consumers to prevent drift.
- Put fast, informative checks early. Parallelise independent work when capacity permits. Bound matrices and set timeouts. Cancel superseded PR runs by workflow and PR number when safe. Keep release concurrency separate.
- Choose cache targets from measurements. Include relevant compatibility inputs such as OS, architecture, toolchain, target, profile and lockfile hash. Scope keys by component where needed. Always support a clean build. Use artifacts for exact outputs passed between jobs.
- For multi-platform images, compare native builders with emulation. Verify each platform before assembling the image index. Include extra setup, transfers and runner costs in the comparison.

## Control delivery

Build from a trusted revision. Test the release artifact and promote that same digest through environments. Record the source SHA, artifact identifier and test result. Verify provenance at each handoff. Keep mutable tags for discovery only.

Apply environment protections and approvals required by the project. Serialize deployments by destination. Check whether every pending release must run or newer releases may supersede older ones. Avoid cancelling active migrations. Define a health check, failure threshold and recovery procedure. Confirm schema compatibility before suggesting rollback. Keep live deployment separate from workflow validation.

## Verify and report

Use [scenario checks and sources](references/checks.md) for the relevant changes. Run available workflow linters, shell checks and project tests. State which checks still require GitHub. A local emulator cannot prove hosted permission or environment behaviour.

For reviews, order findings by impact. Give the file and line, triggering event, observed risk, minimal correction and a regression test. For changes, list affected events, validation results and remaining setup. Report measured performance deltas separately from expected gains.
