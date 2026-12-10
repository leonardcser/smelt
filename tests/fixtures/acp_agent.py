#!/usr/bin/env python3
"""Deterministic Agent Client Protocol agent fixture. No network or credentials.

The first argument names the scenario. Every message smelt sends is logged as
one JSON line to the file named by ACP_FIXTURE_LOG.
"""
import json
import os
import sys
import urllib.request

SCENARIO = sys.argv[1] if len(sys.argv) > 1 else "text"
LOG = os.environ.get("ACP_FIXTURE_LOG")
STATE = {"model": "fast", "mode": "default", "next_id": 1000, "prompts": 0, "mcp": None}
# Messages read while the agent waited for another one.
PENDING = []


def log(value):
    if LOG:
        with open(LOG, "a", encoding="utf-8") as output:
            output.write(json.dumps(value) + "\n")


def send(value):
    value["jsonrpc"] = "2.0"
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def receive():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    message = json.loads(line)
    log(message)
    return message


def read():
    return PENDING.pop(0) if PENDING else receive()


def respond(id, result):
    send({"id": id, "result": result})


def update(session, value):
    send({"method": "session/update", "params": {"sessionId": session, "update": value}})


def ask(method, params):
    """Sends a request to smelt and waits for its answer."""
    STATE["next_id"] += 1
    id = STATE["next_id"]
    send({"id": id, "method": method, "params": params})
    while True:
        message = receive()
        if message.get("id") == id and "method" not in message:
            return message
        PENDING.append(message)


def cancelled():
    """Whether smelt cancelled the prompt, taking its notice."""
    for message in PENDING:
        if message.get("method") == "session/cancel":
            PENDING.remove(message)
            return True
    return False


def options():
    return [
        {"id": "model", "name": "Model", "category": "model", "type": "select",
         "currentValue": STATE["model"],
         "options": [{"value": "fast", "name": "Fast"}, {"value": "smart", "name": "Smart"}]},
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
         "currentValue": STATE["mode"],
         "options": [{"value": "default", "name": "Default"}, {"value": "plan", "name": "Plan"}]},
    ]


def text(session, value):
    update(session, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": value}})


def mcp(method, params, id=1):
    server = STATE["mcp"]
    headers = {header["name"]: header["value"] for header in server["headers"]}
    headers["Content-Type"] = "application/json"
    body = json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).encode()
    request = urllib.request.Request(server["url"], data=body, headers=headers, method="POST")
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.loads(response.read())


def prompt(id, params):
    session = params["sessionId"]
    STATE["prompts"] += 1
    if SCENARIO == "hang" and STATE["prompts"] == 1:
        text(session, "working")
        while not cancelled():
            PENDING.append(receive())
        # A late update that belongs to the cancelled prompt.
        text(session, "LATE")
        respond(id, {"stopReason": "cancelled"})
        return
    if SCENARIO == "mcp":
        listed = mcp("tools/list", {})
        names = [tool["name"] for tool in listed["result"]["tools"]]
        result = mcp("tools/call", {"name": "echo", "arguments": {"text": "hi"}}, 2)
        text(session, "tools " + ",".join(names) + " -> " + result["result"]["content"][0]["text"])
        respond(id, {"stopReason": "end_turn"})
        return
    update(session, {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})
    text(session, "Looking.")
    update(session, {"sessionUpdate": "tool_call", "toolCallId": "read-1", "title": "Read notes.md",
                     "kind": "read", "status": "pending", "locations": [{"path": "/work/notes.md"}],
                     "rawInput": {"path": "/work/notes.md"}})
    update(session, {"sessionUpdate": "tool_call_update", "toolCallId": "read-1", "status": "completed",
                     "content": [{"type": "content", "content": {"type": "text", "text": "notes"}}]})
    decision = ask("session/request_permission", {
        "sessionId": session,
        "toolCall": {"toolCallId": "run-1", "title": "Run ls", "kind": "execute",
                     "status": "pending", "rawInput": {"command": "ls"}},
        "options": [
            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            {"optionId": "always", "name": "Always", "kind": "allow_always"},
            {"optionId": "no", "name": "Reject", "kind": "reject_once"},
        ],
    })
    outcome = decision["result"]["outcome"]
    ran = outcome.get("optionId") == "yes"
    update(session, {"sessionUpdate": "tool_call_update", "toolCallId": "run-1",
                     "status": "completed" if ran else "failed",
                     "content": [{"type": "content", "content": {"type": "text",
                                                                 "text": "a.txt" if ran else "rejected"}}]})
    text(session, f"Done with {STATE['model']}.")
    respond(id, {"stopReason": "end_turn"})


def main():
    while True:
        message = read()
        method = message.get("method")
        id = message.get("id")
        params = message.get("params") or {}
        if method == "initialize":
            respond(id, {
                "protocolVersion": 2,
                "agentCapabilities": {
                    "loadSession": True,
                    "mcpCapabilities": {"http": True},
                    "promptCapabilities": {"image": False},
                },
                "authMethods": [{"id": "google", "name": "Google", "description": "run fixture login"}],
            })
        elif method == "session/new":
            if SCENARIO == "auth":
                send({"id": id, "error": {"code": -32000, "message": "Authentication required"}})
                continue
            STATE["mcp"] = next(iter(params.get("mcpServers") or []), None)
            respond(id, {"sessionId": "session-1", "configOptions": options()})
        elif method == "session/load":
            STATE["mcp"] = next(iter(params.get("mcpServers") or []), None)
            respond(id, {"configOptions": options()})
        elif method == "session/set_config_option":
            STATE[params["configId"]] = params["value"]
            respond(id, {"configOptions": options()})
        elif method == "session/prompt":
            prompt(id, params)
        elif method == "session/cancel":
            pass
        elif id is not None and method is not None:
            send({"id": id, "error": {"code": -32601, "message": "unknown method"}})


main()
