# DEV-30 runtime investigation

On 2027-01-01, the live lifecycle test passed on Arch Linux x86-64, KVM, SBX v0.57.0 revision 9d19048e5ee8fb0caeefbb564ec858260a6ce6dc. No model calls were made.

The disposable shell worker 52b70292-366e-4787-a38f-9f0c824ebf7b completed creation, name lookup, inspection, start, file transfer, stop, daemon restart, retained-file verification, start and deletion. Repeated deletion succeeded and starting its deleted ID failed safely. The existing client reconnected after the socket changed.

Run the explicit daemon-restart variant only on a disposable daemon or when other workloads are stopped.

```sh
LOOMA_SANDBOX_TEST_SOCKET=/absolute/path/to/sandboxd.sock \
LOOMA_SANDBOX_TEST_RESTART=1 \
cargo test --locked --test sandbox real_local_microvm_lifecycle -- --ignored --nocapture
```

The original missing-worker failure was not reproduced. Available evidence cannot establish whether its cause was delayed visibility, failed provisioning or stale persisted state. No retry counts were increased and no speculative lifecycle change was made. Existing fixture tests cover delayed inspection, missing saved resources and daemon response failures. The original failing worker ID and sanitized daemon operation results are still needed to establish the cause. DEV-30 remains open for this investigation.
