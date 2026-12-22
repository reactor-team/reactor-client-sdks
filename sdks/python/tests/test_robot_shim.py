"""`reactor_sdk.robot`: the re-export of `reactor_robot`, or an ImportError
that says how to install it.

The robot SDK is the `reactor-robot-sdk` package. `mise run test:python`
installs it from this checkout (`--extra robot`, which `[tool.uv.sources]`
points at sdks/robot/python), so the real re-export is tested against the real
package. The missing and broken cases are simulated in `sys.modules`: None
makes `import reactor_robot` raise ImportError.
"""

from __future__ import annotations

import importlib
import sys
import types

import pytest


def _import_shim(monkeypatch: pytest.MonkeyPatch, reactor_robot: object) -> types.ModuleType:
    monkeypatch.delitem(sys.modules, "reactor_sdk.robot", raising=False)
    monkeypatch.setitem(sys.modules, "reactor_robot", reactor_robot)
    try:
        return importlib.import_module("reactor_sdk.robot")
    finally:
        # Never leave the stand-in's re-export behind for another test.
        sys.modules.pop("reactor_sdk.robot", None)


def test_it_re_exports_every_name_of_the_real_reactor_robot() -> None:
    """The documented migration path, against the package itself: every public
    name of `reactor_robot`, and nothing else, is the same object through the
    shim. Native loading is lazy, so no libreactor_robot is needed."""
    try:
        import reactor_robot
    except ModuleNotFoundError as error:
        if error.name != "reactor_robot":
            raise
        pytest.skip("reactor-robot-sdk is not installed (mise run test:python installs it)")

    sys.modules.pop("reactor_sdk.robot", None)
    try:
        shim = importlib.import_module("reactor_sdk.robot")
        assert list(shim.__all__) == list(reactor_robot.__all__)
        for name in reactor_robot.__all__:
            assert getattr(shim, name) is getattr(reactor_robot, name), name
    finally:
        sys.modules.pop("reactor_sdk.robot", None)


def test_it_re_exports_reactor_robot(monkeypatch: pytest.MonkeyPatch) -> None:
    stand_in = types.ModuleType("reactor_robot")

    class Robot: ...

    class Participant: ...

    stand_in.Robot = Robot  # type: ignore[attr-defined]
    stand_in.Participant = Participant  # type: ignore[attr-defined]
    stand_in.__all__ = ["Robot", "Participant"]  # type: ignore[attr-defined]

    shim = _import_shim(monkeypatch, stand_in)

    assert shim.Robot is Robot
    assert shim.Participant is Participant
    assert shim.__all__ == ["Robot", "Participant"]


def test_without_reactor_robot_it_says_how_to_install_it(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with pytest.raises(ImportError, match=r"pip install reactor-sdk\[robot\]") as error:
        _import_shim(monkeypatch, None)

    assert isinstance(error.value.__cause__, ImportError)


def test_an_error_inside_an_installed_reactor_robot_is_not_hidden(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A broken install is reported as it is, not as a missing package."""
    import builtins

    real_import = builtins.__import__

    def failing_import(name: str, *args: object, **kwargs: object) -> object:
        if name == "reactor_robot":
            raise ImportError("cannot import name '_ffi'", name="reactor_robot._ffi")
        return real_import(name, *args, **kwargs)  # type: ignore[arg-type]

    monkeypatch.delitem(sys.modules, "reactor_robot", raising=False)
    monkeypatch.delitem(sys.modules, "reactor_sdk.robot", raising=False)
    monkeypatch.setattr(builtins, "__import__", failing_import)
    try:
        with pytest.raises(ImportError, match="cannot import name '_ffi'") as error:
            importlib.import_module("reactor_sdk.robot")
    finally:
        sys.modules.pop("reactor_sdk.robot", None)

    assert "pip install" not in str(error.value)
