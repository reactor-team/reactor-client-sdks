"""A stand-in for the Reactor platform, for the SDK integration suites.

Serves the slice of the coordinator API the SDKs call (``POST /tokens``,
``POST /sessions``, ``GET``/``DELETE /sessions/{id}``) and places each session
on one of a pool of local ``reactor-runtime`` processes it starts itself, all
serving the test model in ``integration-tests/echo``. Every other request under
``/sessions/{id}/`` (signaling, ICE servers, uploads) and the clip routes are
forwarded to the runtime holding that session.

The SDKs connect in their normal, non-local mode: the same create, poll and
delete calls they make against production, with a dummy API key. A CI run
therefore shares nothing with any other run, and a session never waits on
capacity outside this process. When every runtime is busy, a create waits for
one to free up instead of failing.

A runtime serves its transport under one fixed id and never another, so the
platform hands each session a fresh UUID of its own and rewrites it on the way
through. The UUID also goes to the runtime as the session's ``session_id``,
which is the id its recording is stored under, so clip URLs need no rewrite.

Run it with ``python local_platform.py`` (see README.md for the environment).
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import os
import signal
import sys
import tempfile
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path

import httpx
import uvicorn
from starlette.applications import Starlette
from starlette.middleware import Middleware
from starlette.middleware.cors import CORSMiddleware
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route

log = logging.getLogger("platform")

# The id every runtime serves its live session's transport under.
RUNTIME_SESSION_ID = "00000000-0000-0000-0000-000000000000"

MODEL_DIR = Path(
    os.environ.get("PLATFORM_MODEL_DIR", Path(__file__).resolve().parent.parent / "echo")
)
PORT = int(os.environ.get("PLATFORM_PORT", "18080"))
RUNTIMES = int(os.environ.get("PLATFORM_RUNTIMES", "4"))
FIRST_RUNTIME_PORT = int(os.environ.get("PLATFORM_FIRST_RUNTIME_PORT", "18100"))
# How long a create waits for a free runtime before answering 503.
PLACEMENT_TIMEOUT = float(os.environ.get("PLATFORM_PLACEMENT_TIMEOUT_SECONDS", "300"))
LOG_DIR = Path(os.environ.get("PLATFORM_LOG_DIR", tempfile.gettempdir()))

# The runtime's session states, as its descriptor names them, in the
# coordinator's vocabulary. A session the runtime no longer holds is CLOSED.
_STATES = {
    "waiting": "WAITING",
    "streaming": "ACTIVE",
    "orphaned": "ACTIVE",
    "closing": "CLOSED",
    "ready": "CLOSED",
    "terminated": "CLOSED",
}

# Hop-by-hop and length headers the proxy recomputes.
_DROP_HEADERS = {"host", "content-length", "connection", "transfer-encoding", "content-encoding"}


@dataclass
class Runtime:
    port: int
    process: asyncio.subprocess.Process | None = None
    # The platform's id for the session this runtime holds, if any.
    session_id: str | None = None
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"


class Platform:
    def __init__(self) -> None:
        self.runtimes = [Runtime(FIRST_RUNTIME_PORT + i) for i in range(RUNTIMES)]
        self.sessions: dict[str, Runtime] = {}
        self.freed = asyncio.Condition()
        self.http = httpx.AsyncClient(timeout=httpx.Timeout(60.0))

    # -- runtimes -------------------------------------------------------------

    async def start(self) -> None:
        await asyncio.gather(*(self._spawn(rt) for rt in self.runtimes))
        log.info("platform ready on :%d with %d runtimes", PORT, len(self.runtimes))

    async def _spawn(self, rt: Runtime) -> None:
        env = {
            **os.environ,
            "PORT": str(rt.port),
            "HOST": "127.0.0.1",
            # Host candidates only: the client is on this machine.
            "STUN_SERVERS": "none",
            "REACTOR_RECORDINGS_DIR": tempfile.mkdtemp(prefix=f"recordings-{rt.port}-"),
        }
        # The child keeps its own copy of the descriptor; the parent's can close.
        with (LOG_DIR / f"runtime-{rt.port}.log").open("ab") as logfile:
            rt.process = await asyncio.create_subprocess_exec(
                sys.executable,
                "-m",
                "reactor_runtime.serve",
                cwd=MODEL_DIR,
                env=env,
                stdout=logfile,
                stderr=asyncio.subprocess.STDOUT,
            )
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            if rt.process.returncode is not None:
                raise RuntimeError(f"runtime on :{rt.port} exited; see runtime-{rt.port}.log")
            if await self._runtime_state(rt) == "available":
                return
            await asyncio.sleep(0.5)
        raise RuntimeError(f"runtime on :{rt.port} did not become available")

    async def stop(self) -> None:
        for rt in self.runtimes:
            if rt.process and rt.process.returncode is None:
                rt.process.terminate()
        for rt in self.runtimes:
            if rt.process:
                with contextlib.suppress(Exception):
                    await asyncio.wait_for(rt.process.wait(), 15)
        await self.http.aclose()

    async def _runtime_state(self, rt: Runtime) -> str | None:
        """The runtime's health state: available, serving, ... or None if down."""
        try:
            r = await self.http.get(f"{rt.url}/health", timeout=2.0)
            return r.json().get("state")
        except (httpx.HTTPError, ValueError):
            return None

    async def _descriptor(self, rt: Runtime) -> dict | None:
        try:
            r = await self.http.get(f"{rt.url}/session", timeout=5.0)
            r.raise_for_status()
            return r.json()
        except httpx.HTTPError:
            return None

    async def _acquire(self) -> Runtime | None:
        """A runtime with no session, waiting up to PLACEMENT_TIMEOUT for one."""
        deadline = time.monotonic() + PLACEMENT_TIMEOUT
        while time.monotonic() < deadline:
            for rt in self.runtimes:
                if rt.lock.locked():
                    continue
                await rt.lock.acquire()
                if await self._runtime_state(rt) == "available":
                    return rt  # held locked until the session starts
                rt.lock.release()
            async with self.freed:
                with contextlib.suppress(TimeoutError):
                    await asyncio.wait_for(self.freed.wait(), 0.5)
        return None

    async def _notify_freed(self) -> None:
        async with self.freed:
            self.freed.notify_all()

    # -- coordinator API ------------------------------------------------------

    async def tokens(self, request: Request) -> Response:
        return JSONResponse({"jwt": "local-integration-tests"})

    async def create_session(self, request: Request) -> Response:
        body = await request.json()
        rt = await self._acquire()
        if rt is None:
            return JSONResponse({"detail": "no available capacity"}, status_code=503)
        try:
            session_id = str(uuid.uuid4())
            start: dict = {"session_id": session_id}
            if body.get("extra_args"):
                start["extra_args"] = body["extra_args"]
            generation = (body.get("extra_configs") or {}).get("generation")
            if generation:
                start["generation"] = generation
            r = await self.http.post(f"{rt.url}/start_session", json=start)
            if r.status_code >= 400:
                return Response(r.content, r.status_code, media_type="application/json")
            rt.session_id = session_id
            self.sessions[session_id] = rt
            return JSONResponse(self._rewrite(r.json(), session_id, body.get("model")))
        finally:
            rt.lock.release()

    async def get_session(self, request: Request) -> Response:
        session_id = request.path_params["session_id"]
        rt = self.sessions.get(session_id)
        if rt is None:
            return JSONResponse({"detail": "session not found"}, status_code=404)
        descriptor = None
        if rt.session_id == session_id:
            descriptor = await self._descriptor(rt)
        if descriptor is None or _STATES.get(descriptor.get("state", "")) == "CLOSED":
            # The runtime moved on: the session it held is over.
            if rt.session_id == session_id:
                rt.session_id = None
                await self._notify_freed()
            return JSONResponse({"session_id": session_id, "state": "CLOSED"})
        return JSONResponse(self._rewrite(descriptor, session_id, None))

    async def delete_session(self, request: Request) -> Response:
        session_id = request.path_params["session_id"]
        rt = self.sessions.get(session_id)
        if rt is None:
            return JSONResponse({"detail": "session not found"}, status_code=404)
        if rt.session_id == session_id:
            await self.http.post(f"{rt.url}/stop_session")
            rt.session_id = None
            asyncio.get_running_loop().create_task(self._wait_freed(rt))
        return Response(status_code=204)

    async def _wait_freed(self, rt: Runtime) -> None:
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline and await self._runtime_state(rt) != "available":
            await asyncio.sleep(0.2)
        await self._notify_freed()

    def _rewrite(self, descriptor: dict, session_id: str, model: dict | None) -> dict:
        descriptor = dict(descriptor)
        descriptor["session_id"] = session_id
        descriptor["state"] = _STATES.get(descriptor.get("state", ""), "WAITING")
        if model and not (descriptor.get("model") or {}).get("name"):
            descriptor["model"] = model
        return descriptor

    # -- forwarding -----------------------------------------------------------

    async def session_proxy(self, request: Request) -> Response:
        session_id = request.path_params["session_id"]
        rt = self.sessions.get(session_id)
        if rt is None or rt.session_id != session_id:
            return JSONResponse({"detail": "Unknown session"}, status_code=404)
        path = f"/sessions/{RUNTIME_SESSION_ID}/{request.path_params['rest']}"
        return await self._forward(request, rt, path)

    async def clips(self, request: Request) -> Response:
        rt = self.sessions.get(request.query_params.get("session_id", ""))
        if rt is None:
            return JSONResponse({"detail": "Recording unknown or aged out"}, status_code=410)
        return await self._forward(request, rt, "/clips")

    async def clip_chunk(self, request: Request) -> Response:
        rt = self.sessions.get(request.path_params["session_id"])
        if rt is None:
            return JSONResponse({"detail": "Recording unknown or aged out"}, status_code=410)
        return await self._forward(request, rt, request.url.path)

    async def _forward(self, request: Request, rt: Runtime, path: str) -> Response:
        headers = {k: v for k, v in request.headers.items() if k.lower() not in _DROP_HEADERS}
        upstream = await self.http.request(
            request.method,
            f"{rt.url}{path}",
            params=request.query_params,
            headers=headers,
            content=await request.body(),
        )
        out_headers = {k: v for k, v in upstream.headers.items() if k.lower() not in _DROP_HEADERS}
        return Response(upstream.content, upstream.status_code, headers=out_headers)


def build_app(platform: Platform) -> Starlette:
    methods = ["GET", "POST", "PUT", "DELETE", "PATCH"]
    return Starlette(
        routes=[
            Route("/tokens", platform.tokens, methods=["POST"]),
            Route("/sessions", platform.create_session, methods=["POST"]),
            Route("/sessions/{session_id}", platform.get_session, methods=["GET"]),
            Route("/sessions/{session_id}", platform.delete_session, methods=["DELETE"]),
            Route("/sessions/{session_id}/{rest:path}", platform.session_proxy, methods=methods),
            Route("/clips", platform.clips, methods=["GET"]),
            Route("/clips/chunks/{session_id}/{name}", platform.clip_chunk, methods=["GET"]),
        ],
        # The JS suite calls in from a browser page on another origin.
        middleware=[
            Middleware(
                CORSMiddleware,
                allow_origins=["*"],
                allow_methods=["*"],
                allow_headers=["*"],
                expose_headers=["*"],
            )
        ],
    )


async def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s platform %(message)s")
    logging.getLogger("httpx").setLevel(logging.WARNING)
    platform = Platform()
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    try:
        await platform.start()
        server = uvicorn.Server(
            uvicorn.Config(build_app(platform), host="0.0.0.0", port=PORT, log_level="warning")
        )
        serve = asyncio.create_task(server.serve())
        await stop.wait()
        server.should_exit = True
        await serve
    finally:
        await platform.stop()


if __name__ == "__main__":
    asyncio.run(main())
