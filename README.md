# Twillom

Twillom turns selected Linear issues into reviewed GitHub pull requests on one Linux host. A human controls the queue in Linear and merges on GitHub. The `factory` executable has no merge operation.

## Try it locally

Use current stable Rust with Clippy and rustfmt, a C toolchain, CMake, Git, OpenSSH, Bubblewrap and a Linux host with unprivileged user namespaces. This is one Cargo package. SQLite migrations are embedded.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo build --release
target/release/factory --help
```

Tests use disposable repositories and databases, fixture CLI processes and local HTTP mocks. They need loopback sockets. Two namespace tests skip on machines where Bubblewrap cannot start. Use `cargo test --all-features -- --nocapture` to see skip diagnostics. The service refuses to launch agents without a working sandbox.

## Install on a dedicated machine

Start with a private, expendable project. The example assumes a dedicated unprivileged user and group named `twillom` with home `/var/lib/twillom`. Keep the checkout, service configuration, database and SSH keys outside agent workspaces. Use a quota-limited local filesystem for service state.

```sh
sudo install -m 0755 target/release/factory /usr/local/bin/factory
sudo install -d -o twillom -g twillom -m 0700 /var/lib/twillom /var/lib/twillom/workspaces
sudo install -d -m 0755 /etc/twillom/prompts
sudo install -m 0644 prompts/*.md /etc/twillom/prompts/
sudo install -m 0644 factory.example.toml /etc/twillom/factory.toml
sudo install -m 0644 deploy/twillom.service /etc/systemd/system/
```

Install native Linux CLI executables at the configured paths. Use actual binaries, since wrappers that depend on adjacent Node modules may fail inside the sandbox. The CLI contracts were checked with Codex 0.177.3 and Claude Code 2.1.352. Use `doctor` again after any upgrade.

### Set up Linear and GitHub

1. Create the workflow states in [the example](factory.example.toml), including AI Review and Human Review. Edit the names to match your team. The first terminal state is the destination for a verified merge. Set the team and project UUIDs. Use one repository per unique pair. Scope work with the configured label. Each issue should have a responsible human assigned and subscribed. Blockers must have a completed workflow type. A factory blocker also needs a recorded merge reachable from the target branch.
2. Give a dedicated [Linear API identity](https://linear.app/developers/graphql) access to read issues, projects, workflow states, relations and comments, update issues and create comments. Use a personal API key authorized for automation as the raw authorization value. Disable overlapping GitHub-to-Linear state automation except compatible merge-to-Done behavior. Keep issue notifications enabled for the responsible human. Twillom posts human attention and readiness on the issue. Linear controls subscriber delivery and may also notify on progress.
3. Set the GitHub owner/name, matching SSH URL, base branch, Git author and exact required check names. Use a repository-scoped fine-grained API token with pull requests read/write and contents, checks and commit statuses read. Give the dedicated Git identity SSH push access to job branches only. Provision a verified GitHub host key and a dedicated key under the service user's `.ssh`. Git uses batch mode with strict host verification. Global Git configuration is ignored.
4. **Protect every target branch on GitHub.** Require a human review, current required checks from trusted sources, up-to-date branches and any required merge queue. Deny the factory identities direct updates, bypass, deletion, force pushes and merge authority. Restrict their writable refs to `twillom/*` using repository rules. Verify effective permissions independently. See [GitHub branch protection](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-protected-branches/about-protected-branches).
5. Configure CI to run for each job head, with read-only permissions, no deployment credentials and disposable isolated runners. Do not expose secrets to branch builds. Twillom rejects changes under `.github/workflows`. Repository code can still influence builds. Required checks must be observable on the actual head commit. Missing, skipped, cancelled, stale and unavailable results cannot pass. A failing check triggers rework before AI review. Regressions after handoff require human intervention.

### Configure agents and credentials

Edit `/etc/twillom/factory.toml`. Prompt paths are relative to that file. Other paths must be absolute. Keep the configuration, prompts, binaries and executable hooks operator-owned. Restart to reload.

The example uses **Codex with your ChatGPT subscription for both development and review**. Each role sets `provider = "codex"`, `binary` and `codex_auth_dir`, with an optional `model`. If you are updating an existing config, replace the developer's `api_key_env` with `codex_auth_dir` and set the reviewer to the same Codex configuration. Its review sessions still start fresh.

Create the login directory and sign in as the service user. Enable device-code login in your ChatGPT settings or have your workspace admin enable it. On a workstation with a browser, you can leave off `--device-auth`. [Codex authentication](https://developers.openai.com/codex/auth/)

```sh
sudo install -d -o twillom -g twillom -m 0700 /var/lib/twillom/codex-auth
sudo -u twillom -H env CODEX_HOME=/var/lib/twillom/codex-auth /usr/bin/codex login --device-auth -c 'cli_auth_credentials_store="file"' -c 'forced_login_method="chatgpt"'
sudo -u twillom chmod 0600 /var/lib/twillom/codex-auth/auth.json
sudo -u twillom -H env CODEX_HOME=/var/lib/twillom/codex-auth /usr/bin/codex login status -c 'cli_auth_credentials_store="file"'
```

Expect `Logged in using ChatGPT`. Twillom checks the saved login in its sandbox, runs with subscription authentication, blocks on login errors and backs off on rate limits. It serializes subscription-backed attempts so refreshes use the latest credentials, while keeping job sessions separate. If the cache becomes invalid, stop the service, run the login command again and restart. Treat `auth.json` like a password and use this mode only for trusted private repositories. [Codex authentication in automation](https://developers.openai.com/codex/noninteractive/#authenticate-in-automation)

The subscription setup needs **`LINEAR_API_KEY` and `GITHUB_TOKEN`** for the integrations. Supply them through a secret manager or the root-owned, mode 0600 systemd environment file at `/etc/twillom/credentials`.

Existing API-billed role configurations still work. Use `api_key_env` instead of `codex_auth_dir` if you intentionally use that billing mode for Codex or Claude. Claude authentication still uses its API key. Keep all secret values out of TOML, Git and issue text.

### Start and operate

Run as the service user with the same environment as systemd. The service runs doctor before starting. Doctor checks paths, available space, state names, project membership, Git remote/base, GitHub reads, sandboxed CLI capabilities and the saved ChatGPT login when configured. It initializes local SQLite and makes no inference calls. It cannot prove write permissions, billing, future model availability or effective branch rules.

If a configured Linear status is missing, interactive `factory doctor` lists the proposed statuses by team and asks whether to create them. Review the names and categories before answering `y`. The API key must belong to someone who can manage the team workflow. Automated checks and daemon startup report missing statuses without prompting. If a request fails partway through setup, rerun `doctor` to see which statuses are still missing.

```sh
cd /etc/twillom
factory doctor
factory run
```

Alternatively use `sudo systemctl daemon-reload` then `sudo systemctl enable --now twillom`. Use `journalctl -u twillom -f` for JSON event logs. Do not run a second daemon. From another shell as the service user, use the same configuration path with `-c` when outside the configuration directory.

| Command | Effect |
| --- | --- |
| `factory status` | Local JSON with phase, PR, review round, attempts, reason, pending marker and Unix retry deadline |
| `factory pause` | Persistently stop new dispatch and let existing workers drain |
| `factory pause --cancel-active` | Also interrupt existing agent attempts |
| `factory resume` | Lift global pause |
| `factory cancel <issue-id>` | Persistently suppress this issue ID, including future polls. Retain the workspace |
| `systemctl stop twillom` | Send SIGTERM, cancel and reap subprocesses, then stop the service |

Use Linear for reversible controls. Move an issue to Blocked, answer on the issue and move it to Todo or Rework for a fresh budget. Human Review waits for a human rework request or merge. Done by itself records no merge. Reopening a closed or merged PR's issue creates a new generation. Use a new issue after a permanent CLI cancellation.

## Execution and recovery

The [scheduler](src/engine.rs) sorts by Linear priority, existing work, creation time and immutable ID. A SQLite reservation limits active jobs. Each generation has an independent Git checkout and provider-specific developer home. The workflow records intentions in the job checkpoint before Git or status writes and uses an outbox with stable markers for Linear comments. Reconciliation checks the remote branch, PR identity and the bot's own markers before retries. Validated results are saved transactionally with attempt completion.

The developer hands off a candidate, verification evidence and limitations. Twillom commits changes, pushes only the job branch and creates or updates its PR. After CI the reviewer gets a separate read-only snapshot, exact diff, issue, guidance and prior findings. Structured verdicts must match head and base. High and medium findings block approval. Advisory findings do not. Reviews start fresh. Rework retains the branch, reads back the Linear handoff and resumes the developer where possible. A lost session falls back to issue and branch context. Readiness rechecks the PR and CI. An external merge without gate evidence produces an audit discrepancy.

The defaults are 30 seconds between polls, two concurrent issues, five reviews, three CI reworks and three transient retries. Tune `[service]` and `[workflow]` independently. Retries use bounded exponential delays with jitter and respect longer supplied delays. Model throttling pauses that provider. Control API throttling conservatively pauses dispatch. CI waits have a separate deadline. Usage logs distinguish unknown counts.

After a crash, restart with the same database, root and configuration. An exclusive instance lock and an inherited child lock prevent replacement while a supervisor child still holds the lock. Never remove lock files to force progress. Inspect surviving processes, SQLite status, the branch and dirty files. Interrupted developer work is retained for explicit inspection and requeue. For diverged branches, pause, update the retained job branch manually using normal Git history, verify clean matching local and remote heads and requeue. Never reset a dirty checkout. Preserve the database, WAL and workspaces together when backing up. Stop the service before a filesystem copy.

## Trust boundary and limitations

- Single Linux host, GitHub.com SSH remotes and local SQLite only. No inbound service. Keep database and workspace paths outside mounted system runtime directories. Use a dedicated host with no production secrets, private network services, cloud metadata access or privileged sockets.
- Bubblewrap isolates files, processes and session homes. Developer Git metadata and the entire reviewer checkout are read-only. Both have disposable scratch. Network is shared for API access. Restrict egress and host-local access externally. The running provider credential, including a subscription login, is sensitive to hostile code within that sandbox. Use trusted repositories and contributors. Do not run untrusted public submissions under this policy.
- Optional setup, before/after developer and cleanup hooks run as **trusted host programs** from absolute paths, without shell interpolation, with bounded execution and minimal environment. They must be idempotent and safe on untrusted directories. Never invoke project scripts outside isolation.
- Configure filesystem quotas, journald retention and disk alerts. Dispatch stops below `min_free_mb`. Git command output and UTF-8 diffs are capped at 2 MiB, agent prompts at 10 MB and structured results at 20 KB. Keep evidence concise. No shared build cache. Omit `retention_days` to retain everything. Only verified clean, published merged workspaces are eligible for cleanup. Ignored files, submodules, dirty work, superseded generations and abandoned crash scratch may require manual inspection and cleanup.
- Linear has no atomic compare-and-set with GitHub or SQLite. A remote change can still race the final read. Do not enable competing phase automation. External side effects are reconciled, without distributed exactly-once guarantees. Keep sensitive data out of issue history, prompts and code. Known credential values are redacted from output before publication. Arbitrary embedded secrets cannot be reliably detected.
- Live CI, notifications, branch rules, actual provider session continuity and billing must be checked in the [disposable acceptance procedure](ACCEPTANCE.md). Local mocks do not establish production readiness.
