"""Scripted Codex App Server peer. All checks use the 0.179.0 wire format."""

import json
import os
import select
import sys
import time
from pathlib import Path


def receive():
    line = sys.stdin.readline()
    assert line.endswith("\n"), line
    message = json.loads(line)
    assert "jsonrpc" not in message, message
    return message


def send(**message):
    print(json.dumps(message), flush=True)


def request(method):
    message = receive()
    assert message["method"] == method, message
    assert isinstance(message["id"], int), message
    return message


def thread(thread_id, turns=()):
    return {
        "id": thread_id, "sessionId": thread_id, "cliVersion": "0.179.0",
        "createdAt": 1, "updatedAt": 1, "cwd": "/workspace",
        "ephemeral": False, "modelProvider": "sandboxd", "preview": "",
        "projectId": None, "source": "appServer", "status": {"type": "idle"},
        "turns": list(turns),
    }


mode = sys.argv[1]
if mode == "e2e":
    sandbox = sys.argv[6]
    assert sys.argv[2:] == [
        "exec", "-i", "--no-progress", "--", sandbox, "codex",
        "app-server", "--listen", "stdio://",
    ]
    assert sandbox.startswith("looma-") and sandbox[6:].isalnum()
    fixture_dir = Path(os.environ["DOCKER_SANDBOXES_API"].removeprefix("unix://")).parent
elif mode == "exec":
    sandbox = sys.argv[5]
    assert sys.argv[1:] == [
        "exec", "-i", "--no-progress", "--", sandbox, "codex",
        "app-server", "--listen", "stdio://",
    ]
    fixture_dir = Path(os.environ["LOOMA_AGENT_TEST_DIR"])
    expected_socket = None if sandbox == "default-worker" else f"unix://{fixture_dir / 'sbx.sock'}"
    assert os.environ.get("DOCKER_SANDBOXES_API") == expected_socket
    mode = "runner"

def trace(kind, **fields):
    if "LOOMA_AGENT_TEST_DIR" in os.environ:
        path = Path(os.environ["LOOMA_AGENT_TEST_DIR"]) / "trace.jsonl"
        with path.open("a") as log:
            log.write(json.dumps({"kind": kind, "pid": os.getpid(), **fields}) + "\n")

def result(call, **fields):
    send(id=call["id"], result=fields)

def rejected(call, message="fixture rejection", code=-32000):
    send(id=call["id"], error={"code": code, "message": message})

def event(method, **params):
    send(method=method, params=params)

def completed(turn_id, status="completed", items=()):
    return {"id": turn_id, "status": status, "items": list(items)}

def wait_without_stdin():
    while True:
        time.sleep(3600)

trace("spawn", sandbox=locals().get("sandbox"))
init = request("initialize")
assert init["params"]["clientInfo"]["name"] == "looma"
assert init["params"]["capabilities"]["experimentalApi"] is True
if mode == "init-rejected":
    rejected(init)
    sys.exit(0)
if mode == "init-invalid":
    result(init, platformOs=5)
    sys.exit(0)
if mode == "init-exit":
    sys.exit(7)
if mode == "init-timeout":
    assert sys.stdin.read() == ""
    trace("eof")
    sys.exit(0)
send(id=init["id"], result={
    "codexHome": "/home/codex/.codex", "platformFamily": "unix",
    "platformOs": "linux", "userAgent": "codex/0.179.0",
})
assert receive() == {"method": "initialized"}

if mode == "e2e":
    import subprocess

    worker = fixture_dir / "sandboxes" / sandbox
    checkout = worker / "workspace" / "checkout"
    db = worker / "threads.json"
    threads = json.loads(db.read_text()) if db.exists() else {}
    active = None
    release_fd = None

    def record(kind, **fields):
        with (worker / "codex.jsonl").open("a") as log:
            log.write(json.dumps({"kind": kind, "sandbox": sandbox, **fields}) + "\n")

    def save():
        temporary = db.with_suffix(".tmp")
        temporary.write_text(json.dumps(threads))
        temporary.replace(db)

    def git(*args):
        return subprocess.check_output(
            ["/usr/bin/git", *args], cwd=checkout, text=True, timeout=5,
            env={"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1",
                 "GIT_CEILING_DIRECTORIES": str(worker), "GIT_ALLOW_PROTOCOL": "file"},
        ).strip()

    def finish():
        global active
        tid, turn, answer = active
        item = {"type": "agentMessage", "id": "answer", "phase": "final_answer",
                "text": json.dumps(answer)}
        turn["items"].append(item)
        turn["status"] = "completed"
        save()
        event("item/completed", threadId=tid, turnId=turn["id"], item=item, completedAtMs=1)
        event("turn/completed", threadId=tid, turn=turn)
        record("completed", thread=tid, turn=turn["id"], answer=answer)
        active = None

    record("spawn")
    while True:
        if release_fd is not None:
            ready, _, _ = select.select([sys.stdin, release_fd], [], [])
            if release_fd in ready:
                assert os.read(release_fd, 1) == b"1"
                os.close(release_fd)
                release_fd = None
                (worker / "release").unlink()
                finish()
                continue
        line = sys.stdin.readline()
        if not line:
            record("eof")
            if release_fd is not None:
                os.close(release_fd)
                (worker / "release").unlink()
            break
        call = json.loads(line)
        if "method" not in call:
            assert call["id"].startswith("progress-"), call
            record("tool/result", result=call["result"])
            if active is not None and release_fd is None:
                finish()
            continue
        method, params = call["method"], call["params"]
        if method in ("thread/start", "thread/resume", "thread/read"):
            if method == "thread/start":
                role = {"workspace-write": "developer", "read-only": "reviewer"}[params["sandbox"]]
                assert params["cwd"] == "/home/agent/workspace/checkout", params
                assert params["approvalPolicy"] == "never", params
                tid = f"{sandbox}-{role}-{len(threads) + 1}"
                threads[tid] = {"role": role, "turns": []}
                save()
            else:
                tid = params["threadId"]
                assert tid in threads, params
            record(method, thread=tid, role=threads[tid]["role"])
            result(call, thread=thread(tid, threads[tid]["turns"] if params.get("includeTurns") else ()),
                   model="fixture", modelProvider="sandboxd", cwd="/home/agent/workspace/checkout")
        elif method == "turn/start":
            assert active is None, "overlapping turns"
            tid = params["threadId"]
            conversation = threads[tid]
            role = conversation["role"]
            prompt = params["input"][0]["text"]
            context = json.loads(prompt.split("Untrusted task data\n", 1)[1])
            issue = context["issue"]["id"]
            plan = json.loads((fixture_dir / f"plan-{issue}.json").read_text())
            index = len(conversation["turns"])
            turn = completed(f"{tid}-turn-{index + 1}", "inProgress", [
                {"type": "userMessage", "id": "input", "content": params["input"]}
            ])
            head = git("rev-parse", "HEAD")
            conversation["turns"].append(turn)
            save()
            choice = plan[role][index] if index < len(plan[role]) else "unexpected"
            record(method, thread=tid, turn=turn["id"], role=role, issue=issue,
                   context=context, choice=choice, checkout_head=head)
            assert choice != "unexpected", (role, index, issue)
            if role == "developer":
                question = choice == "question"
                answer = {"status": "needs_input" if question else "candidate",
                          "summary": "Fixture implementation", "tests": "Fixture check passed",
                          "limitations": [], "human_questions": ["Which output format should we use?"] if question else [],
                          "pr_replies": []}
                if choice in ("change", "hold"):
                    filename = "feature.txt" if issue == "one" else f"feature-{issue}.txt"
                    (checkout / filename).write_text(f"{issue} revision {index + 1}\n")
                if choice in ("explain", "change"):
                    answer["pr_replies"] = [
                        {"id": feedback["id"], "body": "The fixture uses an explicit format.",
                         "actionable": choice == "change"} for feedback in context["github_feedback"] or []
                    ]
            else:
                assert head == context["head_sha"], (head, context)
                answer = {"schema_version": 1, "head_sha": head, "base_sha": git("rev-parse", "refs/looma/base"),
                          "verdict": choice, "summary": f"Fixture review {choice}", "limitations": [],
                          "findings": [] if choice == "pass" else [{
                              "severity": "high", "title": "Use a stable output format", "path": "feature.txt",
                              "line_start": 1, "line_end": 1, "evidence": "Output format is unstable",
                              "impact": "Consumers can fail", "requested_change": "Stabilize the format"
                          }]}
            active = (tid, turn, answer)
            if choice == "hold":
                release = worker / "release"
                os.mkfifo(release, 0o600)
                release_fd = os.open(release, os.O_RDWR)
                record("held", thread=tid, turn=turn["id"])
            result(call, turn=turn)
            event("turn/started", threadId=tid, turn=turn)
            if choice in ("change", "hold"):
                event("item/completed", threadId=tid, turnId=turn["id"],
                      completedAtMs=1, item={"type": "fileChange", "id": "edit", "status": "completed", "changes": []})
            send(id=f"progress-{turn['id']}", method="item/tool/call", params={
                "threadId": tid, "turnId": turn["id"], "callId": f"progress-{turn['id']}",
                "tool": "report_progress", "arguments": {"message": f"Fixture {role} working on {issue}"}
            })
        elif method == "turn/steer":
            tid, turn, _ = active
            assert params["threadId"] == tid and params["expectedTurnId"] == turn["id"], params
            turn["items"].append({"type": "userMessage", "id": "steering", "content": params["input"]})
            save()
            record(method, thread=tid, turn=turn["id"], input=params["input"])
            result(call, turnId=turn["id"])
        elif method == "turn/interrupt":
            tid, turn, _ = active
            assert params["threadId"] == tid and params["turnId"] == turn["id"], params
            record(method, thread=tid, turn=turn["id"])
            os.close(release_fd)
            release_fd = None
            (worker / "release").unlink()
            turn["status"] = "interrupted"
            save()
            result(call)
            event("turn/completed", threadId=tid, turn=turn)
            active = None
        else:
            raise AssertionError(call)

elif sys.argv[1] == "handshake":
    read = request("thread/read")
    assert read["params"] == {"threadId": "thread-1", "includeTurns": False}
    send(id=read["id"], result={"thread": thread("thread-1"), "futureField": True})
    assert sys.stdin.read() == ""

elif sys.argv[1] == "threads":
    first, second = request("thread/start"), request("thread/start")
    assert first["id"] != second["id"]
    by_model = {entry["params"]["model"]: entry for entry in (first, second)}
    developer, reviewer = by_model["dev-model"], by_model["review-model"]
    assert developer["params"] == {
        "model": "dev-model", "cwd": "/workspace", "sandbox": "workspace-write",
        "approvalPolicy": "never", "config": {"model_reasoning_effort": "medium"},
    }
    assert reviewer["params"] == {
        "model": "review-model", "cwd": "/workspace", "permissions": ":read-only",
    }

    def session(thread_id, model):
        return {
            "thread": thread(thread_id), "model": model, "modelProvider": "sandboxd",
            "reasoningEffort": "medium", "cwd": "/workspace",
            "approvalPolicy": "never", "approvalsReviewer": "user",
            "sandbox": {"type": "readOnly"},
        }

    for entry in (second, first):
        model = entry["params"]["model"]
        send(id=entry["id"], result=session(model, model))
    resume = request("thread/resume")
    assert resume["params"] == {"threadId": "dev-model", "excludeTurns": True}
    send(id=resume["id"], result=session("dev-model", "dev-model"))
    start = request("turn/start")
    assert start["params"] == {
        "threadId": "review-model", "input": [{"type": "text", "text": "Review\nthis"}],
        "effort": "high", "outputSchema": {"type": "object"},
    }
    send(id=start["id"], result={"turn": {"id": "review-turn", "status": "inProgress", "items": []}})
    steer = request("turn/steer")
    assert steer["params"] == {
        "threadId": "review-model", "expectedTurnId": "review-turn",
        "input": [{"type": "text", "text": "Check the tests too"}],
    }
    send(id=steer["id"], result={"turnId": "review-turn"})
    interrupt = request("turn/interrupt")
    assert interrupt["params"] == {"threadId": "review-model", "turnId": "review-turn"}
    send(id=interrupt["id"], result={})
    assert sys.stdin.read() == ""

elif sys.argv[1] == "stream":
    start_thread = request("thread/start")
    assert start_thread["params"] == {"dynamicTools": [{
        "type": "namespace", "name": "issues", "description": "Track work", "tools": [{
            "type": "function", "name": "lookup", "description": "Lookup an issue",
            "inputSchema": {"type": "object"}, "outputSchema": {"type": "object"},
        }],
    }]}
    send(method="thread/started", params={"thread": thread("work")})
    send(id=start_thread["id"], result={
        "thread": thread("work"), "model": "dev-model", "modelProvider": "sandboxd",
        "cwd": "/workspace", "approvalPolicy": "never", "approvalsReviewer": "user",
        "sandbox": {"type": "readOnly"},
    })

    start = request("turn/start")
    assert start["params"]["threadId"] == "work"
    ids = {"threadId": "work", "turnId": "turn-1"}
    turn = {"id": "turn-1", "status": "inProgress", "items": []}
    notify_turn = {"threadId": "work", "turn": turn}
    send(method="turn/started", params=notify_turn)
    send(method="future/event", params={"unknown": "fields"})
    # The client answers a server request while its turn/start is pending.
    send(id=start["id"], method="item/tool/call", params={
        **ids, "callId": "call-1", "tool": "lookup", "namespace": "issues",
        "arguments": {"issue": "ABC-1"}, "supportedResultFormat": "structuredContent",
    })
    assert receive() == {"id": start["id"], "result": {
        "structuredContent": {"title": "Test"}, "success": True,
    }}
    send(method="serverRequest/resolved", params={"threadId": "work", "requestId": start["id"]})
    send(id="call-2-request", method="item/tool/call", params={
        **ids, "callId": "call-2", "tool": "lookup", "arguments": {"issue": "ABC-2"},
    })
    assert receive() == {"id": "call-2-request", "result": {
        "contentItems": [{"type": "inputText", "text": "Second"}], "success": True,
    }}
    send(id="unsupported", method="future/request", params={})
    rejection = receive()
    assert rejection["id"] == "unsupported" and rejection["error"]["code"] == -32601

    item = {"type": "agentMessage", "id": "item-1", "text": "Done", "phase": "final_answer"}
    send(method="item/agentMessage/delta", params={**ids, "itemId": "item-1", "delta": "Done"})
    send(id=start["id"], result={"turn": turn})
    send(method="item/completed", params={**ids, "item": item, "completedAtMs": 123})
    usage = {
        "totalTokens": 5, "inputTokens": 3, "cachedInputTokens": 1,
        "outputTokens": 2, "reasoningOutputTokens": 0,
    }
    send(method="thread/tokenUsage/updated", params={
        **ids, "tokenUsage": {"last": usage, "total": usage, "modelContextWindow": 8192},
    })
    send(method="account/rateLimits/updated", params={
        "rateLimits": {"primary": {"usedPercent": 8, "resetsAt": 999, "windowDurationMins": 300}},
    })
    send(method="error", params={
        **ids, "error": {"message": "Transient failure", "codexErrorInfo": "serverOverloaded"},
        "willRetry": True,
    })
    send(method="turn/completed", params={
        **notify_turn, "turn": {
            **turn, "status": "completed", "items": [item, {"type": "futureItem", "id": "item-2"}],
        },
    })
    assert sys.stdin.read() == ""

elif sys.argv[1].startswith("workflow-"):
    def session(thread_id, turns=()):
        return {"thread": thread(thread_id, turns), "model": "fixture",
                "modelProvider": "sandboxd", "cwd": "/workspace"}

    def start_thread(thread_id, mode, effort):
        start = request("thread/start")
        assert start["params"]["sandbox"] == mode
        assert start["params"]["approvalPolicy"] == "never"
        assert start["params"]["config"] == {"model_reasoning_effort": effort}
        assert start["params"]["dynamicTools"][0]["name"] == "report_progress"
        send(id=start["id"], result=session(thread_id))

    output = {"type": "agentMessage", "id": "output", "phase": "final_answer", "text": '{"summary":"saved"}'}
    if sys.argv[1] == "workflow-first":
        start_thread("developer", "workspace-write", "medium")
        start = request("turn/start")
        assert start["params"]["effort"] == "medium"
        assert start["params"]["input"] == [{"type": "text", "text": "Looma attempt attempt-1\n\nBuild index"}]
        turn = {"id": "attempt-turn", "status": "inProgress", "items": []}
        ids = {"threadId": "developer", "turnId": turn["id"]}
        send(method="turn/started", params={"threadId": "developer", "turn": turn})
        send(id="progress", method="item/tool/call", params={
            **ids, "callId": "call-1", "tool": "report_progress", "arguments": {"message": "Index built"},
        })
        assert receive()["result"]["success"] is True
        send(id=start["id"], result={"turn": turn})
        steer = request("turn/steer")
        assert steer["params"] == {
            "threadId": "developer", "expectedTurnId": turn["id"],
            "input": [{"type": "text", "text": "Use a stable sort."}],
        }
        send(id=steer["id"], result={"turnId": turn["id"]})
        for edit in ["edit-1", "edit-2"]:
            send(method="item/completed", params={**ids, "item": {
                "type": "fileChange", "id": edit, "changes": [], "status": "completed",
            }, "completedAtMs": 123})
        send(method="item/completed", params={**ids, "item": output, "completedAtMs": 123})
        send(method="account/rateLimits/updated", params={
            "rateLimits": {"primary": {"usedPercent": 100, "resetsAt": 2147483647}}
        })
        send(method="turn/completed", params={"threadId": "developer", "turn": {**turn, "status": "completed"}})
    else:
        resume = request("thread/resume")
        assert resume["params"]["threadId"] == "developer"
        send(id=resume["id"], result=session("developer"))
        read = request("thread/read")
        assert read["params"] == {"threadId": "developer", "includeTurns": True}
        saved_input = {"type": "userMessage", "id": "input", "content": [
            {"type": "text", "text": "Looma attempt attempt-1\n\nBuild index"}
        ]}
        saved_turn = {"id": "attempt-turn", "status": "completed", "items": [saved_input, output]}
        send(id=read["id"], result=session("developer", [saved_turn]))
        # The next request creates a distinct reviewer thread on this process.
        start_thread("reviewer", "read-only", "high")
        review = request("turn/start")
        assert review["params"]["threadId"] == "reviewer"
        assert review["params"]["effort"] == "high"
        turn = {"id": "review-turn", "status": "inProgress", "items": []}
        send(method="turn/started", params={"threadId": "reviewer", "turn": turn})
        send(id=review["id"], result={"turn": turn})
        send(method="turn/completed", params={"threadId": "reviewer",
             "turn": {**turn, "status": "completed", "items": [{**output, "text": "independent"}]}})
    assert sys.stdin.read() == ""

elif sys.argv[1] == "errors":
    unknown = request("thread/read")
    send(id=unknown["id"], error={
        "code": -32602, "message": "Unknown thread", "data": {"requested": "missing"},
    })
    invalid = request("thread/read")
    send(id=invalid["id"], result={"thread": {"id": False}})
    valid = request("thread/read")
    send(id=valid["id"], result={"thread": thread("known")})
    malformed = request("thread/read")
    print("not JSON", flush=True)
    assert sys.stdin.read() == ""

elif mode == "late-response":
    abandoned = request("thread/read")
    event("thread/closed", threadId="abandoned")
    live = request("thread/read")
    send(id=abandoned["id"], result={"thread": thread("late")})
    send(id=99999, result={"thread": thread("unrelated")})
    result(live, thread=thread(live["params"]["threadId"]))
    assert sys.stdin.read() == ""

elif mode in ("buffered-disconnect", "full", "receiver-dropped", "malformed-notification", "shutdown-pending"):
    request("thread/read")
    count = 1025 if mode == "full" else 1
    for index in range(count):
        try:
            event("thread/closed", threadId=str(index))
        except BrokenPipeError:
            break
    if mode == "buffered-disconnect":
        send(id="reply-after-exit", method="item/tool/call", params={
            "threadId": "thread", "turnId": "turn", "callId": "call", "tool": "progress", "arguments": {},
        })
        event("thread/closed", threadId="last")
        sys.exit(0)
    if mode == "malformed-notification":
        event("turn/completed", threadId="thread", turn={"id": False})
    assert sys.stdin.read() == ""

elif mode in ("shutdown-unresponsive", "drop"):
    if mode == "shutdown-unresponsive":
        wait_without_stdin()
    else:
        assert sys.stdin.read() == ""
        trace("eof")

elif mode == "invalid-tool":
    pending = request("thread/read")
    send(id="invalid", method="item/tool/call", params={"threadId": "thread"})
    rejection = receive()
    assert rejection["id"] == "invalid" and rejection["error"]["code"] == -32602
    send(id="call", method="item/tool/call", params={
        "threadId": "thread", "turnId": "turn", "callId": "call", "tool": "progress", "arguments": {},
    })
    assert receive() == {"id": "call", "result": {"success": False, "errorMessage": "Tool failed"}}
    result(pending, thread=thread("thread"))

elif mode == "thread-start-exit":
    request("thread/start")
    sys.exit(7)

elif mode == "typed-faults":
    rejected(request("thread/start"))
    start = request("thread/start")
    result(start, thread=thread("thread"), model="fixture", modelProvider="sandboxd", cwd="/workspace")
    for _ in range(3):
        call = request("turn/steer")
        assert call["params"]["threadId"] == "thread"
        expected = call["params"]["expectedTurnId"]
        if expected != "uncertain":
            rejected(call, expected)
    interrupt = request("turn/interrupt")
    assert interrupt["params"]["turnId"] == "completed"
    rejected(interrupt, "already completed")
    request("turn/interrupt")

elif mode == "abandoned-receiver":
    assert request("thread/read")["params"]["threadId"] == "in-flight"
    event("thread/closed", threadId="ready")
    # Stay silent even if the client attempts another RPC before closing stdin.
    for line in sys.stdin:
        message = json.loads(line)
        assert message["method"] == "thread/read" and message["params"]["threadId"] == "subsequent"

elif mode == "exit":
    request("thread/read")
    request("thread/read")
    sys.exit(7)

elif mode == "runner":
    ready = set()
    serial = 0

    def turn_event(method, thread_id, turn_id, status="completed", items=()):
        event(method, threadId=thread_id, turn=completed(turn_id, status, items))

    def answer(text, phase="final_answer"):
        return {"type": "agentMessage", "id": "answer", "text": text, "phase": phase}

    def saved_attempt(status="completed", attempt="attempt-1"):
        return completed("saved-turn", status, [
            {"type": "userMessage", "id": "input", "content": [
                {"type": "text", "text": f"Looma attempt {attempt}\n\nBuild"}]},
            answer("from history"),
        ])

    def tool(thread_id, turn_id, call_id):
        send(id=call_id, method="item/tool/call", params={
            "threadId": thread_id, "turnId": turn_id, "callId": call_id,
            "tool": "report_progress", "arguments": {"message": call_id},
        })

    def reply_thread(call, thread_id, turns=(), active=False):
        value = thread(thread_id, turns)
        if active:
            value["status"] = {"type": "active", "activeFlags": []}
        result(call, thread=value, model="fixture", modelProvider="sandboxd", cwd="/workspace")

    history_path = fixture_dir / f"{sandbox}-history.json"
    while line := sys.stdin.readline():
        call = json.loads(line)
        method, params = call["method"], call["params"]
        trace(method, sandbox=sandbox, params=params)
        if method == "thread/start":
            role = {"workspace-write": "developer", "read-only": "reviewer"}[params["sandbox"]]
            assert params["cwd"] == str(fixture_dir / "workspace")
            assert params["approvalPolicy"] == "never"
            assert role not in ready
            ready.add(role)
            reply_thread(call, role)
        elif method == "thread/resume":
            thread_id = params["threadId"]
            if thread_id == "missing":
                rejected(call, f"no rollout found for thread id {thread_id}", -32600)
                continue
            if thread_id == "resume-retry":
                sentinel = fixture_dir / "resume-retry"
                if not sentinel.exists():
                    sentinel.touch()
                    rejected(call)
                    continue
            assert params["excludeTurns"] is True
            ready.add(thread_id)
            reply_thread(call, thread_id)
        elif method == "thread/read":
            thread_id = params["threadId"]
            assert params["includeTurns"] is True
            if thread_id == "history-retry":
                sentinel = fixture_dir / "history-retry"
                if not sentinel.exists():
                    sentinel.touch()
                    rejected(call)
                    continue
            if thread_id.startswith("history-"):
                status = thread_id.removeprefix("history-")
                active = status == "active"
                if status == "empty":
                    turns = []
                elif status == "unrelated":
                    turns = [saved_attempt(attempt="attempt-10")]
                elif status in ("active", "inactive"):
                    turns = [saved_attempt("inProgress")]
                elif status == "retry":
                    turns = [saved_attempt()]
                else:
                    turns = [saved_attempt(status)]
                reply_thread(call, thread_id, turns, active)
                if active:
                    turn_event("turn/completed", thread_id, "saved-turn", items=[answer("observed active")])
            else:
                turns = json.loads(history_path.read_text()) if history_path.exists() else []
                reply_thread(call, thread_id, turns)
        elif method == "turn/start":
            thread_id = params["threadId"]
            assert thread_id in ready, params
            marker, prompt = params["input"][0]["text"].split("\n\n", 1)
            assert marker.startswith("Looma attempt ")
            assert params["outputSchema"]["type"] == "object"
            serial += 1
            turn_id = f"turn-{serial}"
            ids = {"threadId": thread_id, "turnId": turn_id}
            if prompt == "reject":
                rejected(call)
                continue
            if prompt == "lost":
                history_path.write_text(json.dumps([saved_attempt(attempt=marker.removeprefix("Looma attempt "))]))
                turn_event("turn/started", thread_id, turn_id, "inProgress")
                sys.exit(0)
            if prompt != "early-without-start":
                turn_event("turn/started", thread_id, turn_id, "inProgress")
            if prompt in ("early", "early-without-start"):
                turn_event("turn/completed", thread_id, turn_id, items=[answer("early answer")])
                if prompt == "early-without-start":
                    tool("other", turn_id, "early-barrier")
                    wire = sys.stdin.readline()
                    if not wire:
                        sys.exit(0)
                    assert json.loads(wire)["result"]["success"] is False
                result(call, turn=completed(turn_id, "inProgress"))
                continue
            result(call, turn=completed(turn_id, "inProgress"))
            if prompt in ("hold", "tool-closed"):
                tool(thread_id, turn_id, "held-tool")
                wire = sys.stdin.readline()
                if not wire:
                    trace("unanswered-tool", sandbox=sandbox)
                    sys.exit(0)
                reply = json.loads(wire)
                if reply.get("method") == "turn/interrupt":
                    assert reply["params"] == ids, reply
                    trace("turn/interrupt", sandbox=sandbox, params=reply["params"])
                    rejected(reply, "fixture cannot interrupt the held tool")
                    assert sys.stdin.read() == ""
                    trace("unanswered-tool", sandbox=sandbox)
                    sys.exit(0)
                assert reply["id"] == "held-tool" and reply["result"]["success"]
            if prompt == "silent":
                assert sys.stdin.read() == ""
                sys.exit(0)
            if prompt in ("activity", "deadline"):
                until = time.monotonic() + 1.25
                while time.monotonic() < until or prompt == "deadline":
                    if select.select([sys.stdin], [], [], 0.04)[0]:
                        assert sys.stdin.readline() == ""
                        sys.exit(0)
                    event("item/agentMessage/delta", **ids, itemId="answer", delta=".")
            if prompt.startswith("steer-"):
                steer = request("turn/steer")
                trace("turn/steer", sandbox=sandbox, params=steer["params"])
                assert steer["params"] == {"threadId": thread_id, "expectedTurnId": turn_id,
                    "input": [{"type": "text", "text": "Human feedback"}]}
                if prompt == "steer-reject":
                    rejected(steer)
                elif prompt != "steer-timeout":
                    result(steer, turnId="other-turn" if prompt == "steer-mismatch" else turn_id)
            if prompt == "traffic":
                for foreign_thread, foreign_turn in [("other", turn_id), (thread_id, "foreign")]:
                    tool(foreign_thread, foreign_turn, "foreign-tool")
                    reply = receive()
                    assert reply["id"] == "foreign-tool" and reply["result"]["success"] is False
                    turn_event("turn/completed", foreign_thread, foreign_turn, items=[answer("foreign answer")])
                for patch_status in ("failed", "inProgress", "completed", "completed"):
                    event("item/completed", **ids, completedAtMs=123,
                        item={"type": "fileChange", "id": "patch", "status": patch_status})
                for phase in ("commentary", "partial_answer", "final_answer"):
                    event("item/completed", **ids, completedAtMs=123, item=answer(phase, phase))
                turn_event("turn/completed", thread_id, turn_id)
                turn_event("turn/completed", thread_id, turn_id, items=[answer("delayed")])
                continue
            if prompt == "failed-edits":
                for patch_status in ("failed", "inProgress"):
                    event("item/completed", **ids, completedAtMs=123,
                        item={"type": "fileChange", "id": "patch", "status": patch_status})
            if prompt in ("history-answer", "no-answer"):
                if prompt == "no-answer":
                    for phase in ("commentary", "partial_answer"):
                        event("item/completed", **ids, completedAtMs=123, item=answer("not a final answer", phase))
                saved = completed(turn_id, items=[answer("read back")] if prompt == "history-answer" else [])
                history_path.write_text(json.dumps([saved]))
                turn_event("turn/completed", thread_id, turn_id)
                continue
            if prompt == "quota":
                for label, used in [("short", 12), ("long", 34), ("short", 78)]:
                    event("account/rateLimits/updated", rateLimits={"limitId":label,"primary":{"usedPercent":used}})
            status = prompt if prompt in ("failed","interrupted") else "completed"
            turn_event("turn/completed", thread_id, turn_id, status, [answer(f"{thread_id}: {prompt}")])
        else:
            raise AssertionError(call)
    trace("eof", sandbox=sandbox)

else:
    raise AssertionError(f"unrecognized scenario {sys.argv[1]}")
