"""`reactor_sdk.robot.Operator` against a faked `libreactor_robot`.

The fake implements the operator's C ABI over plain Python data, resolving
names to watch as the library does: a camera's name to its view, any other
name to that output. It hands joined actions to the operator's callback as the
library's thread does, building the native struct the library would.

The tests at the end run against the real library and skip without a build.
"""

from __future__ import annotations

import asyncio
import collections
import ctypes
import gc
import json
import threading
from pathlib import Path
from typing import Any

import pytest

import reactor_sdk.robot
from reactor_sdk import _ffi
from reactor_sdk.robot import (
    CommandNotAllowedError,
    Episode,
    EpisodeEnded,
    InvalidArgumentError,
    NotConnectedError,
    Operator,
    OperatorActions,
    OperatorEpisode,
    RobotError,
    UnknownTrackError,
    ViewFrame,
)


def _value(arg: Any) -> Any:
    """What a ctypes scalar argument holds, as the library would read it."""
    return arg.value if hasattr(arg, "value") else arg


class FakeOperatorLib:
    """The operator half of the C ABI, plus `reactor_robot_free_string`."""

    CAMERAS = ("scene", "wrist")
    OUTPUTS = ("main_video", "scene_view", "wrist_view")

    def __init__(self) -> None:
        self.connect_config: dict[str, Any] | None = None
        self.connect_status = _ffi.ROBOT_OK
        self.watch_status = _ffi.ROBOT_OK
        self.error_message = b""
        self.resumed: list[str] = []
        self.destroyed: list[int] = []
        self.freed_strings: list[int] = []
        self._strings: list[Any] = []
        self.on_actions: Any = None
        self.on_episode: Any = None
        self.on_frame: Any = None
        self.on_frame_calls = 0
        self.destroy_status = 0
        self.episode_status = _ffi.ROBOT_OK
        self.episode_commands: list[tuple[str, Any]] = []
        self.started = 0
        self.running = False
        # What the model's joined lists for the operator, and what it answers.
        self.joined_commands = ["join", "get_robot_status", "set_task"]
        self.sent: list[tuple[str, Any]] = []
        self.replies: dict[str, dict[str, Any]] = {
            "get_robot_status": {"type": "robot_status", "data": {"connections": 2}}
        }
        self.command_status = _ffi.ROBOT_OK
        # The episode streams, by handle, and their episodes.
        self.streams: dict[int, FakeStream] = {}
        self.episodes: dict[int, FakeEpisode] = {}
        self.stream_maxsize: int | None = None
        self.stream_free_status = 0
        self.freed_streams: list[int] = []
        self.freed_episodes: list[int] = []
        self.freed_actions = 0
        self._kept_actions: dict[int, Any] = {}
        self._next_id = 1000

    def deliver(
        self, step: int, frames: dict[str, bytes], missing: list[str], episode_id: int = 0
    ) -> None:
        """Hand the operator's callback the actions of `step`, joined to
        `frames` (camera to pixels) and naming `missing`, as the library's
        thread does: on another thread, with every pointer borrowed."""
        raw, keep = self._joined(step, frames, missing, episode_id)
        thread = threading.Thread(target=self.on_actions, args=(ctypes.pointer(raw), None))
        thread.start()
        thread.join()
        del keep

    def _joined(
        self, step: int, frames: dict[str, bytes], missing: list[str], episode_id: int
    ) -> tuple[_ffi.ReactorOperatorActions, list[Any]]:
        """The native joined actions of `step`, and what its pointers point
        into."""
        stamp = 1_000_000 + 33_000 * step
        chunk = (ctypes.c_double * 2)(float(step), 0.5)
        names = (ctypes.c_char_p * 2)(b"j0", b"j1")
        keep: list[Any] = [chunk, names]
        native_frames = (_ffi.ReactorViewFrame * max(len(frames), 1))()
        for i, (camera, data) in enumerate(sorted(frames.items())):
            pixels = (ctypes.c_uint8 * len(data)).from_buffer_copy(data)
            keep.append(pixels)
            native_frames[i] = _ffi.ReactorViewFrame(
                camera.encode(), 1, len(data) // 4, pixels, len(data), stamp
            )
        native_missing = (ctypes.c_char_p * max(len(missing), 1))(*[m.encode() for m in missing])
        raw = _ffi.ReactorOperatorActions(
            actions=_ffi.ReactorRobotActions(
                step=step,
                capture_time_us=stamp,
                chunk=chunk,
                rows=1,
                columns=2,
                dt_ms=20.0,
                names=names,
                extra_json=b"{}",
                generate_ms=1.0,
                observation_age_ms=2.0,
                episode_id=episode_id,
            ),
            frames=native_frames if frames else None,
            frame_count=len(frames),
            missing=native_missing if missing else None,
            missing_count=len(missing),
        )
        keep += [native_frames, native_missing]
        return raw, keep

    def frame(self, track: str, data: bytes, stamp: int) -> None:
        """Hand the operator's frame callback a frame of `track`, as the
        library's frame thread does: on another thread, borrowed."""
        pixels = (ctypes.c_uint8 * len(data)).from_buffer_copy(data)
        raw = _ffi.ReactorViewFrame(track.encode(), 1, len(data) // 4, pixels, len(data), stamp)
        thread = threading.Thread(target=self.on_frame, args=(ctypes.pointer(raw), None))
        thread.start()
        thread.join()

    def reactor_operator_on_frame(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_frame = callback
        self.on_frame_calls += 1
        return _ffi.ROBOT_OK

    def boundary(self, boundary: dict[str, Any]) -> None:
        """Hand the operator's episode callback `boundary`, as the library's
        thread does."""
        raw = json.dumps(boundary).encode()
        thread = threading.Thread(target=self.on_episode, args=(raw, None))
        thread.start()
        thread.join()

    def started_json(self, episode_id: int, task: str | None = None) -> dict[str, Any]:
        return {
            "type": "episode_started",
            "episode_id": episode_id,
            "task": task,
            "seed": None,
            "metadata": {},
        }

    def ended_json(self, episode_id: int, result: str = "aborted") -> dict[str, Any]:
        return {
            "type": "episode_ended",
            "episode_id": episode_id,
            "result": result,
            "reason": None if result == "success" else "end_episode",
            "detail": None,
            "steps": 3,
            "duration_ms": 120.5,
        }

    def reactor_operator_on_episode(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_episode = callback
        return _ffi.ROBOT_OK

    def reactor_operator_start_episode(
        self, operator: Any, start_json: bytes, episode_id_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        self.episode_commands.append(("start_episode", json.loads(start_json)))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        self.started += 1
        self.running = True
        episode_id_out._obj.value = self.started
        return _ffi.ROBOT_OK

    def reactor_operator_end_episode(
        self, operator: Any, end_json: bytes, ended_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        data = json.loads(end_json)
        self.episode_commands.append(("end_episode", data))
        if self.episode_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.episode_status)
        if self.running:
            self.running = False
            ended = self.ended_json(self.started, data.get("result", "aborted"))
            ended["detail"] = data.get("detail")
            self._string(ended_out, json.dumps(ended).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_commands(self, operator: Any, commands_out: Any, error_out: Any) -> int:
        assert _value(operator) == 7
        sendable = [c for c in self.joined_commands if c != "join"]
        self._string(commands_out, json.dumps(sendable).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_send_command(
        self, operator: Any, command: bytes, data_json: bytes, reply_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        name = command.decode()
        if self.command_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.command_status)
        if name == "join" or name not in self.joined_commands:
            self.error_message = f'role "operator" may not send "{name}"'.encode()
            return self._fail(error_out, _ffi.ROBOT_COMMAND_NOT_ALLOWED)
        self.sent.append((name, json.loads(data_json)))
        reply = self.replies.get(name)
        if reply is None:
            reply_out._obj.value = None
        else:
            self._string(reply_out, json.dumps(reply).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_on_actions(self, operator: Any, callback: Any, user_data: Any) -> int:
        assert _value(operator) == 7
        self.on_actions = callback
        return _ffi.ROBOT_OK

    def _string(self, out: Any, value: bytes) -> None:
        buf = ctypes.create_string_buffer(value)
        self._strings.append(buf)
        out._obj.value = ctypes.addressof(buf)

    def _fail(self, error_out: Any, status: int) -> int:
        self._string(error_out, self.error_message)
        return status

    def reactor_robot_free_string(self, ptr: Any) -> None:
        self.freed_strings.append(_value(ptr))

    def reactor_operator_connect(
        self, config_json: bytes, operator_out: Any, error_out: Any
    ) -> int:
        self.connect_config = json.loads(config_json)
        if self.connect_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.connect_status)
        operator_out._obj.value = 7
        return _ffi.ROBOT_OK

    def reactor_operator_watch(
        self, operator: Any, names_json: bytes, watched_out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        if self.watch_status != _ffi.ROBOT_OK:
            return self._fail(error_out, self.watch_status)
        wanted = set()
        for name in json.loads(names_json):
            output = f"{name}_view" if name in self.CAMERAS else name
            if output not in self.OUTPUTS:
                self.error_message = f"no camera with a view and no output {name!r}".encode()
                return self._fail(error_out, _ffi.ROBOT_UNKNOWN_TRACK)
            wanted.add(output)
        self.resumed = [o for o in self.OUTPUTS if o in wanted]
        self._string(watched_out, json.dumps(self.resumed).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_destroy(self, operator: Any) -> int:
        self.destroyed.append(_value(operator))
        # As the library does: every episode stream ends.
        for stream in self.streams.values():
            self._close_stream(stream, drop_waiting=False)
        return self.destroy_status

    # -- the episode stream: the library's, so the fake only plays back what
    # a test hands it, already grouped, and calls the ready callback as the
    # library's thread does.

    def reactor_operator_episodes(
        self, operator: Any, maxsize: Any, ready: Any, user_data: Any, out: Any, error_out: Any
    ) -> int:
        assert _value(operator) == 7
        self.stream_maxsize = _value(maxsize)
        self._next_id += 1
        self.streams[self._next_id] = FakeStream(ready)
        out._obj.value = self._next_id
        return _ffi.ROBOT_OK

    def reactor_operator_episodes_next(
        self, episodes: Any, timeout_ms: Any, episode_out: Any, started_out: Any, error_out: Any
    ) -> int:
        assert _value(timeout_ms) == 0, "the binding never blocks the event loop"
        stream = self.streams[_value(episodes)]
        if stream.waiting:
            handle = stream.waiting.popleft()
            episode_out._obj.value = handle
            self._string(started_out, json.dumps(self.episodes[handle].started).encode())
            return _ffi.ROBOT_OK
        if stream.closed:
            episode_out._obj.value = None
            started_out._obj.value = None
            return _ffi.ROBOT_OK
        self.error_message = b"no episode yet"
        return self._fail(error_out, _ffi.ROBOT_PENDING)

    def reactor_operator_episodes_close(self, episodes: Any) -> None:
        self._close_stream(self.streams[_value(episodes)], drop_waiting=True)

    def reactor_operator_episodes_free(self, episodes: Any) -> int:
        self.freed_streams.append(_value(episodes))
        self._close_stream(self.streams[_value(episodes)], drop_waiting=True)
        return self.stream_free_status

    def reactor_operator_episode_next(
        self, episode: Any, timeout_ms: Any, actions_out: Any, error_out: Any
    ) -> int:
        assert _value(timeout_ms) == 0, "the binding never blocks the event loop"
        held = self.episodes[_value(episode)]
        if held.actions:
            step = held.actions.popleft()
            raw, keep = self._joined(step, {"scene": b"\x01" * 4}, [], held.started["episode_id"])
            self._kept_actions[ctypes.addressof(raw)] = (raw, keep)
            actions_out._obj.contents = raw
            return _ffi.ROBOT_OK
        if held.closed:
            return _ffi.ROBOT_OK  # actions_out stays NULL
        self.error_message = b"no actions yet"
        return self._fail(error_out, _ffi.ROBOT_PENDING)

    def reactor_operator_actions_free(self, actions: Any) -> None:
        address = ctypes.addressof(actions.contents)
        assert address in self._kept_actions, "only actions the library handed out are freed"
        del self._kept_actions[address]
        self.freed_actions += 1

    def reactor_operator_episode_ended(self, episode: Any, out: Any, error_out: Any) -> int:
        held = self.episodes[_value(episode)]
        if held.ended is None:
            out._obj.value = None
        else:
            self._string(out, json.dumps(held.ended).encode())
        return _ffi.ROBOT_OK

    def reactor_operator_episode_free(self, episode: Any) -> None:
        self.freed_episodes.append(_value(episode))

    def _close_stream(self, stream: FakeStream, drop_waiting: bool) -> None:
        if drop_waiting:
            stream.waiting.clear()
        for handle in stream.handles:
            self.episodes[handle].closed = True
        stream.closed = True
        self._wake(stream)

    def _wake(self, stream: FakeStream) -> None:
        # The library calls the ready callback on its own thread.
        thread = threading.Thread(target=stream.ready, args=(None,))
        thread.start()
        thread.join()

    def start(self, episode_id: int, task: str | None = None) -> None:
        """Hand every open stream the start of episode `episode_id`."""
        for stream in self.streams.values():
            if stream.closed:
                continue
            self._next_id += 1
            self.episodes[self._next_id] = FakeEpisode(self.started_json(episode_id, task))
            stream.handles.append(self._next_id)
            stream.waiting.append(self._next_id)
            self._wake(stream)

    def give(self, episode_id: int, *steps: int) -> None:
        """Give episode `episode_id` of every stream the actions of `steps`."""
        for stream in self.streams.values():
            for handle in stream.handles:
                held = self.episodes[handle]
                if held.started["episode_id"] == episode_id and not held.closed:
                    held.actions.extend(steps)
                    self._wake(stream)

    def finish(self, episode_id: int, result: str | None = None) -> None:
        """Close episode `episode_id` of every stream: with its end when
        `result` is given, else with none."""
        for stream in self.streams.values():
            for handle in stream.handles:
                held = self.episodes[handle]
                if held.started["episode_id"] == episode_id and not held.closed:
                    held.closed = True
                    if result is not None:
                        held.ended = self.ended_json(episode_id, result)
                    self._wake(stream)


class FakeStream:
    """An episode stream of the fake: its ready callback, and its episodes."""

    def __init__(self, ready: Any) -> None:
        self.ready = ready
        self.handles: list[int] = []
        self.waiting: collections.deque[int] = collections.deque()
        self.closed = False


class FakeEpisode:
    """An episode of a fake stream: its start, its actions, how it ended."""

    def __init__(self, started: dict[str, Any]) -> None:
        self.started = started
        self.actions: collections.deque[int] = collections.deque()
        self.ended: dict[str, Any] | None = None
        self.closed = False


@pytest.fixture
def lib(monkeypatch: pytest.MonkeyPatch) -> FakeOperatorLib:
    fake = FakeOperatorLib()
    monkeypatch.setattr(_ffi, "get_robot_lib", lambda: fake)
    return fake


@pytest.fixture
def operator(lib: FakeOperatorLib) -> Operator:
    return Operator.connect("sess_1", local=True, api_url="http://localhost:8080")


class TestConnect:
    def test_sends_the_configuration_as_the_library_reads_it(self, lib: FakeOperatorLib) -> None:
        Operator.connect("sess_1", "tok", api_url="http://x")

        assert lib.connect_config == {
            "api_url": "http://x",
            "session_id": "sess_1",
            "jwt": "tok",
            "local": False,
        }

    def test_a_frame_window_is_sent_when_given(self, lib: FakeOperatorLib) -> None:
        Operator.connect("sess_1", local=True, frame_window_ms=500)

        assert lib.connect_config is not None
        assert lib.connect_config["frame_window_ms"] == 500

    def test_a_failed_connect_raises_with_the_library_message_and_frees_it(
        self, lib: FakeOperatorLib
    ) -> None:
        lib.connect_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"session sess_9 not found"

        with pytest.raises(RobotError, match="sess_9") as error:
            Operator.connect("sess_9", local=True)

        assert error.value.status == _ffi.ROBOT_CORE_ERROR
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]

    def test_a_library_without_the_operator_functions_is_refused(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setattr(_ffi, "get_robot_lib", lambda: object())

        with pytest.raises(RuntimeError, match="no operator functions"):
            Operator.connect("sess_1", local=True)


class TestWatch:
    def test_nothing_is_watched_after_connect(self, operator: Operator) -> None:
        assert operator.watched == ()

    def test_a_camera_name_watches_its_view(self, lib: FakeOperatorLib, operator: Operator) -> None:
        assert operator.watch(["scene"]) == ("scene_view",)
        assert operator.watched == ("scene_view",)
        assert lib.resumed == ["scene_view"]
        # The library's JSON was released.
        assert lib.freed_strings == [ctypes.addressof(lib._strings[-1])]

    def test_a_new_watch_replaces_the_last(self, lib: FakeOperatorLib, operator: Operator) -> None:
        operator.watch(["scene", "main_video"])

        assert operator.watch(iter(["wrist"])) == ("wrist_view",)
        assert operator.watch([]) == ()
        assert lib.resumed == []

    def test_an_unknown_name_raises_and_keeps_what_was_watched(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.watch(["scene"])

        with pytest.raises(UnknownTrackError, match="elbow") as error:
            operator.watch(["wrist", "elbow"])

        assert error.value.status == _ffi.ROBOT_UNKNOWN_TRACK
        assert isinstance(error.value, LookupError)
        assert operator.watched == ("scene_view",)

    def test_a_session_no_longer_ready_raises(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.watch_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"the operator is not connected"

        with pytest.raises(NotConnectedError):
            operator.watch(["scene"])

    def test_a_name_that_is_not_a_string_is_refused_before_the_library(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        with pytest.raises(TypeError):
            operator.watch(["scene", 3])  # type: ignore[list-item]

        assert lib.resumed == []

    def test_close_destroys_the_operator_once(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.watch(["scene"])

        operator.close()
        operator.close()

        assert lib.destroyed == [7]
        assert operator.watched == ()
        with pytest.raises(RuntimeError, match="closed"):
            operator.watch(["scene"])


class TestActions:
    def test_the_callback_gets_the_actions_joined_to_their_frames_and_the_missing(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[OperatorActions] = []
        operator.on_actions(got.append)

        lib.deliver(3, {"wrist": b"\x02" * 8, "scene": b"\x01" * 8}, ["elbow"])
        assert got == []  # not on the library's thread
        assert operator.dispatch() == 1

        (a,) = got
        assert (a.step, a.capture_time_us) == (3, 1_099_000)
        assert a.chunk == ((3.0, 0.5),)
        assert a.names == ("j0", "j1")
        assert a.frames == {
            "scene": ViewFrame(width=1, height=2, data=b"\x01" * 8, capture_time_us=1_099_000),
            "wrist": ViewFrame(width=1, height=2, data=b"\x02" * 8, capture_time_us=1_099_000),
        }
        assert a.missing == ("elbow",)
        assert isinstance(a, reactor_sdk.robot.Actions)

    def test_nothing_found_and_nothing_missing_are_empty(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[OperatorActions] = []
        operator.on_actions(got.append)

        lib.deliver(0, {}, [])
        operator.dispatch()

        assert got[0].frames == {}
        assert got[0].missing == ()

    def test_the_iterator_yields_every_actions_in_the_order_they_arrived(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> tuple[list[int], list[int]]:
            first = operator.actions()
            second = operator.actions()
            for step in range(5):
                await asyncio.to_thread(lib.deliver, step, {"scene": b"\x00" * 4}, [])
            await asyncio.sleep(0)
            got_first = [(await first.__anext__()).step for _ in range(5)]
            got_second = [(await second.__anext__()).step for _ in range(5)]
            return got_first, got_second

        assert asyncio.run(run()) == ([0, 1, 2, 3, 4], [0, 1, 2, 3, 4])

    def test_a_full_iterator_drops_its_oldest_and_close_ends_it(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> list[int]:
            stream = operator.actions(maxsize=2)
            for step in range(4):
                await asyncio.to_thread(lib.deliver, step, {}, [])
            await asyncio.sleep(0)
            operator.close()
            return [a.step async for a in stream]

        assert asyncio.run(run()) == [2, 3]

    def test_aclose_stops_one_iterator_and_not_the_callback(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> tuple[list[int], list[int]]:
            seen: list[int] = []

            async def callback(a: OperatorActions) -> None:
                await asyncio.sleep(0)
                seen.append(a.step)

            operator.on_actions(callback)
            stream = operator.actions()
            await stream.aclose()
            await asyncio.to_thread(lib.deliver, 0, {}, [])
            await asyncio.to_thread(lib.deliver, 1, {}, [])
            for _ in range(10):
                await asyncio.sleep(0)
            return seen, [a.step async for a in stream]

        assert asyncio.run(run()) == ([0, 1], [])

    def test_actions_needs_a_running_loop_and_a_closed_operator_ends_at_once(
        self, operator: Operator
    ) -> None:
        with pytest.raises(RuntimeError):
            operator.actions()

        async def run() -> list[OperatorActions]:
            operator.close()
            return [a async for a in operator.actions()]

        assert asyncio.run(run()) == []

    def test_two_threads_dispatching_never_overlap_and_keep_the_order(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        inside = threading.Event()
        release = threading.Event()
        seen: list[int] = []
        overlap: list[int] = []
        running = threading.Lock()

        def on_actions(actions: OperatorActions) -> None:
            if not running.acquire(blocking=False):
                overlap.append(actions.step)
                return
            try:
                seen.append(actions.step)
                if actions.step == 0:
                    inside.set()
                    release.wait(5)
            finally:
                running.release()

        operator.on_actions(on_actions)
        lib.deliver(0, {}, [])
        lib.deliver(1, {}, [])
        first = threading.Thread(target=operator.dispatch)
        first.start()
        assert inside.wait(5)
        second = threading.Thread(target=operator.dispatch, kwargs={"timeout": 1.0})
        second.start()
        release.set()
        first.join(5)
        second.join(5)

        assert overlap == []
        assert seen == [0, 1]

    def test_actions_queued_for_dispatch_never_run_after_close(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        seen: list[int] = []
        operator.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, {}, [])

        operator.close()

        assert operator.dispatch() == 0
        assert seen == []

    async def test_actions_queued_on_a_loop_never_run_after_close(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        seen: list[int] = []
        operator.on_actions(lambda a: seen.append(a.step))
        lib.deliver(0, {}, [])  # queued on this loop, not run yet

        operator.close()
        await asyncio.sleep(0.05)

        assert seen == []

    def test_a_close_with_a_delivery_still_running_keeps_the_callback_alive(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.destroy_status = -1

        operator.close()

        assert operator._trampoline in reactor_sdk.robot._robot._WEDGED


class TestCommands:
    def test_commands_are_what_joined_lists_for_the_role(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        assert operator.commands == ("get_robot_status", "set_task")
        assert len(lib.freed_strings) == 1

    def test_a_command_returns_the_models_reply_or_none(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        reply = operator.send_command("get_robot_status")
        assert reply == {"type": "robot_status", "data": {"connections": 2}}
        assert operator.send_command("set_task", {"task": "pick"}) is None
        assert lib.sent == [("get_robot_status", {}), ("set_task", {"task": "pick"})]
        # The one reply the library stored is released; no reply stores none.
        assert len(lib.freed_strings) == 1

    def test_a_command_the_role_may_not_send_is_refused_and_never_sent(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        for command in ("observe", "join"):
            with pytest.raises(CommandNotAllowedError, match="operator") as refused:
                operator.send_command(command)
            assert refused.value.status == _ffi.ROBOT_COMMAND_NOT_ALLOWED
        assert lib.sent == []

    def test_a_lost_session_and_a_refusal_raise_with_the_librarys_message(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.command_status = _ffi.ROBOT_NOT_CONNECTED
        lib.error_message = b"not connected"
        with pytest.raises(NotConnectedError):
            operator.send_command("set_task", {"task": "pick"})
        lib.command_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"not_homed: the arm is not calibrated"
        with pytest.raises(RobotError, match="not_homed"):
            operator.send_command("set_task", {"task": "pick"})

    def test_data_that_is_not_json_is_refused_before_the_library(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        with pytest.raises(TypeError):
            operator.send_command("set_task", {"task": object()})
        assert lib.sent == []

    def test_a_closed_operator_refuses(self, operator: Operator) -> None:
        operator.close()
        with pytest.raises(RuntimeError, match="closed"):
            operator.send_command("set_task", {"task": "pick"})
        with pytest.raises(RuntimeError, match="closed"):
            _ = operator.commands

    def test_a_library_without_the_command_functions_is_refused(
        self, lib: FakeOperatorLib, operator: Operator, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.delattr(FakeOperatorLib, "reactor_operator_send_command")
        with pytest.raises(RuntimeError, match="no operator command functions"):
            operator.send_command("set_task")


class TestFrames:
    def test_frames_reach_the_callback_with_their_camera_and_stamp(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[tuple[str, ViewFrame]] = []
        operator.on_frame(lambda track, frame: got.append((track, frame)))
        lib.frame("scene", b"\x01" * 8, 1_000)
        lib.frame("main_video", b"\x02" * 8, -1)
        assert got == []  # set without a loop: they wait for dispatch()
        assert operator.dispatch() == 2
        assert got == [
            ("scene", ViewFrame(width=1, height=2, data=b"\x01" * 8, capture_time_us=1_000)),
            ("main_video", ViewFrame(width=1, height=2, data=b"\x02" * 8, capture_time_us=None)),
        ]

    def test_a_slow_callback_gets_the_newest_frame_of_each_track(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[tuple[str, int | None]] = []
        operator.on_frame(lambda track, frame: got.append((track, frame.capture_time_us)))
        for stamp in (1, 2, 3):
            lib.frame("scene", b"\x00" * 4, stamp)
        lib.frame("wrist", b"\x00" * 4, 10)
        lib.frame("scene", b"\x00" * 4, 4)
        assert operator.dispatch() == 2
        # Each track's newest, in the order those arrived.
        assert got == [("wrist", 10), ("scene", 4)]

    async def test_on_a_loop_an_async_callback_runs_one_frame_at_a_time(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[int | None] = []
        running = 0

        async def show(track: str, frame: ViewFrame) -> None:
            nonlocal running
            running += 1
            assert running == 1
            await asyncio.sleep(0.01)
            got.append(frame.capture_time_us)
            running -= 1

        operator.on_frame(show)
        for stamp in (1, 2):
            lib.frame("scene", b"\x00" * 4, stamp)
            await asyncio.sleep(0.05)
        assert got == [1, 2]

    async def test_a_callback_set_again_without_a_loop_waits_for_the_call_on_the_loop(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        calls: list[str] = []
        release = asyncio.Event()

        async def on_the_loop(track: str, frame: ViewFrame) -> None:
            calls.append("loop starts")
            await release.wait()
            calls.append("loop ends")

        operator.on_frame(on_the_loop)
        lib.frame("scene", b"\x00" * 4, 1)
        await asyncio.sleep(0.01)
        assert calls == ["loop starts"]

        # Set from a thread, it runs on the thread that calls dispatch().
        def on_dispatch(track: str, frame: ViewFrame) -> None:
            calls.append(f"dispatch {frame.capture_time_us}")

        await asyncio.to_thread(operator.on_frame, on_dispatch)
        lib.frame("scene", b"\x00" * 4, 2)
        # The call on the loop still runs: the frame waits for it.
        assert await asyncio.to_thread(operator.dispatch) == 0
        release.set()
        await asyncio.sleep(0.01)
        assert await asyncio.to_thread(operator.dispatch) == 1
        assert calls == ["loop starts", "loop ends", "dispatch 2"]

    async def test_a_callback_set_again_on_a_loop_waits_for_the_call_dispatch_runs(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        calls: list[str] = []
        entered = threading.Event()
        release = threading.Event()

        def on_dispatch(track: str, frame: ViewFrame) -> None:
            calls.append("dispatch starts")
            entered.set()
            release.wait(5)
            calls.append("dispatch ends")

        await asyncio.to_thread(operator.on_frame, on_dispatch)
        lib.frame("scene", b"\x00" * 4, 1)
        dispatching = asyncio.ensure_future(asyncio.to_thread(operator.dispatch))
        await asyncio.to_thread(entered.wait, 5)

        async def on_the_loop(track: str, frame: ViewFrame) -> None:
            calls.append(f"loop {frame.capture_time_us}")

        operator.on_frame(on_the_loop)
        lib.frame("scene", b"\x00" * 4, 2)
        await asyncio.sleep(0.02)
        assert calls == ["dispatch starts"]
        release.set()
        assert await dispatching == 1
        await asyncio.sleep(0.02)
        assert calls == ["dispatch starts", "dispatch ends", "loop 2"]

    def test_one_trampoline_and_none_stops_delivery_and_drops_what_waits(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        got: list[str] = []
        operator.on_frame(lambda track, frame: got.append(track))
        operator.on_frame(lambda track, frame: got.append(track.upper()))
        assert lib.on_frame_calls == 1
        lib.frame("scene", b"\x00" * 4, 1)
        operator.on_frame(None)
        lib.frame("scene", b"\x00" * 4, 2)
        assert operator.dispatch() == 0
        assert got == []

    def test_close_drops_the_frames_waiting(self, lib: FakeOperatorLib, operator: Operator) -> None:
        got: list[str] = []
        operator.on_frame(lambda track, frame: got.append(track))
        lib.frame("scene", b"\x00" * 4, 1)
        operator.close()
        assert operator.dispatch() == 0
        assert got == []
        with pytest.raises(RuntimeError, match="closed"):
            operator.on_frame(lambda track, frame: None)

    def test_a_library_without_the_frame_callback_is_refused(
        self, lib: FakeOperatorLib, operator: Operator, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.delattr(FakeOperatorLib, "reactor_operator_on_frame")
        with pytest.raises(RuntimeError, match="no operator frame callback"):
            operator.on_frame(lambda track, frame: None)


class TestEpisodes:
    def test_start_and_end_send_only_the_fields_given_and_return_what_the_model_said(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        episode = operator.start_episode(task="pick the cube", seed=7, metadata={"k": 1})
        assert episode == Episode(id=1, task="pick the cube", seed=7, metadata={"k": 1})

        ended = operator.end_episode("success", detail="cube in the bin")
        assert ended == EpisodeEnded(
            id=1,
            result="success",
            reason=None,
            detail="cube in the bin",
            steps=3,
            duration_ms=120.5,
        )
        assert lib.episode_commands == [
            ("start_episode", {"task": "pick the cube", "seed": 7, "metadata": {"k": 1}}),
            ("end_episode", {"result": "success", "detail": "cube in the bin"}),
        ]
        assert len(lib.freed_strings) == 1

        # Nothing runs any more: nothing ends, and nothing declared is sent.
        assert operator.end_episode() is None
        assert lib.episode_commands[-1] == ("end_episode", {})

    def test_an_end_by_id_sends_the_episode_it_names(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.start_episode()
        operator.end_episode("failure", episode_id=1)
        assert lib.episode_commands[-1] == ("end_episode", {"result": "failure", "episode_id": 1})

    def test_a_refusal_is_raised_with_the_models_message(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.episode_status = _ffi.ROBOT_CORE_ERROR
        lib.error_message = b"episode_running: an episode is already running"
        with pytest.raises(RobotError, match="episode_running"):
            operator.start_episode()

    def test_a_closed_operator_refuses(self, operator: Operator) -> None:
        operator.close()
        with pytest.raises(RuntimeError, match="closed"):
            operator.start_episode()
        with pytest.raises(RuntimeError, match="closed"):
            operator.end_episode()

    def test_on_episode_runs_in_order_with_the_actions_callback(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        seen: list[Any] = []
        operator.on_actions(lambda a: seen.append(("actions", a.step, a.episode_id)))
        operator.on_episode(seen.append)

        lib.boundary(lib.started_json(1, task="pick the cube"))
        lib.deliver(0, {}, [], episode_id=1)
        lib.deliver(1, {}, [], episode_id=1)
        lib.boundary(lib.ended_json(1, "failure"))
        assert seen == []  # not on the library's thread
        assert operator.dispatch() == 4

        assert seen == [
            Episode(id=1, task="pick the cube", seed=None, metadata={}),
            ("actions", 0, 1),
            ("actions", 1, 1),
            EpisodeEnded(
                id=1,
                result="failure",
                reason="end_episode",
                detail=None,
                steps=3,
                duration_ms=120.5,
            ),
        ]

    def test_episodes_hands_over_each_episode_with_its_own_actions(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> list[tuple[int, list[int], str | None]]:
            stream = operator.episodes()
            lib.start(2, task="pick the cube")
            lib.give(2, 1, 2)
            lib.finish(2, "success")
            lib.start(3)
            lib.give(3, 3)
            lib.finish(3)  # the next start closed it, with no end
            lib.start(4)
            lib.give(4, 4)
            operator.close()
            got = []
            async for ep in stream:
                assert isinstance(ep, OperatorEpisode)
                steps = [a.step async for a in ep]
                got.append((ep.episode.id, steps, ep.ended.result if ep.ended else None))
            return got

        assert asyncio.run(run()) == [(2, [1, 2], "success"), (3, [3], None), (4, [4], None)]
        assert lib.stream_maxsize == 64
        assert lib.freed_actions == 4
        assert lib._kept_actions == {}

    def test_each_episode_carries_its_start_and_its_actions_their_frames(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> tuple[OperatorEpisode, OperatorActions]:
            stream = operator.episodes(maxsize=5)
            lib.start(1, task="pick the cube")
            lib.give(1, 7)
            ep = await anext(stream)
            return ep, await anext(ep)

        ep, actions = asyncio.run(run())
        assert lib.stream_maxsize == 5
        assert ep.episode == Episode(id=1, task="pick the cube", seed=None, metadata={})
        assert ep.ended is None
        assert (actions.step, actions.episode_id) == (7, 1)
        assert actions.frames["scene"].data == b"\x01" * 4

    def test_a_take_waiting_on_the_loop_wakes_when_the_library_says_so(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> list[tuple[int, list[int], str | None]]:
            stream = operator.episodes()

            async def consume() -> list[tuple[int, list[int], str | None]]:
                got = []
                async for ep in stream:
                    steps = [a.step async for a in ep]
                    got.append((ep.episode.id, steps, ep.ended.result if ep.ended else None))
                return got

            consumer = asyncio.ensure_future(consume())
            # Everything arrives while the consumer waits, from the library's
            # thread; nothing waits on a clock.
            for feed in (
                lambda: lib.start(1),
                lambda: lib.give(1, 0),
                lambda: lib.give(1, 1),
                lambda: lib.finish(1, "failure"),
                operator.close,
            ):
                await asyncio.sleep(0)
                await asyncio.to_thread(feed)
            return await asyncio.wait_for(consumer, timeout=5)

        assert asyncio.run(run()) == [(1, [0, 1], "failure")]

    def test_a_close_ends_every_episode_not_yet_taken_and_keeps_the_end_announced(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> list[tuple[int, list[int], str | None]]:
            stream = operator.episodes()
            # A whole episode, start to end, before anything takes it.
            lib.start(1)
            lib.give(1, 0, 1)
            lib.finish(1, "success")
            # And one still running when the operator closes.
            lib.start(2)
            lib.give(2, 2)
            operator.close()

            async def drain() -> list[tuple[int, list[int], str | None]]:
                got = []
                async for ep in stream:
                    steps = [a.step async for a in ep]
                    got.append((ep.episode.id, steps, ep.ended.result if ep.ended else None))
                return got

            return await asyncio.wait_for(drain(), timeout=5)

        assert asyncio.run(run()) == [(1, [0, 1], "success"), (2, [2], None)]

    def test_episodes_needs_a_running_loop_and_aclose_stops_it(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        with pytest.raises(RuntimeError):
            operator.episodes()
        with pytest.raises(ValueError):

            async def bad() -> None:
                operator.episodes(maxsize=0)

            asyncio.run(bad())
        assert lib.streams == {}, "nothing reached the library"

        async def run() -> list[OperatorEpisode]:
            stream = operator.episodes()
            await stream.aclose()
            lib.start(1)
            return [ep async for ep in stream]

        assert asyncio.run(run()) == []
        assert len(lib.freed_streams) == 1

    def test_an_episode_and_its_stream_are_released_once_dropped(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        async def run() -> None:
            stream = operator.episodes()
            lib.start(1)
            ep = await anext(stream)
            del stream
            gc.collect()
            # The episode keeps its stream, and its wake-ups.
            assert lib.freed_streams == []
            del ep
            gc.collect()

        asyncio.run(run())
        assert len(lib.freed_episodes) == 1
        assert len(lib.freed_streams) == 1

    def test_a_closed_operator_gives_an_ended_stream(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        operator.close()

        async def run() -> list[OperatorEpisode]:
            return [ep async for ep in operator.episodes()]

        assert asyncio.run(run()) == []
        assert lib.streams == {}

    def test_a_library_without_the_episode_stream_is_refused(
        self, operator: Operator, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        monkeypatch.setattr(_ffi, "has_operator_episode_streams", lambda _lib: False)

        async def run() -> None:
            operator.episodes()

        with pytest.raises(RuntimeError, match="no operator episode functions"):
            asyncio.run(run())

    def test_a_stream_freed_while_its_ready_callback_runs_keeps_it_alive(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.stream_free_status = -1

        async def run() -> Any:
            stream = operator.episodes()
            await stream.aclose()
            return stream._trampoline

        trampoline = asyncio.run(run())
        assert trampoline in reactor_sdk.robot._robot._WEDGED

    def test_a_close_with_a_delivery_still_running_keeps_the_episode_callback_alive(
        self, lib: FakeOperatorLib, operator: Operator
    ) -> None:
        lib.destroy_status = -1

        operator.close()

        assert operator._episode_trampoline in reactor_sdk.robot._robot._WEDGED


# ── against the real library ─────────────────────────────────────────────


def _library_available() -> bool:
    try:
        return Path(_ffi._find_robot_lib()).is_file()
    except FileNotFoundError:
        return False


needs_library = pytest.mark.skipif(
    not _library_available(),
    reason="libreactor_robot not built; run `cargo build -p reactor-robot-lib --release`",
)


@needs_library
class TestRealLibrary:
    def test_the_library_exports_every_operator_function(self) -> None:
        assert _ffi.has_operator(_ffi.get_robot_lib())
        assert _ffi.has_operator_episodes(_ffi.get_robot_lib())
        assert _ffi.has_operator_commands(_ffi.get_robot_lib())
        assert _ffi.has_operator_frames(_ffi.get_robot_lib())

    def test_the_episode_stream_refuses_null_handles(self) -> None:
        lib = _ffi.get_robot_lib()
        assert _ffi.has_operator_episode_streams(lib)
        error = ctypes.c_void_p()
        episodes = ctypes.c_void_p()
        status = lib.reactor_operator_episodes(
            None, 1, None, None, ctypes.byref(episodes), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._errors._check(lib, status, error)
        assert episodes.value is None
        episode, started = ctypes.c_void_p(), ctypes.c_void_p()
        status = lib.reactor_operator_episodes_next(
            None, 0, ctypes.byref(episode), ctypes.byref(started), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._errors._check(lib, status, error)
        actions = ctypes.POINTER(_ffi.ReactorOperatorActions)()
        status = lib.reactor_operator_episode_next(
            None, 0, ctypes.byref(actions), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._errors._check(lib, status, error)
        lib.reactor_operator_episodes_close(None)
        assert lib.reactor_operator_episodes_free(None) == 0
        lib.reactor_operator_episode_free(None)
        lib.reactor_operator_actions_free(None)

    def test_an_end_with_an_unknown_result_is_an_invalid_argument(self) -> None:
        lib = _ffi.get_robot_lib()
        error = ctypes.c_void_p()

        assert lib.reactor_operator_on_episode(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        status = lib.reactor_operator_end_episode(None, b"{}", None, ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._robot._check(lib, status, error)

    def test_a_config_without_a_session_is_an_invalid_argument(self) -> None:
        lib = _ffi.get_robot_lib()
        handle, error = ctypes.c_void_p(), ctypes.c_void_p()

        status = lib.reactor_operator_connect(
            b'{"api_url": "http://x"}', ctypes.byref(handle), ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="session_id"):
            reactor_sdk.robot._robot._check(lib, status, error)
        assert handle.value is None

    def test_null_handles_are_answered_not_crashed_on(self) -> None:
        lib = _ffi.get_robot_lib()

        assert lib.reactor_operator_destroy(None) == 0
        assert lib.reactor_operator_on_actions(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        assert lib.reactor_operator_on_frame(None, None, None) == _ffi.ROBOT_INVALID_ARGUMENT
        error = ctypes.c_void_p()
        status = lib.reactor_operator_watch(None, b"[]", None, ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._robot._check(lib, status, error)
        out = ctypes.c_void_p()
        status = lib.reactor_operator_commands(None, ctypes.byref(out), ctypes.byref(error))
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._robot._check(lib, status, error)
        status = lib.reactor_operator_send_command(
            None, b"set_task", None, None, ctypes.byref(error)
        )
        with pytest.raises(InvalidArgumentError, match="null"):
            reactor_sdk.robot._robot._check(lib, status, error)
