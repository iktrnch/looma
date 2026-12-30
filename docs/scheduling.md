# Scheduling and storage in Looma

The controller decides **what should happen to an issue**. The [scheduling module](../src/scheduling/mod.rs) owns the SQLite queue, Tokio worker and controller storage. The [proposed API](#proposed-controller-api) below is a design for the next iteration.

## Before and after extraction

| Caller | Before | Implemented now |
| --- | --- | --- |
| Startup and doctor | `engine::store::Store::open(path)`, then pass a cloned SQLite pool to Linear | `scheduling::Store::open(path)`, then pass a cloned store to `LinearClient::with_session_store` |
| Linear startup and webhook handling | Direct SQL in `linear/mod.rs` and `linear/webhook.rs` | `Store::linear_sessions()` and `save_linear_session(issue, session)`. Linear still checks ownership, updates its cache after persistence and maps failures to webhook retries. |
| [Engine startup and execution](../src/engine/mod.rs) | Build an Apalis worker using `Store::queue()`, inject `Data<Engine>` and call `run_issue` | `Store::run_worker(max_concurrent_issues, handler)` calls the engine with a `Dispatch`. The handler logs redacted failures and returns a result. |
| [Event routing](../src/engine/events.rs) | Engine selects maintenance jobs, combines wakes, sorts and supplies a closure to `Store::enqueue` | Engine selects issues and calls `Store::schedule(&signals, maintenance, max_transient_retries)`. Scheduling owns the snapshot, sort, attempt count and enqueue transaction. |
| Delivery lifecycle | Engine inserts and removes active tokens, clears steering and reassigns the retry identity | `Signals::start` returns a guard that releases local state and restores unconsumed input when dropped. The worker acknowledges the result in SQLite. |
| Checkpoints and cooldowns | Engine calls methods on its own store | Same operations on `scheduling::Store`. The engine still decides where to save and how long to pause. |

The old `Store::pool()` escape hatch is gone. Unit tests inject database faults inside [scheduling/testing.rs](../src/scheduling/testing.rs). The [end-to-end harness](../tests/e2e/harness.rs) independently reads the database through a read-only connection.

## What the controller reads and writes

| Data | Storage and lifetime | Call sites and semantics |
| --- | --- | --- |
| Deployment identity | `controller`, singleton row with a UUID | `Engine::with_git` calls `deployment()` to create or read the stable identity used in sandbox provisioning. |
| Workflow state | `checkpoints(issue, data)`, one JSON document per issue | `checkpoint(issue)` returns an optional [Job](../src/engine/job.rs). Routing, blocker checks and delivery startup use it. `save(&job)` replaces the entire document by issue ID. There is no revision check or history. |
| Cross-issue lookups | Same checkpoint table | `jobs()` deserializes every row. GitHub routing matches repository and PR or SHA. `wake_dependents` checks blocker IDs. Startup and periodic maintenance select unfinished work. |
| API deadlines | `cooldowns(source, until)`, Unix seconds | `defer` retains the later deadline. `cooldown` returns only a future deadline. The control API gates routing retries, scheduling and delivery startup. Codex quota gates agent execution. |
| Linear session association | `linear_sessions(issue_id, session_id)`, one current mapping per issue | May exist before a checkpoint. The client restores all mappings on startup. Session creation can replace a mapping. Prompt recovery only fills missing mappings and rejects conflicts. |
| Delivery | [deliveries](../migrations/0010_deliveries.sql), one row per issue | Each row holds the delivery and wake IDs, status, [issue ordering fields](../migrations/0011_delivery_order.sql), attempt count, attempt limit and creation time. |
| Pending input and live execution | [Signals](../src/scheduling/signals.rs) in process memory | Per-issue wake, ordering key, reconciliation and requeue flags, session creation, comment references and GitHub messages. Active cancellation tokens, steering channels and the stop set are also in memory. |
| Unrouted notifications | Two bounded channels and a retry list in `dispatch_events` | The engine retries routing separately from delivery attempts. If persisting a control cooldown fails, an in-memory deadline delays replay. |

A checkpoint includes the issue snapshot and blockers, repository and workspace identity, sandbox and branch, phase and stop state, developer and reviewer threads, attempt ID, clarification and feedback, PR and commit evidence, review and CI rounds, pending Linear changes and GitHub message IDs. The Linear session mapping is distinct from the Codex thread IDs in the checkpoint.

**Durability limit.** A webhook can receive HTTP 200 after an in-memory handoff. The queue stores the delivery identity, while the corresponding input can still be in memory. A crash can lose that input before the engine checkpoints it. Persisting accepted events before HTTP acknowledgement would require an explicit change to webhook handling.

## Audit findings

### Writes with different purposes

There are 28 production call sites for `save`. These are static counts. A single delivery can pass through several of them.

| Source | Sites | Reasons to save |
| --- | ---: | --- |
| [Engine](../src/engine/mod.rs) | 2 | Initial claim and successful completion of each workflow step |
| [Agent execution](../src/engine/execution.rs) | 5 | Record the attempt before launch, persist a thread before acknowledging it, clear or repair state after cancellation and errors |
| [Workflow](../src/engine/workflow.rs) | 21 | Record intent before mutations, retain results and markers, checkpoint accepted input and track phase changes |

- **Possible duplicate writes.** `flush` saves before pending Linear work and again after clearing it. A successful return to `advance_job` can immediately save the same state again. Review and clarification paths also save before calling `flush`. Check for unchanged state at these boundaries before eliminating any write.
- **Necessary intermediate writes.** Saving a thread before acknowledging it, a review marker before posting, publication intent before a push and handled message IDs after replies protects recovery. A single write at delivery completion cannot replace these.
- **Repeated full reads.** All three uses of `jobs()` filter in memory. Repository and blocker lookups can narrow the result set. Keep the phase and eligibility rules in the controller.
- **Overlapping responsibilities.** The previous `run_issue` adapter and public pool accessor were removable. `advance` still manages a delivery around `advance_job`, which handles the workflow. `Signals::pending` and `wake` differ because only the latter always refreshes identity and requests reconciliation.
- **Timers.** The engine retains the 250 ms routing retry and scheduling tick, plus periodic maintenance. The worker wakes when a queue write commits or a task finishes.

## SQLite queue and Tokio worker

The controller takes the process lock before opening the database. Only `Engine::run` returns interrupted deliveries to pending and runs startup reconciliation before dispatch. Opening the store in `doctor` or an observer leaves running work alone. Existing checkpoints survive the switch from Apalis. The new queue starts empty and ignores the old queue tables.

The [worker](../src/scheduling/worker.rs) fills free slots in a Tokio `JoinSet`. Before claiming work it checks the persisted control cooldown. It waits for the deadline while continuing to acknowledge in-flight tasks and rechecks the deadline when it wakes. If a cooldown starts between the check and execution, the handler defers the delivery. SQLite returns it to pending with its original ID and attempt count.

Each claim uses one SQLite `UPDATE … RETURNING` statement. When idle the worker waits on a `Notify` shared by clones of the controller's store. A committed enqueue can signal before the worker starts waiting. The notification persists until consumed. One wake is enough because the worker checks SQLite for more work until capacity is full or the queue is empty.

| State | Transition |
| --- | --- |
| Pending | Claim the highest priority pending row and change it to running. Further enqueue attempts preserve this delivery and its budget. |
| Running | On success mark completed. On failure or task panic return to pending if attempts remain, otherwise mark exhausted. Each acknowledgement checks the delivery ID, status and prior attempt count. |
| Completed | Retain the last result until a new enqueue replaces the row with a fresh delivery. |
| Exhausted | Preserve the row until distinct input or maintenance reopens it. |

Shutdown drops the worker and aborts outstanding tasks. A claim or acknowledgement error stops the worker and propagates to the controller. At restart an unacknowledged attempt can run again with the same delivery ID and the same count of previously acknowledged attempts. This makes delivery at least once. Workflow checkpoints and stable external markers remain essential when a remote write succeeds before the controller stops.

### Delivery rules

[Queue insertion](../src/scheduling/queue.rs) takes a SQLite write transaction before snapshotting pending input. Moving that snapshot outside the transaction can race the acknowledgement of a final attempt. Pending input takes precedence over maintenance for the same issue. SQLite orders all pending deliveries by Linear priority, resumed work first on ties, issue creation time and issue ID. Unset priority sorts last. Migration 0011 restores these values from checkpoints where available. Older rows without a checkpoint have no recoverable priority and sort as new issues with unset priority.

The first attempt plus `max_transient_retries` form one budget. Input coalesced before execution shares it. Restored input alone cannot reset it. Distinct input arriving during the final attempt can reopen that issue without resetting unrelated failures. Maintenance may reopen exhausted deliveries in its due set. An empty maintenance selection still differs from an ordinary tick when pending wakes exist.

The [queue tests](../src/scheduling/tests.rs) cover competing claims, stale acknowledgements, restart, wake notification timing, handler panic and acknowledgement failure. The [delivery tests](../src/engine/tests/delivery.rs) cover coalescing and retry budgets. The [engine tests](../src/engine/tests.rs) also cover capacity, orphan recovery and interrupted turns.

## Proposed controller API

Keep a concrete `Scheduler` with a small public interface inside Looma. Keep SQL, locks, worker types and retry identities private. The following signatures describe a proposal. They are not available in this iteration.

| Current controller operation | Proposed call | Contract |
| --- | --- | --- |
| Open a store and pass concurrency and retry limits on later calls | `Scheduler::open(path, limits)` | Configure capacity and retry budget once. Keep `deployment()` and `close()`. |
| Lock `Signals`, inspect pending state, merge input and refresh a task | `scheduler.wake(issue, input)` | Accept controller-approved input. Return whether it was newly queued, merged or already present so the controller can decide what to report. |
| Call `jobs()` and filter all rows | `scheduler.jobs(query)` | Support all jobs, repository and blocker-ID queries. The controller applies workflow rules to results. |
| Pass a mutex and optional iterator to `schedule` | `scheduler.reconcile(issues)` | Submit the controller's selected maintenance work. Ordinary wakes schedule themselves. |
| Run worker, start delivery and take wakes between phases | `scheduler.run(shutdown, handler)` | Give the handler a `Delivery` with issue ID, cancellation token and pending input. The scheduler owns capacity, exclusivity, release and retry accounting. |
| Access the active map and steering senders | `scheduler.interrupt(issue)`, `delivery.attach_steering(sender)`, `scheduler.try_steer(issue, input)` | The controller authorizes steering and decides whether to stop. Preserve pending input when live delivery fails. |
| Load and save a whole job | `scheduler.checkpoint(issue)`, `delivery.save(&job)` | Keep intermediate saves explicit. Reject a save for a different issue. Return storage failures to the handler. |
| Return a completion, deferral or error and drop the active guard | `handler(&mut delivery) -> Result<Outcome>` | The controller returns `Complete`, `Retry` or `DeferUntil(deadline)`. The scheduler retains unconsumed input, treats unexpected errors as failures and leaves blocked or cancelled phases to the controller. |
| Pass string literals to `defer` and `cooldown` | `scheduler.defer(source, until)`, `scheduler.cooldown(source)` | Use typed `Control` and `Codex` sources. Preserve the maximum deadline across restarts. |
| Pass the entire store to Linear | `scheduler.linear_sessions()` returning a handle with `load_all()` and `save(issue, session)` | Limit access to the two operations Linear uses. Keep ownership checks and webhook responses in Linear. |

The key API decision is **when input counts as consumed**. A delivery can progress through several phases and take more input between them. Let the controller mark input consumed only after the corresponding checkpoint succeeds. Returning from the handler must leave later arrivals available for another delivery.
