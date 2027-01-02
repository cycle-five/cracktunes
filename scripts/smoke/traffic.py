"""mitmproxy add-on: notes every request in TRAFFIC, and with REPLAY set answers
them from that recording instead of the internet.

Not mitmproxy's own server replay: that cannot answer for a part of a file it
recorded whole, and where a seek reads from may differ between versions."""
import asyncio
import os
import re

from mitmproxy import http, io

out = open(os.environ["TRAFFIC"], "w", buffering=1)
recorded: dict[tuple, list] = {}
whole: dict[tuple, http.Response] = {}


def key(request):
    return request.method, request.host, request.path


if "REPLAY" in os.environ:
    with open(os.environ["REPLAY"], "rb") as f:
        for flow in io.FlowReader(f).stream():
            if getattr(flow, "response", None) is None:
                continue
            exact = (*key(flow.request), flow.request.headers.get("range"), flow.request.raw_content)
            recorded.setdefault(exact, []).append(flow.response)
            size = re.fullmatch(r"bytes 0-(\d+)/(\d+)", flow.response.headers.get("content-range", ""))
            if flow.response.status_code == 200 or (size and int(size[1]) + 1 == int(size[2])):
                whole.setdefault(key(flow.request), flow.response)


def answer(request):
    wanted = request.headers.get("range")
    same = recorded.get((*key(request), wanted, request.raw_content))
    if same:
        # In the order they came; the last one again after that.
        return (same.pop(0) if len(same) > 1 else same[0]).copy()
    part = re.fullmatch(r"bytes=(\d+)-(\d*)", wanted or "")
    full = whole.get(key(request))
    if not (part and full):
        return None
    body = full.raw_content
    start, end = int(part[1]), int(part[2] or len(body) - 1)
    if start >= len(body):
        return http.Response.make(416, b"", {"content-range": f"bytes */{len(body)}"})
    end = min(end, len(body) - 1)
    reply = full.copy()
    reply.status_code, reply.raw_content = 206, body[start : end + 1]
    reply.headers["content-range"] = f"bytes {start}-{end}/{len(body)}"
    reply.headers["content-length"] = str(end + 1 - start)
    return reply


def line(flow, what):
    out.write(f"{flow.request.method} {flow.request.host} {flow.request.path.split('?')[0]} {what}\n")


async def request(flow):
    if "REPLAY" in os.environ:
        if flow.request.host.endswith(".googlevideo.com"):
            await asyncio.sleep(float(os.environ.get("SMOKE_SLOW", "0")))
        flow.response = answer(flow.request)
        if flow.response is None:
            line(flow, "NOT RECORDED")
            flow.response = http.Response.make(502, b"not recorded")
            flow.metadata["missing"] = True


def response(flow):
    if not flow.metadata.get("missing"):
        line(flow, flow.response.status_code)
