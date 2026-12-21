#!/usr/bin/env python3
"""Drive a Witchgrid CP's POST /mcp with the official MCP Python SDK.

Run only as a subprocess, by the interpreter of a throwaway venv that has
an exact-pinned `mcp` installed (cp_parity.py `McpSdkClient`, gated by
WITCHGRID_MCP_CLIENT_PYTHON). The test process itself never imports the
SDK.

    python -I mcp_sdk_client.py <url>   < plan.json   > transcript.json

The plan is {"bearer": str|null, "calls": [{"tool": str, "args": {..}}]}.
The transcript holds what a client application sees (the negotiated
initialize result, tools/list, each call's result or JSON-RPC error, or the
exception that ended the session) plus what the SDK put on the wire, taken
from httpx event hooks: method, status, content-type and the session and
protocol headers of every HTTP exchange.
"""

import asyncio
from importlib import metadata
import json
import sys

import httpx
from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client
from mcp.shared.exceptions import McpError

LIMIT_S = 90


def leaf_errors(exc):
    """The non-group exceptions inside a (nested) ExceptionGroup."""
    if isinstance(exc, BaseExceptionGroup):
        out = []
        for inner in exc.exceptions:
            out.extend(leaf_errors(inner))
        return out
    return [exc]


def describe(exc):
    if isinstance(exc, httpx.HTTPStatusError):
        return {"type": "HTTPStatusError", "status": exc.response.status_code}
    if isinstance(exc, McpError):
        return {"type": "McpError", "code": exc.error.code, "message": exc.error.message}
    return {"type": type(exc).__name__, "message": str(exc)[:300]}


async def run(url, plan):
    wire = []

    async def on_request(request):
        wire.append({"method": request.method,
                     "accept": request.headers.get("accept"),
                     "mcp-protocol-version": request.headers.get("mcp-protocol-version"),
                     "mcp-session-id": request.headers.get("mcp-session-id"),
                     "authorization": "present" if request.headers.get("authorization") else None})

    async def on_response(response):
        wire[-1].update({"status": response.status_code,
                         "content-type": response.headers.get("content-type"),
                         "response-mcp-session-id": response.headers.get("mcp-session-id")})

    headers = {"Authorization": f"Bearer {plan['bearer']}"} if plan.get("bearer") else {}
    out = {"sdk": "mcp " + metadata.version("mcp"), "wire": wire}
    client = httpx.AsyncClient(headers=headers, follow_redirects=True, timeout=httpx.Timeout(60.0),
                               event_hooks={"request": [on_request], "response": [on_response]})
    try:
        async with client:
            async with streamable_http_client(url, http_client=client) as (read, write, session_id):
                async with ClientSession(read, write) as session:
                    init = await session.initialize()
                    out["initialize"] = init.model_dump(mode="json", by_alias=True, exclude_none=True)
                    listed = await session.list_tools()
                    out["tools"] = [t.model_dump(mode="json", by_alias=True, exclude_none=True)
                                    for t in listed.tools]
                    calls = []
                    for call in plan["calls"]:
                        step = {"tool": call["tool"], "args": call.get("args")}
                        try:
                            result = await session.call_tool(call["tool"], call.get("args"))
                            step["result"] = result.model_dump(mode="json", by_alias=True, exclude_none=True)
                        except McpError as exc:
                            step["error"] = describe(exc)
                        calls.append(step)
                    out["calls"] = calls
                    out["ping"] = (await session.send_ping()).model_dump(mode="json", exclude_none=True)
                    out["session_id"] = session_id()
    except BaseException as exc:  # the transport raises inside its task group
        if isinstance(exc, (KeyboardInterrupt, SystemExit)):
            raise
        out["failure"] = [describe(e) for e in leaf_errors(exc)]
    return out


def main():
    url = sys.argv[1]
    plan = json.load(sys.stdin)
    transcript = asyncio.run(asyncio.wait_for(run(url, plan), LIMIT_S))
    json.dump(transcript, sys.stdout, sort_keys=True)


if __name__ == "__main__":
    main()
