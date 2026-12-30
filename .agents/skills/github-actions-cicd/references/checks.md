# Workflow regression checks

Select cases that apply to the change. Exercise failures with fixtures or an isolated test workflow. Never publish a release to test a condition.

## Conditional CI example

Assume a Rust API, a web client and a shared schema. A detector produces a validated list of affected components and a boolean for whether any tests are required. Check the diff against the correct event base. Include deleted paths and both sides of renames. If the base is unavailable, select all components or fail the detector.

Keep a stable required gate. Give it direct needs on the detector and every mandatory job. Use a job-level always() condition for this short result check. Do not check out code or deploy in this gate. Evaluate each result explicitly.

| Input or fault | Expected behaviour |
| --- | --- |
| API-only change | Run API checks and every dependent consumer. |
| Shared schema, workspace lockfile or common build script | Include all affected consumers. Use full coverage if uncertain. |
| Documentation only, proven irrelevant | Skip the empty test matrix before expansion. Report success only after successful detection and all other mandatory checks. |
| Detector fails or emits invalid data | Block the gate even if all tests were skipped. |
| Expected test fails, is cancelled or skips unexpectedly | Block the gate. A cancelled run must never authorise release. |
| Merge queue entry | Check the merge group revision and emit the expected check name. |
| Fork PR | Run useful tests without secrets, write scopes or trusted runner access. |

A workflow-level path filter can leave a required check pending. A skipped dependent job can conceal a failure. Check the actual branch rule and job conclusions on GitHub.

## Build and release probes

- Repeat a build with an empty cache, a warm cache and a changed lockfile. Verify output correctness in each case. Compare restore and save time against work avoided. For Rust, measure dependency downloads separately from compiled target data.
- Push two revisions to a test PR. Verify superseded work stops without cancelling another PR. Simulate three releases for one environment. Confirm that pending releases follow the intended queue policy.
- Trace a candidate digest from build to staging to production. Simulate a digest mismatch, denied approval and failed health check. Confirm that promotion stops and the recovery path identifies a known-good artifact.
- For intermittent failures, compare logs on the same revision. Enable scoped debugging only when safe. Avoid dumping contexts or secrets. Use local emulation for command feedback and a hosted run for event, token and approval behaviour.

## Basis and updates

[Sid Palas, DevOps Directive course](https://www.youtube.com/watch?v=Xwpi0ITkL3U) and [companion examples](https://github.com/sidpalas/devops-directive-github-actions-course). Course landmarks from the supplied English captions include debugging at 01:43, performance at 01:57:43, maintainability at 02:00:53, security at 02:05:28 and the capstone at 02:06:25. Treat the examples as design options. The gate scenarios and release probes add operational checks.

Verify version-sensitive details for the target GitHub deployment before editing.

- [Required checks and merge queues](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-required-status-checks)
- [Secure use](https://docs.github.com/en/actions/reference/security/secure-use)
- [Cache access and key matching](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching)
- [Concurrency and queue behaviour](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/control-workflow-concurrency)
