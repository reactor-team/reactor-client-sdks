"""`reactor_robot.fetch_jwt`: the API key exchange, against a mocked coordinator.

`reactor_robot._auth` is a copy of `reactor_sdk._auth`, so that this package
does not depend on reactor-sdk. These are reactor-sdk's tests of that wire
contract (sdks/python/tests/test_compat.py, `TestFetchJwt`), run against this
copy, so the two cannot drift apart without a test failing here.
"""

from __future__ import annotations

import io
import json
import urllib.error
from typing import Any
from unittest import mock

import pytest

from reactor_robot import DEFAULT_API_URL, AuthError, fetch_jwt

URLOPEN = "reactor_robot._auth.urllib.request.urlopen"


def _response(document: Any) -> Any:
    response = mock.MagicMock()
    response.read.return_value = json.dumps(document).encode()
    response.__enter__ = mock.Mock(return_value=response)
    response.__exit__ = mock.Mock(return_value=False)
    return response


def _body(urlopen: mock.MagicMock) -> Any:
    return json.loads(urlopen.call_args[0][0].data)


def test_posts_to_the_tokens_endpoint_with_the_key_as_a_header() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        assert fetch_jwt("secret", "https://api.reactor.inc/") == "tok"

    request = urlopen.call_args[0][0]
    assert request.full_url == "https://api.reactor.inc/tokens"
    assert request.get_method() == "POST"
    assert request.get_header("Reactor-api-key") == "secret"
    assert request.get_header("Content-type") == "application/json"


def test_api_url_defaults_to_production() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("secret")

    assert urlopen.call_args[0][0].full_url == f"{DEFAULT_API_URL}/tokens"


def test_unscoped_requests_send_a_null_body() -> None:
    """Not `{}`: the coordinator tells the two apart."""
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("secret", "https://api.reactor.inc")

    assert _body(urlopen) is None


def test_scoping_to_models_limits_the_token() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("secret", "https://api.reactor.inc", models=["robot-echo"])

    assert _body(urlopen)["authorization_details"] == [
        {"type": "session", "resources": {"models": {"match": ["robot-echo"]}}}
    ]


def test_binding_sessions_alone_widens_the_model_scope_and_sets_no_budget() -> None:
    """The coordinator requires a model scope on a session detail: a bind alone
    gets all models, and no `max_sessions`, so the token cannot create one."""
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("secret", "https://api.reactor.inc", sessions=["sess-1"])

    assert _body(urlopen)["authorization_details"] == [
        {
            "type": "session",
            "resources": {"models": {"all": True}, "sessions": {"bind": ["sess-1"]}},
        }
    ]


def test_binding_sessions_keeps_a_model_match() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", models=["m"], sessions=["sess-1"], max_sessions=2)

    detail = _body(urlopen)["authorization_details"][0]
    assert detail["resources"] == {
        "models": {"match": ["m"]},
        "sessions": {"bind": ["sess-1"]},
    }
    assert detail["constraints"] == {"max_sessions": 2}


def test_max_sessions_is_a_constraint_on_a_scoped_token() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", models=["m"], max_sessions=3)

    assert _body(urlopen)["authorization_details"][0]["constraints"] == {"max_sessions": 3}


def test_max_session_duration_seconds_is_a_constraint_on_a_scoped_token() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt(
            "s",
            "https://x.invalid",
            models=["m"],
            max_sessions=3,
            max_session_duration_seconds=1800,
        )

    assert _body(urlopen)["authorization_details"][0]["constraints"] == {
        "max_sessions": 3,
        "max_session_duration_seconds": 1800,
    }


def test_a_scoped_token_without_limits_has_no_constraints() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", models=["m"])

    assert "constraints" not in _body(urlopen)["authorization_details"][0]


@pytest.mark.parametrize(
    "limits",
    [
        {"max_sessions": 3},
        {"max_session_duration_seconds": 1800},
        {"max_sessions": 3, "max_session_duration_seconds": 1800},
    ],
)
def test_an_unscoped_token_has_no_constraints(limits: dict[str, int]) -> None:
    """Constraints go only on a scoped token: without `models` or `sessions`
    the limits are ignored, and the body stays `null`."""
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", **limits)

    assert _body(urlopen) is None


def test_expires_after_is_sent_with_or_without_a_scope() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", expires_after=600)
    assert _body(urlopen) == {"expires_after": 600}

    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response({"jwt": "tok"})
        fetch_jwt("s", "https://x.invalid", models=["m"], expires_after=600)
    body = _body(urlopen)
    assert body["expires_after"] == 600
    assert body["authorization_details"][0]["resources"] == {"models": {"match": ["m"]}}


@pytest.mark.parametrize("document", [{"nope": True}, {"jwt": ""}, {"jwt": 7}])
def test_a_response_without_a_token_is_an_error(document: dict[str, Any]) -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = _response(document)
        with pytest.raises(AuthError, match="returned no token"):
            fetch_jwt("secret", "https://x.invalid")


def test_a_response_that_is_not_json_is_an_error() -> None:
    response = _response({})
    response.read.return_value = b"<html>bad gateway</html>"
    with mock.patch(URLOPEN) as urlopen:
        urlopen.return_value = response
        with pytest.raises(AuthError, match="did not return JSON"):
            fetch_jwt("secret", "https://x.invalid")


def test_a_refused_exchange_names_the_status_and_the_body() -> None:
    refused = urllib.error.HTTPError(
        "https://x.invalid/tokens",
        403,
        "Forbidden",
        {},  # type: ignore[arg-type]
        io.BytesIO(b"model not allowed for this key\n"),
    )
    with mock.patch(URLOPEN) as urlopen:
        urlopen.side_effect = refused
        with pytest.raises(AuthError) as error:
            fetch_jwt("secret", "https://x.invalid")

    assert "403 Forbidden" in str(error.value)
    assert "model not allowed for this key" in str(error.value)
    assert error.value.__cause__ is refused


def test_an_unreachable_coordinator_is_an_error() -> None:
    with mock.patch(URLOPEN) as urlopen:
        urlopen.side_effect = urllib.error.URLError("no route")
        with pytest.raises(AuthError, match="could not reach"):
            fetch_jwt("secret", "https://x.invalid")
