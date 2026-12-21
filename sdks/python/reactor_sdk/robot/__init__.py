"""The Robot SDK, under its old name: a re-export of `reactor_robot`.

The Robot SDK is its own package, ``reactor-robot-sdk`` (import
``reactor_robot``), with its own library and its own version. This module
only re-exports it, so ``from reactor_sdk.robot import Robot`` keeps working
when it is installed, as the ``robot`` extra does::

    pip install reactor-sdk[robot]

Without it, importing this module raises ImportError naming that command.
New code imports ``reactor_robot`` directly.
"""

try:
    import reactor_robot as _reactor_robot
except ImportError as exc:
    # Only a missing package gets the hint; an error inside an installed
    # reactor_robot is re-raised as it is.
    if exc.name != "reactor_robot":
        raise
    raise ImportError(
        "reactor_sdk.robot is the reactor-robot-sdk package, which is not installed: "
        "pip install reactor-sdk[robot]"
    ) from exc

from reactor_robot import *  # noqa: E402, F401, F403

__all__ = list(_reactor_robot.__all__)
