"""Scripted Codex App Server peer. All checks use the 0.179.0 wire format."""

import json
import sys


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


init = request("initialize")
assert init["params"]["clientInfo"]["name"] == "looma"
assert init["params"]["capabilities"]["experimentalApi"] is True
send(id=init["id"], result={
    "codexHome": "/home/codex/.codex", "platformFamily": "unix",
    "platformOs": "linux", "userAgent": "codex/0.179.0",
})
assert receive() == {"method": "initialized"}

if sys.argv[1] == "handshake":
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

elif sys.argv[1] == "exit":
    request("thread/read")
    request("thread/read")
    sys.exit(7)

else:
    raise AssertionError(f"unrecognized scenario {sys.argv[1]}")
