"""Every error of the robot SDK is a RobotError: one `except RobotError` covers
the outcomes of a capture and a call on a closed robot."""

from __future__ import annotations

import pytest

import reactor_robot
from reactor_robot import (
    CaptureFailedError,
    CaptureOtherEpisodeError,
    CaptureSkippedError,
    Robot,
    RobotClosedError,
    RobotError,
    _ffi,
)

from .conftest import FakeRobotLib


@pytest.mark.parametrize(
    "error",
    [
        CaptureSkippedError(1_000, 2_000),
        CaptureFailedError(3, 1_000, "RuntimeError: CUDA out of memory"),
        CaptureOtherEpisodeError(1_000, 2),
    ],
)
def test_except_robot_error_catches_each_capture_error(error: Exception) -> None:
    with pytest.raises(RobotError) as caught:
        raise error
    assert caught.value is error
    assert isinstance(caught.value.status, int)


def test_the_capture_errors_keep_their_fields_and_messages() -> None:
    skipped = CaptureSkippedError(1_000, 2_000)
    assert (skipped.capture_time_us, skipped.answered_capture_time_us) == (1_000, 2_000)
    assert "skipped" in str(skipped)
    failed = CaptureFailedError(3, 1_000, "boom")
    assert (failed.step, failed.reason, failed.status) == (3, "boom", _ffi.ROBOT_CORE_ERROR)
    assert str(failed) == "the policy failed on step 3 (capture 1000 us): boom"
    other = CaptureOtherEpisodeError(1_000, None)
    assert other.episode_id is None


def test_except_robot_error_catches_a_call_on_a_closed_robot(
    lib: FakeRobotLib, robot: Robot
) -> None:
    robot.close()
    for call in (robot.capture, robot.start_episode, lambda: robot.end_episode(1)):
        with pytest.raises(RobotError) as caught:
            call()
        assert type(caught.value) is RobotClosedError
        assert caught.value.status == _ffi.ROBOT_NOT_CONNECTED


def test_a_robot_that_never_connected_raises_robot_closed_error(lib: FakeRobotLib) -> None:
    robot = Robot("robot-echo", local=True)
    with pytest.raises(RobotClosedError, match="closed or not connected"):
        robot.capture()


def test_robot_closed_error_is_still_a_runtime_error(lib: FakeRobotLib, robot: Robot) -> None:
    robot.close()
    with pytest.raises(RuntimeError, match="closed"):
        robot.capture()
    assert issubclass(reactor_robot.RobotClosedError, RuntimeError)
