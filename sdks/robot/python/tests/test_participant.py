"""`reactor_robot.Participant`, and the `role` of `Operator` and `Robot`,
against the faked libraries in `conftest.py`.

The library decides what a role may do: it refuses a joined whose `step` does
not fit the handle, and a command the role's joined does not list. These
tests check that the binding passes the role on as the library reads it, and
hands back what the library says.
"""

from __future__ import annotations

import ctypes

import pytest

from reactor_robot import (
    CommandNotAllowedError,
    Operator,
    Participant,
    Robot,
    RobotError,
    _ffi,
)

from .conftest import FakeOperatorLib, FakeRobotLib


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeOperatorLib:
    fake = FakeOperatorLib()
    monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
    return fake


class TestParticipantConnect:
    def test_the_role_is_required(self, lib: FakeOperatorLib) -> None:
        with pytest.raises(TypeError, match="role"):
            Participant.connect("sess_1", local=True)  # type: ignore[call-arg]
        with pytest.raises(TypeError, match="needs a role"):
            Participant.connect("sess_1", local=True, role=None)  # type: ignore[arg-type]
        assert lib.connect_config is None, "nothing was sent to the library"

    def test_an_empty_role_is_refused(self, lib: FakeOperatorLib) -> None:
        with pytest.raises(ValueError, match="empty"):
            Participant.connect("sess_1", local=True, role="")
        assert lib.connect_config is None

    def test_a_role_that_is_not_a_string_is_refused(self, lib: FakeOperatorLib) -> None:
        with pytest.raises(TypeError, match="str"):
            Participant.connect("sess_1", local=True, role=7)  # type: ignore[arg-type]

    def test_sends_the_role_as_the_library_reads_it(self, lib: FakeOperatorLib) -> None:
        viewer = Participant.connect("sess_1", "tok", role="viewer", api_url="http://x")

        assert lib.connect_config == {
            "api_url": "http://x",
            "session_id": "sess_1",
            "jwt": "tok",
            "local": False,
            "role": "viewer",
        }
        assert viewer.role == "viewer"
        assert type(viewer) is Participant
        viewer.close()

    def test_a_role_that_steps_is_refused_with_the_library_message(
        self, lib: FakeOperatorLib
    ) -> None:
        # What the library answers when the model's joined has step true for
        # the role: the operator handle must not step.
        lib.connect_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b'role "robot" steps the policy; an operator must not'

        with pytest.raises(RobotError, match='role "robot" steps') as error:
            Participant.connect("sess_1", local=True, role="robot")

        assert error.value.status == _ffi.ROBOT_CORE_ERROR
        assert lib.connect_config is not None and lib.connect_config["role"] == "robot"
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]


class TestParticipantCommands:
    def test_commands_are_those_joined_lists_for_the_role(self, lib: FakeOperatorLib) -> None:
        lib.joined_commands = ["join", "get_robot_status"]
        viewer = Participant.connect("sess_1", local=True, role="viewer")

        assert viewer.commands == ("get_robot_status",)

        reply = viewer.send_command("get_robot_status")
        assert reply == {"type": "robot_status", "data": {"connections": 2}}
        assert lib.sent == [("get_robot_status", {})]

    def test_a_command_joined_does_not_list_is_not_sent(self, lib: FakeOperatorLib) -> None:
        lib.joined_commands = ["join", "get_robot_status"]
        viewer = Participant.connect("sess_1", local=True, role="viewer")

        with pytest.raises(CommandNotAllowedError, match='role "viewer" may not send "set_task"'):
            viewer.send_command("set_task", {"task": "pick"})
        with pytest.raises(CommandNotAllowedError):
            viewer.send_command("join", {"role": "operator"})

        assert lib.sent == []


class TestParticipantSurface:
    def test_watch_on_frame_and_on_actions_work_as_an_operator_s(
        self, lib: FakeOperatorLib
    ) -> None:
        viewer = Participant.connect("sess_1", local=True, role="viewer")

        assert viewer.watch(["scene"]) == ("scene_view",)
        got: list[int] = []
        viewer.on_actions(lambda a: got.append(a.step))
        lib.deliver(3, {"scene": b"\x01" * 4}, [])
        assert viewer.dispatch(timeout=1) == 1
        assert got == [3]

        frames: list[str] = []
        viewer.on_frame(lambda track, frame: frames.append(track))
        lib.frame("scene", b"\x02" * 4, 5)
        viewer.dispatch()
        assert frames == ["scene"]

    def test_it_has_no_episode_commands_and_hears_no_episodes(self, lib: FakeOperatorLib) -> None:
        viewer = Participant.connect("sess_1", local=True, role="viewer")

        for name in ("on_episode", "start_episode", "end_episode", "episodes"):
            assert not hasattr(viewer, name), name
        assert lib.on_episode is None, "a participant sets no episode callback"

    def test_close_releases_it(self, lib: FakeOperatorLib) -> None:
        viewer = Participant.connect("sess_1", local=True, role="viewer")
        viewer.close()
        viewer.close()

        assert lib.destroyed == [7]
        with pytest.raises(RuntimeError, match="closed"):
            viewer.watch(["scene"])


class TestOperatorRole:
    def test_an_operator_joins_as_operator_by_default(self, lib: FakeOperatorLib) -> None:
        op = Operator.connect("sess_1", local=True)

        assert lib.connect_config is not None
        assert "role" not in lib.connect_config, "the library's default, operator"
        assert op.role == "operator"
        assert isinstance(op, Participant)

    def test_an_operator_may_join_as_another_role(self, lib: FakeOperatorLib) -> None:
        op = Operator.connect("sess_1", local=True, role="teleop")

        assert lib.connect_config is not None and lib.connect_config["role"] == "teleop"
        assert op.role == "teleop"
        # Still an operator: the episode commands are there.
        assert lib.on_episode is not None
        op.start_episode(task="pick")
        assert lib.episode_commands == [("start_episode", {"task": "pick"})]

    def test_an_empty_role_is_refused(self, lib: FakeOperatorLib) -> None:
        with pytest.raises(ValueError, match="empty"):
            Operator.connect("sess_1", local=True, role="")
        assert lib.connect_config is None


class TestRobotRole:
    @pytest.fixture
    def robot_lib(self, monkeypatch: pytest.MonkeyPatch) -> FakeRobotLib:
        fake = FakeRobotLib()
        monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
        return fake

    def test_a_robot_joins_as_robot_by_default(self, robot_lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True).connect().result(5)

        assert robot_lib.connect_config is not None
        assert "role" not in robot_lib.connect_config, "the library's default, robot"
        robot.close()

    def test_a_robot_may_join_as_another_role(self, robot_lib: FakeRobotLib) -> None:
        robot = Robot("robot-echo", local=True, role="left_arm").connect().result(5)

        assert robot_lib.connect_config is not None
        assert robot_lib.connect_config["role"] == "left_arm"
        robot.close()

    def test_a_role_that_does_not_step_fails_the_connect(self, robot_lib: FakeRobotLib) -> None:
        robot_lib.connect_status = _ffi.ROBOT_CORE_ERROR
        robot_lib.error_message = b'role "operator" does not step the policy'

        with pytest.raises(RobotError, match="does not step"):
            Robot("robot-echo", local=True, role="operator").connect().result(5)

    @pytest.mark.parametrize(("role", "error"), [("", ValueError), (3, TypeError)])
    def test_a_bad_role_is_refused_at_once(self, role: object, error: type[Exception]) -> None:
        with pytest.raises(error, match="role"):
            Robot("robot-echo", local=True, role=role)  # type: ignore[arg-type]
