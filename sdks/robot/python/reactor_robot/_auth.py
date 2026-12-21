"""Exchange a Reactor API key for a JWT, and the API's base URLs.

A copy of ``reactor_sdk._auth.fetch_jwt`` and of the two base URLs, so that
``reactor_robot`` does not depend on ``reactor-sdk``. The native library takes
a JWT and nothing else, so a robot that holds a key rather than a token needs
the exchange done for it: a single HTTP POST, made with :mod:`urllib.request`,
as the package has no runtime dependencies. It is synchronous, so callers run
it in a thread.
"""

from __future__ import annotations

import json
import logging
import urllib.error
import urllib.request
from typing import Any

_log = logging.getLogger(__name__)

#: Reactor's production coordinator, as ``reactor_sdk.DEFAULT_API_URL``.
DEFAULT_API_URL = "https://api.reactor.inc"

#: A local runtime's HTTP API, as ``reactor_sdk.LOCAL_API_URL``: what ``local=True``
#: talks to when no other ``api_url`` is given.
LOCAL_API_URL = "http://localhost:8080"

#: Where the coordinator mints tokens.
_TOKENS_PATH = "/tokens"

#: Long enough for a slow coordinator, short enough that a wedged one does not hang a
#: connect indefinitely.
_TIMEOUT_S = 30.0


class AuthError(RuntimeError):
    """Raised when an API key cannot be exchanged for a JWT."""


def fetch_jwt(
    api_key: str,
    api_url: str = DEFAULT_API_URL,
    *,
    models: list[str] | None = None,
    sessions: list[str] | None = None,
    max_sessions: int | None = None,
    max_session_duration_seconds: int | None = None,
    expires_after: int | None = None,
) -> str:
    """Exchange `api_key` for a JWT, and return the token.

    ``api_url`` defaults to Reactor's production coordinator, the same default
    `Robot` and `Operator` use — pass it explicitly only against a different one.

    Pass ``models`` to mint a **session-scoped** token: it can only create and operate
    sessions on those models, so a leak is worth a handful of sessions rather than
    everything the key can reach. Omitting it mints a token with the full set of
    permissions the key's roles allow — fine server-to-server, wrong to hand to a
    client you do not control.

    Pass ``sessions`` to bind the token to sessions that already exist, by id. Each
    must belong to the key's user and account and still be open, or the coordinator
    rejects the mint. Without ``models`` and ``max_sessions``, such a token can act
    only on those sessions and cannot create new ones.

    ``max_sessions`` caps how many sessions a scoped token may ever hold, counting any
    in ``sessions``, and is ignored for unscoped ones. ``max_session_duration_seconds``
    force-terminates every session the token creates after that long (1-86400, i.e. up
    to 24h), independent of the token's own expiry, and is likewise ignored for
    unscoped ones; the server rejects an out-of-range value at mint rather than
    clamping it. ``expires_after`` is a lifetime in seconds, which the server clamps to
    its own ceiling.

    Raises:
        AuthError: if the exchange fails for any reason, including a response that
            does not carry a token.
    """
    url = f"{api_url.rstrip('/')}{_TOKENS_PATH}"

    body: dict[str, Any] = {}
    if models is not None or sessions is not None:
        # The coordinator requires a model scope here. A bind alone gets the all-models
        # scope, which grants nothing extra: with no `max_sessions`, the token cannot
        # create sessions.
        resources: dict[str, Any] = {
            "models": {"match": list(models)} if models is not None else {"all": True}
        }
        if sessions is not None:
            resources["sessions"] = {"bind": list(sessions)}
        detail: dict[str, Any] = {"type": "session", "resources": resources}
        constraints: dict[str, Any] = {}
        if max_sessions is not None:
            constraints["max_sessions"] = max_sessions
        if max_session_duration_seconds is not None:
            constraints["max_session_duration_seconds"] = max_session_duration_seconds
        if constraints:
            detail["constraints"] = constraints
        body["authorization_details"] = [detail]
    if expires_after is not None:
        body["expires_after"] = expires_after

    # An empty body must be sent as `null`, not `{}` — matching what the coordinator
    # expects for an unscoped request.
    payload = json.dumps(body if body else None).encode()

    request = urllib.request.Request(
        url,
        data=payload,
        method="POST",
        headers={
            "Reactor-API-Key": api_key,
            "Content-Type": "application/json",
        },
    )

    try:
        with urllib.request.urlopen(request, timeout=_TIMEOUT_S) as response:
            document = json.loads(response.read())
    except urllib.error.HTTPError as exc:
        # The body usually says which of key, model or permissions was the problem, so
        # it is worth more than the status line alone.
        message = exc.read().decode(errors="replace").strip()
        raise AuthError(
            f"could not exchange the API key for a token: {exc.code} {exc.reason}"
            + (f" — {message}" if message else "")
        ) from exc
    except urllib.error.URLError as exc:
        raise AuthError(f"could not reach {url}: {exc.reason}") from exc
    except json.JSONDecodeError as exc:
        raise AuthError(f"{url} did not return JSON") from exc

    token = document.get("jwt")
    if not isinstance(token, str) or not token:
        raise AuthError(f"{url} returned no token")

    _log.debug(
        "exchanged the API key for a %s token", "scoped" if models or sessions else "unscoped"
    )
    return token
