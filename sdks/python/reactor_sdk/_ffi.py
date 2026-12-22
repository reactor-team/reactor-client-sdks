"""ctypes bindings to libreactor_ffi and libreactor_robot.

The shared library is located by (in priority order):
1. ``REACTOR_FFI_LIB`` environment variable
2. ``libreactor_ffi.dylib`` / ``libreactor_ffi.so`` next to this file
3. ``<repo-root>/target/release/libreactor_ffi.<ext>``

``reactor_sdk.robot`` uses a second library, libreactor_robot, with the
``reactor_robot_*``, ``reactor_operator_*``, ``reactor_capture_*`` and
``reactor_episode_run_*`` functions of reactor_robot.h. It is located the same
way: ``REACTOR_ROBOT_LIB``, then ``libreactor_robot.<ext>`` next to this file,
then ``<repo-root>/target/release``. Its strings are released with its own
``reactor_robot_free_string``, never with ``reactor_free_string``.
"""

from __future__ import annotations

import ctypes
import os
import sys
from pathlib import Path

# ---------------------------------------------------------------------------
# Library loading
# ---------------------------------------------------------------------------

# The ABI these signatures describe, equal to REACTOR_ABI_VERSION in
# reactor_ffi.h — the Rust side keeps its own copy pinned to that header with a
# test, so a release that bumps the ABI bumps all three in one change.
ABI_VERSION = 6


class AbiMismatchError(RuntimeError):
    """The loaded libreactor_ffi speaks an ABI version this SDK cannot use.

    ctypes resolves every `reactor_` symbol by name, so a library one version
    behind loads cleanly and then reads these `argtypes` one position off — an
    older build takes the callbacks pointer where `auto_resume_tracks` sits now,
    which looks like a crash or a hang rather than a version error. Checking the
    version first is what makes it the latter.
    """


def _find_lib() -> str:
    if path := os.environ.get("REACTOR_FFI_LIB"):
        return path
    if sys.platform == "darwin":
        names = ["libreactor_ffi.dylib"]
    elif sys.platform == "win32":
        names = ["reactor_ffi.dll"]
    else:
        names = ["libreactor_ffi.so"]

    here = Path(__file__).parent
    for name in names:
        candidate = here / name
        if candidate.exists():
            return str(candidate)

    # Walk up to find the Cargo workspace root and look in target/release
    cursor = here
    for _ in range(8):
        release = cursor / "target" / "release" / names[0]
        if release.exists():
            return str(release)
        cursor = cursor.parent

    raise FileNotFoundError(
        f"libreactor_ffi not found.  Set REACTOR_FFI_LIB or copy the built "
        f"library next to {__file__}"
    )


def _check_abi_version(lib: ctypes.CDLL) -> None:
    """Refuse a library that does not speak ABI_VERSION, before a signature is used.

    Runs first in `_load()` so a stale library found through `REACTOR_FFI_LIB` or
    an old local build is rejected at load time, not at the first `reactor_create`
    call. The same gate exists in the Java and C++ bindings for the same reason.
    """
    try:
        abi_version = lib.reactor_abi_version
    except AttributeError:
        raise AbiMismatchError(
            f"reactor_sdk speaks reactor-ffi ABI version {ABI_VERSION}, and the "
            f"loaded library exports no reactor_abi_version — it predates it. "
            f"Rebuild it with `cargo build -p reactor-ffi --release`."
        ) from None
    abi_version.restype = ctypes.c_uint32
    abi_version.argtypes = []
    actual = abi_version()
    if actual != ABI_VERSION:
        raise AbiMismatchError(
            f"reactor_sdk speaks reactor-ffi ABI version {ABI_VERSION}, the loaded "
            f"library speaks {actual}. They are not compatible; rebuild it with "
            f"`cargo build -p reactor-ffi --release` or point REACTOR_FFI_LIB at "
            f"the rebuilt library."
        )


def _load() -> ctypes.CDLL:
    lib = ctypes.CDLL(_find_lib())
    _check_abi_version(lib)

    # void*-returning functions need explicit restype
    lib.reactor_create.restype = ctypes.c_void_p
    lib.reactor_create.argtypes = [
        ctypes.c_char_p,  # api_url
        ctypes.c_char_p,  # model_name
        ctypes.c_char_p,  # jwt (nullable)
        ctypes.c_int,  # local
        ctypes.c_int,  # auto_resume_tracks
        ctypes.c_void_p,  # callbacks (nullable)
        ctypes.c_char_p,  # sdk_version (nullable)
        ctypes.c_char_p,  # sdk_type (nullable)
    ]

    lib.reactor_create_with_adm.restype = ctypes.c_void_p
    lib.reactor_create_with_adm.argtypes = [
        ctypes.c_char_p,
        ctypes.c_char_p,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_int,  # auto_resume_tracks
        ctypes.c_void_p,
        ctypes.c_int,  # adm_mode
        ctypes.c_char_p,  # sdk_version (nullable)
        ctypes.c_char_p,  # sdk_type (nullable)
    ]

    # 0 = quiesced, -1 = a callback is still running (see reactor_ffi.h).
    lib.reactor_destroy.restype = ctypes.c_int
    lib.reactor_destroy.argtypes = [ctypes.c_void_p]

    lib.reactor_connect.restype = None
    lib.reactor_connect.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # session_id (nullable)
        ctypes.POINTER(ctypes.c_uint32),  # connection_id (nullable)
        ctypes.c_void_p,  # completion (nullable)
        ctypes.c_void_p,  # userdata
    ]

    lib.reactor_disconnect.restype = None
    lib.reactor_disconnect.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]

    lib.reactor_reconnect.restype = None
    lib.reactor_reconnect.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]

    lib.reactor_publish_track.restype = None
    lib.reactor_publish_track.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_pause_track.restype = None
    lib.reactor_pause_track.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_resume_track.restype = None
    lib.reactor_resume_track.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_set_bitrate.restype = None
    lib.reactor_set_bitrate.argtypes = [
        ctypes.c_void_p,
        ctypes.c_int32,
        ctypes.c_int32,
        ctypes.c_int32,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_set_track_bitrate.restype = None
    lib.reactor_set_track_bitrate.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_int32,
        ctypes.c_int32,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_request_clip.restype = None
    lib.reactor_request_clip.argtypes = [
        ctypes.c_void_p,
        ctypes.c_double,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_request_recording.restype = None
    lib.reactor_request_recording.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]

    lib.reactor_request_schema.restype = None
    lib.reactor_request_schema.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]

    lib.reactor_get_stats.restype = None
    lib.reactor_get_stats.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]

    lib.reactor_send_command.restype = None
    lib.reactor_send_command.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # name
        ctypes.c_char_p,  # args_json
        ctypes.c_char_p,  # uploads_json
        ctypes.c_void_p,  # completion fn ptr
        ctypes.c_void_p,  # userdata
    ]

    lib.reactor_upload_file.restype = None
    lib.reactor_upload_file.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
    ]

    lib.reactor_upload_bytes.restype = None
    lib.reactor_upload_bytes.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_void_p,  # data
        ctypes.c_size_t,  # len
        ctypes.c_char_p,  # name
        ctypes.c_char_p,  # mime_type
        ctypes.c_void_p,  # completion fn ptr
        ctypes.c_void_p,  # userdata
    ]

    lib.reactor_status.restype = ctypes.c_char_p
    lib.reactor_status.argtypes = [ctypes.c_void_p]

    lib.reactor_session_id.restype = ctypes.c_void_p
    lib.reactor_session_id.argtypes = [ctypes.c_void_p]

    # All three return heap JSON to free with reactor_free_string, hence
    # c_void_p rather than c_char_p — ctypes converts the latter to bytes and
    # loses the pointer needed to release it. reactor_unpublish_track returns
    # null on success and a heap error object on failure, the same convention.
    lib.reactor_tracks.restype = ctypes.c_void_p
    lib.reactor_tracks.argtypes = [ctypes.c_void_p]

    lib.reactor_unpublish_track.restype = ctypes.c_void_p
    lib.reactor_unpublish_track.argtypes = [ctypes.c_void_p, ctypes.c_char_p]

    lib.reactor_paused_tracks.restype = ctypes.c_void_p
    lib.reactor_paused_tracks.argtypes = [ctypes.c_void_p]

    lib.reactor_free_string.restype = None
    lib.reactor_free_string.argtypes = [ctypes.c_void_p]

    lib.reactor_push_video_frame.restype = None
    lib.reactor_push_video_frame.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_void_p,  # data
        ctypes.c_uint32,  # width
        ctypes.c_uint32,  # height
    ]

    lib.reactor_push_video_frame_with_metadata.restype = None
    lib.reactor_push_video_frame_with_metadata.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_void_p,  # data
        ctypes.c_uint32,  # width
        ctypes.c_uint32,  # height
        ctypes.c_void_p,  # user_data (NULL = send untagged)
        ctypes.c_uint32,  # user_data_len
    ]

    lib.reactor_time_micros.restype = ctypes.c_int64
    lib.reactor_time_micros.argtypes = []

    lib.reactor_push_video_frame_with_metadata_at.restype = None
    lib.reactor_push_video_frame_with_metadata_at.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_void_p,  # data
        ctypes.c_uint32,  # width
        ctypes.c_uint32,  # height
        ctypes.c_void_p,  # user_data (NULL = send untagged)
        ctypes.c_uint32,  # user_data_len
        ctypes.c_int64,  # capture_time_us
    ]

    lib.reactor_push_video_frame_timed.restype = None
    lib.reactor_push_video_frame_timed.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_void_p,  # data
        ctypes.c_uint32,  # width
        ctypes.c_uint32,  # height
        ctypes.c_void_p,  # user_data (NULL = send untagged)
        ctypes.c_uint32,  # user_data_len
        ctypes.c_int,  # has_capture_time
        ctypes.c_int64,  # capture_time_us
        ctypes.c_double,  # binding_ms
        ctypes.c_uint64,  # generation (reactor_push_begin)
    ]

    lib.reactor_push_begin.restype = ctypes.c_uint64
    lib.reactor_push_begin.argtypes = [ctypes.c_void_p]

    lib.reactor_frame_delivered.restype = None
    lib.reactor_frame_delivered.argtypes = []

    lib.reactor_push_audio_frame.restype = None
    lib.reactor_push_audio_frame.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_void_p,  # data
        ctypes.c_uint32,  # samples_per_channel
        ctypes.c_uint32,  # sample_rate
        ctypes.c_uint32,  # num_channels
    ]

    _bind_stepped(lib)
    _bind_encoded_step_frames(lib)
    _bind_step_result_data(lib)
    _bind_step_codecs(lib)
    return lib


def _robot_lib_names() -> list[str]:
    if sys.platform == "darwin":
        return ["libreactor_robot.dylib"]
    if sys.platform == "win32":
        return ["reactor_robot.dll"]
    return ["libreactor_robot.so"]


def _find_robot_lib() -> str:
    """Where libreactor_robot is: as `_find_lib`, with ``REACTOR_ROBOT_LIB``."""
    if path := os.environ.get("REACTOR_ROBOT_LIB"):
        return path
    names = _robot_lib_names()

    here = Path(__file__).parent
    for name in names:
        candidate = here / name
        if candidate.exists():
            return str(candidate)

    cursor = here
    for _ in range(8):
        release = cursor / "target" / "release" / names[0]
        if release.exists():
            return str(release)
        cursor = cursor.parent

    raise FileNotFoundError(
        f"libreactor_robot not found.  Set REACTOR_ROBOT_LIB, copy the built "
        f"library next to {__file__}, or build it with "
        f"`cargo build -p reactor-robot-lib --release`"
    )


def _load_robot() -> ctypes.CDLL:
    """Load libreactor_robot and bind the robot's and the operator's functions."""
    lib = ctypes.CDLL(_find_robot_lib())
    # Every string the library hands out for the caller to release.
    lib.reactor_robot_free_string.restype = None
    lib.reactor_robot_free_string.argtypes = [ctypes.c_void_p]
    _bind_robot(lib)
    _bind_operator(lib)
    return lib


#: The robot's functions, which `reactor_sdk.robot` is built on. Added without an
#: ABI bump, so bound only when present; `has_robot()` is what a caller asks
#: before using one.
ROBOT_FUNCTIONS = (
    "reactor_robot_connect",
    "reactor_robot_connect_wait",
    "reactor_robot_connect_cancel",
    "reactor_robot_connect_free",
    "reactor_robot_clock_now_us",
    "reactor_robot_capture_begin",
    "reactor_capture_time_us",
    "reactor_capture_frame",
    "reactor_capture_state_json",
    "reactor_capture_free",
    "reactor_robot_send",
    "reactor_robot_send_pending",
    "reactor_robot_on_actions",
    "reactor_robot_execute",
    "reactor_robot_on_hold",
    "reactor_robot_on_connection",
    "reactor_robot_destroy",
)

#: Robot accessors added after `ROBOT_FUNCTIONS`, also without an ABI bump: a
#: library with the robot functions may lack them, so they are bound on their
#: own and `has_robot_accessors()` says whether they are there.
ROBOT_ACCESSORS = (
    "reactor_robot_session_id",
    "reactor_robot_media_received",
)

#: The robot's episode functions, added after `ROBOT_ACCESSORS`: a library may
#: have those accessors and lack these, so they are bound on their own and
#: `has_robot_episodes()` says whether they are there.
ROBOT_EPISODES = (
    "reactor_robot_start_episode",
    "reactor_robot_end_episode",
)

#: The robot's episode runs, added after `ROBOT_EPISODES`: a library may have
#: those functions and lack these, so they are bound on their own and
#: `has_robot_episode_runs()` says whether they are there.
ROBOT_EPISODE_RUN_FUNCTIONS = (
    "reactor_robot_episode_run",
    "reactor_episode_run_wait",
    "reactor_episode_run_free",
    "reactor_robot_episode_steps",
    "reactor_robot_episode_record",
    "reactor_robot_camera",
    "reactor_robot_state",
    "reactor_robot_set",
    "reactor_robot_set_begin",
    "reactor_robot_set_wait",
    "reactor_robot_set_cancel",
    "reactor_robot_set_free",
    "reactor_robot_start",
    "reactor_robot_stop",
    "reactor_robot_run_stats",
    "reactor_robot_run_wait",
)

#: The statuses the robot's functions return (REACTOR_ROBOT_* in reactor_robot.h).
ROBOT_OK = 0
ROBOT_INVALID_ARGUMENT = 1
ROBOT_NOT_CONNECTED = 2
ROBOT_UNKNOWN_CAMERA = 3
ROBOT_CORE_ERROR = 4
ROBOT_UNKNOWN_TRACK = 5
ROBOT_PENDING = 6
ROBOT_CANCELLED = 7
ROBOT_COMMAND_NOT_ALLOWED = 8

#: A frame's pixel layout: three bytes per pixel, rows top to bottom, no padding.
PIXEL_FORMAT_RGB8 = 0

#: What became of a capture sent with `reactor_robot_send_pending`
#: (REACTOR_PENDING_* in reactor_robot.h).
PENDING_ACTIONS = 0
PENDING_SKIPPED = 1
PENDING_FAILED = 2
PENDING_OTHER_EPISODE = 3
PENDING_DISCONNECTED = 4


def has_robot(lib: object) -> bool:
    """Whether `lib` exports every robot function."""
    return all(hasattr(lib, name) for name in ROBOT_FUNCTIONS)


def has_robot_accessors(lib: object) -> bool:
    """Whether `lib` exports the robot's session id and media accessors."""
    return all(hasattr(lib, name) for name in ROBOT_ACCESSORS)


def has_robot_episodes(lib: object) -> bool:
    """Whether `lib` exports the robot's episode functions."""
    return all(hasattr(lib, name) for name in ROBOT_EPISODES)


def has_robot_executed(lib: object) -> bool:
    """Whether `lib` exports ``reactor_robot_executed``, the report of a chunk
    the robot played itself."""
    return hasattr(lib, "reactor_robot_executed")


def has_robot_episode_runs(lib: object) -> bool:
    """Whether `lib` exports the robot's episode run functions."""
    return all(hasattr(lib, name) for name in ROBOT_EPISODE_RUN_FUNCTIONS)


#: The robot's episodes in a row, added after `ROBOT_EPISODE_RUN_FUNCTIONS`:
#: a library may have those and lack these, so they are bound on their own
#: and `has_robot_episodes_runs()` says whether they are there.
ROBOT_EPISODES_RUN_FUNCTIONS = (
    "reactor_robot_episodes_run",
    "reactor_episodes_run_wait",
    "reactor_episodes_run_free",
)


def has_robot_episodes_runs(lib: object) -> bool:
    """Whether `lib` exports the robot's functions that run episodes in a row."""
    return all(hasattr(lib, name) for name in ROBOT_EPISODES_RUN_FUNCTIONS)


def has_robot_on_episode(lib: object) -> bool:
    """Whether `lib` exports ``reactor_robot_on_episode``, the robot's callback
    for each episode boundary of its session."""
    return hasattr(lib, "reactor_robot_on_episode")


def _bind_robot(lib: ctypes.CDLL) -> None:
    if not has_robot(lib):
        return
    # error_out receives a heap string to free with reactor_robot_free_string, hence
    # a pointer to c_void_p rather than to c_char_p, as reactor_unpublish_track.
    error_out = ctypes.POINTER(ctypes.c_void_p)

    lib.reactor_robot_connect.restype = ctypes.c_int
    lib.reactor_robot_connect.argtypes = [
        ctypes.c_char_p,  # config_json
        ctypes.POINTER(ctypes.c_void_p),  # connect_out (free with reactor_robot_connect_free)
        error_out,
    ]
    lib.reactor_robot_connect_wait.restype = ctypes.c_int
    lib.reactor_robot_connect_wait.argtypes = [
        ctypes.c_void_p,  # connect
        ctypes.c_int64,  # timeout_ms (negative = for as long as it takes)
        ctypes.POINTER(ctypes.c_void_p),  # robot_out
        error_out,
    ]
    lib.reactor_robot_connect_cancel.restype = None
    lib.reactor_robot_connect_cancel.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_connect_free.restype = None
    lib.reactor_robot_connect_free.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_clock_now_us.restype = ctypes.c_int64
    lib.reactor_robot_clock_now_us.argtypes = []
    lib.reactor_robot_capture_begin.restype = ctypes.c_void_p
    lib.reactor_robot_capture_begin.argtypes = [ctypes.c_void_p]
    lib.reactor_capture_time_us.restype = ctypes.c_int64
    lib.reactor_capture_time_us.argtypes = [ctypes.c_void_p]
    lib.reactor_capture_frame.restype = ctypes.c_int
    lib.reactor_capture_frame.argtypes = [
        ctypes.c_void_p,  # capture
        ctypes.c_char_p,  # track
        ctypes.c_uint32,  # format (PIXEL_FORMAT_*)
        ctypes.c_uint32,  # width
        ctypes.c_uint32,  # height
        ctypes.c_void_p,  # data
        ctypes.c_size_t,  # len
        ctypes.POINTER(ctypes.c_int64),  # capture_time_us (NULL = the capture's)
        error_out,
    ]
    lib.reactor_capture_state_json.restype = ctypes.c_int
    lib.reactor_capture_state_json.argtypes = [ctypes.c_void_p, ctypes.c_char_p, error_out]
    lib.reactor_capture_free.restype = None
    lib.reactor_capture_free.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_send.restype = ctypes.c_int
    lib.reactor_robot_send.argtypes = [ctypes.c_void_p, ctypes.c_void_p, error_out]
    lib.reactor_robot_send_pending.restype = ctypes.c_int
    lib.reactor_robot_send_pending.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # capture (consumed)
        ctypes.c_void_p,  # on_done (ROBOT_ON_PENDING_FN, NULL = as reactor_robot_send)
        ctypes.c_void_p,  # user_data
        error_out,
    ]
    lib.reactor_robot_on_actions.restype = ctypes.c_int
    lib.reactor_robot_on_actions.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # callback (ROBOT_ON_ACTIONS_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]
    lib.reactor_robot_execute.restype = ctypes.c_int
    lib.reactor_robot_execute.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # callback (ROBOT_EXECUTE_FN, not NULL)
        ctypes.c_void_p,  # user_data
    ]
    lib.reactor_robot_on_hold.restype = ctypes.c_int
    lib.reactor_robot_on_hold.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # callback (ROBOT_ON_HOLD_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]
    lib.reactor_robot_on_connection.restype = ctypes.c_int
    lib.reactor_robot_on_connection.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # callback (ROBOT_ON_CONNECTION_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]
    # 0 = quiesced, -1 = a callback is still running (see reactor_robot.h).
    lib.reactor_robot_destroy.restype = ctypes.c_int
    lib.reactor_robot_destroy.argtypes = [ctypes.c_void_p]
    _bind_robot_accessors(lib)
    _bind_robot_episodes(lib)
    _bind_robot_episode_runs(lib)
    _bind_robot_episodes_runs(lib)
    if has_robot_on_episode(lib):
        lib.reactor_robot_on_episode.restype = ctypes.c_int
        lib.reactor_robot_on_episode.argtypes = [
            ctypes.c_void_p,  # robot
            ctypes.c_void_p,  # callback (ROBOT_ON_EPISODE_FN, NULL = stop delivery)
            ctypes.c_void_p,  # user_data
        ]
    if has_robot_executed(lib):
        lib.reactor_robot_executed.restype = ctypes.c_int
        lib.reactor_robot_executed.argtypes = [
            ctypes.c_void_p,  # robot
            ctypes.c_uint64,  # rows
            ctypes.POINTER(ctypes.c_uint64),  # step_out
            ctypes.POINTER(ctypes.c_void_p),  # error_out
        ]


def _bind_robot_accessors(lib: ctypes.CDLL) -> None:
    if not has_robot_accessors(lib):
        return
    # A heap string to free with reactor_robot_free_string, or NULL.
    lib.reactor_robot_session_id.restype = ctypes.c_void_p
    lib.reactor_robot_session_id.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_media_received.restype = ctypes.c_int
    lib.reactor_robot_media_received.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.POINTER(ctypes.c_uint64),  # video_frames_out
        ctypes.POINTER(ctypes.c_uint64),  # audio_frames_out
    ]


def _bind_robot_episodes(lib: ctypes.CDLL) -> None:
    if not has_robot_episodes(lib):
        return
    error_out = ctypes.POINTER(ctypes.c_void_p)
    lib.reactor_robot_start_episode.restype = ctypes.c_int
    lib.reactor_robot_start_episode.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_char_p,  # start_json (NULL = nothing asked of the episode)
        ctypes.POINTER(ctypes.c_uint64),  # episode_id_out
        error_out,
    ]
    lib.reactor_robot_end_episode.restype = ctypes.c_int
    lib.reactor_robot_end_episode.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_uint64,  # episode_id
        ctypes.c_int,  # aborted
        ctypes.POINTER(ctypes.c_int),  # ended_out
        error_out,
    ]


def _bind_robot_episode_runs(lib: ctypes.CDLL) -> None:
    if not has_robot_episode_runs(lib):
        return
    error_out = ctypes.POINTER(ctypes.c_void_p)
    # A run handle to free with reactor_episode_run_free, or NULL.
    lib.reactor_robot_episode_run.restype = ctypes.c_void_p
    lib.reactor_robot_episode_run.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_uint64,  # episode_id
        ctypes.c_int64,  # max_steps (negative = no limit of the robot's own)
    ]
    lib.reactor_episode_run_wait.restype = ctypes.c_int
    lib.reactor_episode_run_wait.argtypes = [
        ctypes.c_void_p,  # run
        ctypes.POINTER(ctypes.c_void_p),  # result_json_out (free with reactor_robot_free_string)
        error_out,
    ]
    lib.reactor_episode_run_free.restype = None
    lib.reactor_episode_run_free.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_episode_steps.restype = ctypes.c_int
    lib.reactor_robot_episode_steps.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_uint64,  # episode_id
        ctypes.POINTER(ctypes.c_void_p),  # steps_json_out (free with reactor_robot_free_string)
        error_out,
    ]
    lib.reactor_robot_episode_record.restype = ctypes.c_int
    lib.reactor_robot_episode_record.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_uint64,  # episode_id
        ctypes.c_char_p,  # dir
        ctypes.POINTER(ctypes.c_void_p),  # recording_json_out (free with reactor_robot_free_string)
        error_out,
    ]
    lib.reactor_robot_camera.restype = ctypes.c_int
    lib.reactor_robot_camera.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_char_p,  # name
        ctypes.c_void_p,  # callback (ROBOT_READ_FRAME_FN)
        ctypes.c_void_p,  # user_data
        error_out,
    ]
    lib.reactor_robot_state.restype = ctypes.c_int
    lib.reactor_robot_state.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_void_p,  # callback (ROBOT_READ_STATE_FN)
        ctypes.c_void_p,  # user_data
        error_out,
    ]
    lib.reactor_robot_set.restype = ctypes.c_int
    lib.reactor_robot_set.argtypes = [ctypes.c_void_p, ctypes.c_char_p, error_out]
    lib.reactor_robot_set_begin.restype = ctypes.c_int
    lib.reactor_robot_set_begin.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_char_p,  # fields_json
        ctypes.POINTER(ctypes.c_void_p),  # set_out (free with reactor_robot_set_free)
        error_out,
    ]
    lib.reactor_robot_set_wait.restype = ctypes.c_int
    lib.reactor_robot_set_wait.argtypes = [
        ctypes.c_void_p,  # set
        ctypes.c_int64,  # timeout_ms (negative = for as long as it takes)
        error_out,
    ]
    lib.reactor_robot_set_cancel.restype = None
    lib.reactor_robot_set_cancel.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_set_free.restype = None
    lib.reactor_robot_set_free.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_start.restype = ctypes.c_int
    lib.reactor_robot_start.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_double,  # hz (0 = the model's rate)
        error_out,
    ]
    lib.reactor_robot_stop.restype = ctypes.c_int
    lib.reactor_robot_stop.argtypes = [ctypes.c_void_p]
    lib.reactor_robot_run_stats.restype = ctypes.c_int
    lib.reactor_robot_run_stats.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.POINTER(ctypes.c_void_p),  # stats_json_out (free with reactor_robot_free_string)
        error_out,
    ]
    lib.reactor_robot_run_wait.restype = ctypes.c_int
    lib.reactor_robot_run_wait.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_int64,  # timeout_ms (negative = for as long as it takes)
        error_out,
    ]


def _bind_robot_episodes_runs(lib: ctypes.CDLL) -> None:
    if not has_robot_episodes_runs(lib):
        return
    error_out = ctypes.POINTER(ctypes.c_void_p)
    lib.reactor_robot_episodes_run.restype = ctypes.c_int
    lib.reactor_robot_episodes_run.argtypes = [
        ctypes.c_void_p,  # robot
        ctypes.c_char_p,  # start_json (NULL = nothing asked of the episodes)
        ctypes.c_size_t,  # count
        ctypes.c_int64,  # max_steps (negative = no limit of the robot's own)
        ctypes.c_void_p,  # before_each (ROBOT_BEFORE_EACH_FN, NULL = none)
        ctypes.c_void_p,  # user_data
        ctypes.POINTER(ctypes.c_void_p),  # run_out (free with reactor_episodes_run_free)
        error_out,
    ]
    lib.reactor_episodes_run_wait.restype = ctypes.c_int
    lib.reactor_episodes_run_wait.argtypes = [
        ctypes.c_void_p,  # run
        ctypes.POINTER(ctypes.c_void_p),  # results_json_out (free with reactor_robot_free_string)
        error_out,
    ]
    lib.reactor_episodes_run_free.restype = None
    lib.reactor_episodes_run_free.argtypes = [ctypes.c_void_p]


#: The operator's functions, which `reactor_sdk.robot.Operator` is built on. Added
#: without an ABI bump, so bound only when present; `has_operator()` is what a
#: caller asks before using one. They return the `ROBOT_*` statuses.
OPERATOR_FUNCTIONS = (
    "reactor_operator_connect",
    "reactor_operator_watch",
    "reactor_operator_on_actions",
    "reactor_operator_destroy",
)


def has_operator(lib: object) -> bool:
    """Whether `lib` exports every operator function."""
    return all(hasattr(lib, name) for name in OPERATOR_FUNCTIONS)


def _bind_operator(lib: ctypes.CDLL) -> None:
    if not has_operator(lib):
        return
    # Heap strings to free with reactor_robot_free_string, as in _bind_robot.
    string_out = ctypes.POINTER(ctypes.c_void_p)

    lib.reactor_operator_connect.restype = ctypes.c_int
    lib.reactor_operator_connect.argtypes = [
        ctypes.c_char_p,  # config_json
        ctypes.POINTER(ctypes.c_void_p),  # operator_out
        string_out,  # error_out
    ]
    lib.reactor_operator_watch.restype = ctypes.c_int
    lib.reactor_operator_watch.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_char_p,  # names_json
        string_out,  # watched_json_out (NULL = not wanted)
        string_out,  # error_out
    ]
    lib.reactor_operator_on_actions.restype = ctypes.c_int
    lib.reactor_operator_on_actions.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_void_p,  # callback (OPERATOR_ON_ACTIONS_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]
    # 0 = quiesced, -1 = a callback is still running (see reactor_robot.h).
    lib.reactor_operator_destroy.restype = ctypes.c_int
    lib.reactor_operator_destroy.argtypes = [ctypes.c_void_p]
    _bind_operator_episodes(lib)
    _bind_operator_episode_streams(lib)
    _bind_operator_commands(lib)
    _bind_operator_frames(lib)


#: The operator's episode functions, added after the operator's own and
#: without an ABI bump, so bound only when present; `has_operator_episodes()`
#: is what a caller asks before using one.
OPERATOR_EPISODE_FUNCTIONS = (
    "reactor_operator_on_episode",
    "reactor_operator_start_episode",
    "reactor_operator_end_episode",
)


def has_operator_episodes(lib: object) -> bool:
    """Whether `lib` exports every operator episode function."""
    return all(hasattr(lib, name) for name in OPERATOR_EPISODE_FUNCTIONS)


#: The operator's episode stream, added after its episode functions and
#: without an ABI bump, so bound only when present;
#: `has_operator_episode_streams()` is what a caller asks before using one.
OPERATOR_EPISODE_STREAM_FUNCTIONS = (
    "reactor_operator_episodes",
    "reactor_operator_episodes_next",
    "reactor_operator_episodes_close",
    "reactor_operator_episodes_free",
    "reactor_operator_episode_next",
    "reactor_operator_episode_ended",
    "reactor_operator_episode_free",
    "reactor_operator_actions_free",
)


def has_operator_episode_streams(lib: object) -> bool:
    """Whether `lib` exports every function of the operator's episode stream."""
    return all(hasattr(lib, name) for name in OPERATOR_EPISODE_STREAM_FUNCTIONS)


def _bind_operator_episode_streams(lib: ctypes.CDLL) -> None:
    if not has_operator_episode_streams(lib):
        return
    string_out = ctypes.POINTER(ctypes.c_void_p)

    lib.reactor_operator_episodes.restype = ctypes.c_int
    lib.reactor_operator_episodes.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_size_t,  # maxsize
        ctypes.c_void_p,  # ready (OPERATOR_EPISODES_READY_FN, NULL = none)
        ctypes.c_void_p,  # user_data
        ctypes.POINTER(ctypes.c_void_p),  # episodes_out (free with reactor_operator_episodes_free)
        string_out,  # error_out
    ]
    lib.reactor_operator_episodes_next.restype = ctypes.c_int
    lib.reactor_operator_episodes_next.argtypes = [
        ctypes.c_void_p,  # episodes
        ctypes.c_int64,  # timeout_ms (negative = for as long as it takes, 0 = only look)
        ctypes.POINTER(ctypes.c_void_p),  # episode_out (NULL once the stream ended)
        string_out,  # started_json_out (NULL = not wanted)
        string_out,  # error_out
    ]
    lib.reactor_operator_episodes_close.restype = None
    lib.reactor_operator_episodes_close.argtypes = [ctypes.c_void_p]
    # 0 = quiesced, -1 = the ready callback is still running.
    lib.reactor_operator_episodes_free.restype = ctypes.c_int
    lib.reactor_operator_episodes_free.argtypes = [ctypes.c_void_p]
    lib.reactor_operator_episode_next.restype = ctypes.c_int
    lib.reactor_operator_episode_next.argtypes = [
        ctypes.c_void_p,  # episode
        ctypes.c_int64,  # timeout_ms (negative = for as long as it takes, 0 = only look)
        # actions_out (NULL once the episode ended; free with reactor_operator_actions_free)
        ctypes.POINTER(ctypes.POINTER(ReactorOperatorActions)),
        string_out,  # error_out
    ]
    lib.reactor_operator_episode_ended.restype = ctypes.c_int
    lib.reactor_operator_episode_ended.argtypes = [
        ctypes.c_void_p,  # episode
        string_out,  # ended_json_out (NULL until it ended)
        string_out,  # error_out
    ]
    lib.reactor_operator_episode_free.restype = None
    lib.reactor_operator_episode_free.argtypes = [ctypes.c_void_p]
    lib.reactor_operator_actions_free.restype = None
    lib.reactor_operator_actions_free.argtypes = [ctypes.POINTER(ReactorOperatorActions)]


#: The operator's command functions, added after its episode functions and
#: without an ABI bump, so bound only when present; `has_operator_commands()`
#: is what a caller asks before using one.
OPERATOR_COMMAND_FUNCTIONS = (
    "reactor_operator_commands",
    "reactor_operator_send_command",
)


def has_operator_commands(lib: object) -> bool:
    """Whether `lib` exports every operator command function."""
    return all(hasattr(lib, name) for name in OPERATOR_COMMAND_FUNCTIONS)


def _bind_operator_commands(lib: ctypes.CDLL) -> None:
    if not has_operator_commands(lib):
        return
    string_out = ctypes.POINTER(ctypes.c_void_p)

    lib.reactor_operator_commands.restype = ctypes.c_int
    lib.reactor_operator_commands.argtypes = [
        ctypes.c_void_p,  # operator
        string_out,  # commands_json_out
        string_out,  # error_out
    ]
    lib.reactor_operator_send_command.restype = ctypes.c_int
    lib.reactor_operator_send_command.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_char_p,  # command
        ctypes.c_char_p,  # data_json (NULL = {})
        string_out,  # reply_json_out (NULL = not wanted; set to NULL when no reply)
        string_out,  # error_out
    ]


#: The operator's frame callback, added after its episode functions and
#: without an ABI bump, so bound only when present; `has_operator_frames()` is
#: what a caller asks before using it.
OPERATOR_FRAME_FUNCTIONS = ("reactor_operator_on_frame",)


def has_operator_frames(lib: object) -> bool:
    """Whether `lib` exports the operator's frame callback."""
    return all(hasattr(lib, name) for name in OPERATOR_FRAME_FUNCTIONS)


def _bind_operator_frames(lib: ctypes.CDLL) -> None:
    if not has_operator_frames(lib):
        return
    lib.reactor_operator_on_frame.restype = ctypes.c_int
    lib.reactor_operator_on_frame.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_void_p,  # callback (OPERATOR_ON_FRAME_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]


def _bind_operator_episodes(lib: ctypes.CDLL) -> None:
    if not has_operator_episodes(lib):
        return
    string_out = ctypes.POINTER(ctypes.c_void_p)

    lib.reactor_operator_on_episode.restype = ctypes.c_int
    lib.reactor_operator_on_episode.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_void_p,  # callback (OPERATOR_ON_EPISODE_FN, NULL = stop delivery)
        ctypes.c_void_p,  # user_data
    ]
    lib.reactor_operator_start_episode.restype = ctypes.c_int
    lib.reactor_operator_start_episode.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_char_p,  # start_json (NULL = nothing asked of the episode)
        ctypes.POINTER(ctypes.c_uint64),  # episode_id_out
        string_out,  # error_out
    ]
    lib.reactor_operator_end_episode.restype = ctypes.c_int
    lib.reactor_operator_end_episode.argtypes = [
        ctypes.c_void_p,  # operator
        ctypes.c_char_p,  # end_json (NULL = nothing declared: aborted)
        string_out,  # ended_json_out (NULL = not wanted; set to NULL when none ran)
        string_out,  # error_out
    ]


#: The functions stepped generation added. They arrived without an ABI bump —
#: adding a function changes nothing an older binding calls — so a library
#: reporting `ABI_VERSION` may still predate them. Bound only when present;
#: `has_stepped()` is what a caller asks before using one. Requiring the
#: result's error and file accessors also turns away an early build of this
#: surface whose `reactor_create_with_options` took one more parameter.
STEPPED_FUNCTIONS = (
    "reactor_create_with_options",
    "reactor_step",
    "reactor_clear_step_inputs",
    "reactor_step_result_step",
    "reactor_step_result_elapsed",
    "reactor_step_result_error",
    "reactor_step_result_file_count",
    "reactor_step_result_file_name",
    "reactor_step_result_file_content_type",
    "reactor_step_result_file_size",
    "reactor_step_result_track_count",
    "reactor_step_result_track_name",
    "reactor_step_result_track_kind",
    "reactor_step_result_track_rate",
    "reactor_step_result_frame_count",
    "reactor_step_result_frame_encoding",
    "reactor_step_result_frame_dtype",
    "reactor_step_result_frame_shape",
    "reactor_step_result_frame_data",
    "reactor_step_result_frame_metadata",
    "reactor_step_result_frame_capture_time_us",
    "reactor_step_result_free",
)


#: Values of a step frame's `encoding`, the wire's FrameEncoding.
FRAME_ENCODING_H264 = 2

#: Encoded input frames for a step, added after stepped generation and, like
#: it, without an ABI bump. Bound only when present; `has_encoded_step_frames()`
#: is what a caller asks before pushing one.
ENCODED_STEP_FUNCTIONS = ("reactor_push_step_encoded_video_frame",)


def has_encoded_step_frames(lib: object) -> bool:
    """Whether `lib` can buffer an encoded video frame for a step."""
    return all(hasattr(lib, name) for name in ENCODED_STEP_FUNCTIONS)


def _bind_encoded_step_frames(lib: ctypes.CDLL) -> None:
    if not has_encoded_step_frames(lib):
        return
    lib.reactor_push_step_encoded_video_frame.restype = None
    lib.reactor_push_step_encoded_video_frame.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track_name
        ctypes.c_int,  # encoding (FRAME_ENCODING_*)
        ctypes.c_void_p,  # data
        ctypes.c_size_t,  # data_len
        ctypes.c_uint32,  # width of the decoded frame
        ctypes.c_uint32,  # height of the decoded frame
        ctypes.c_void_p,  # user_data (NULL = untagged)
        ctypes.c_uint32,  # user_data_len
        ctypes.c_int,  # has_capture_time
        ctypes.c_int64,  # capture_time_us
    ]


#: The data a model returns with a step's result, added after stepped
#: generation and, like it, without an ABI bump. Bound only when present; a
#: library without it reads every result as carrying no data.
STEP_DATA_FUNCTIONS = ("reactor_step_result_data",)


def has_step_result_data(lib: object) -> bool:
    """Whether `lib` can hand out the data a model returned with a step."""
    return all(hasattr(lib, name) for name in STEP_DATA_FUNCTIONS)


def _bind_step_result_data(lib: ctypes.CDLL) -> None:
    if not has_step_result_data(lib):
        return
    lib.reactor_step_result_data.restype = ctypes.c_void_p
    lib.reactor_step_result_data.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t)]


#: The codec switch of a stepped session's step frames, added after stepped
#: generation and, like it, without an ABI bump. Bound only when present;
#: `has_step_codecs()` is what a caller asks before using one.
STEP_CODEC_FUNCTIONS = (
    "reactor_set_codec_preference",
    "reactor_step_frame_encodings",
)


def has_step_codecs(lib: object) -> bool:
    """Whether `lib` can set step codecs."""
    return all(hasattr(lib, name) for name in STEP_CODEC_FUNCTIONS)


def _bind_step_codecs(lib: ctypes.CDLL) -> None:
    if not has_step_codecs(lib):
        return
    # Both return heap strings to free with reactor_free_string, hence
    # c_void_p rather than c_char_p, as reactor_unpublish_track.
    lib.reactor_set_codec_preference.restype = ctypes.c_void_p
    lib.reactor_set_codec_preference.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # track (nullable: every track)
        ctypes.c_char_p,  # codecs_json (nullable: the default)
    ]
    lib.reactor_step_frame_encodings.restype = ctypes.c_void_p
    lib.reactor_step_frame_encodings.argtypes = [ctypes.c_void_p]


def has_stepped(lib: object) -> bool:
    """Whether `lib` exports every stepped-generation function."""
    return all(hasattr(lib, name) for name in STEPPED_FUNCTIONS)


def _bind_stepped(lib: ctypes.CDLL) -> None:
    if not has_stepped(lib):
        return

    lib.reactor_create_with_options.restype = ctypes.c_void_p
    lib.reactor_create_with_options.argtypes = [
        ctypes.c_char_p,  # api_url
        ctypes.c_char_p,  # model_name
        ctypes.c_char_p,  # jwt (nullable)
        ctypes.c_void_p,  # callbacks (nullable)
        ctypes.c_char_p,  # options_json (nullable)
        ctypes.POINTER(ctypes.c_void_p),  # error_out (nullable): heap JSON to free
    ]

    lib.reactor_step.restype = None
    lib.reactor_step.argtypes = [
        ctypes.c_void_p,  # handle
        ctypes.c_char_p,  # state_json (nullable)
        ctypes.c_char_p,  # commands_json (nullable)
        ctypes.c_void_p,  # completion (STEP_COMPLETION_FN)
        ctypes.c_void_p,  # userdata
    ]

    lib.reactor_clear_step_inputs.restype = None
    lib.reactor_clear_step_inputs.argtypes = [ctypes.c_void_p]

    result = ctypes.c_void_p
    lib.reactor_step_result_step.restype = ctypes.c_uint64
    lib.reactor_step_result_step.argtypes = [result]
    lib.reactor_step_result_elapsed.restype = ctypes.c_double
    lib.reactor_step_result_elapsed.argtypes = [result]
    # c_char_p: every string accessor borrows from the result, so ctypes copying
    # the bytes out is exactly right, and nothing is freed through them.
    lib.reactor_step_result_error.restype = ctypes.c_char_p
    lib.reactor_step_result_error.argtypes = [result]
    lib.reactor_step_result_file_count.restype = ctypes.c_uint32
    lib.reactor_step_result_file_count.argtypes = [result]
    lib.reactor_step_result_file_name.restype = ctypes.c_char_p
    lib.reactor_step_result_file_name.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_file_content_type.restype = ctypes.c_char_p
    lib.reactor_step_result_file_content_type.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_file_size.restype = ctypes.c_uint64
    lib.reactor_step_result_file_size.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_track_count.restype = ctypes.c_uint32
    lib.reactor_step_result_track_count.argtypes = [result]
    lib.reactor_step_result_track_name.restype = ctypes.c_char_p
    lib.reactor_step_result_track_name.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_track_kind.restype = ctypes.c_char_p
    lib.reactor_step_result_track_kind.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_track_rate.restype = ctypes.c_double
    lib.reactor_step_result_track_rate.argtypes = [result, ctypes.c_uint32]
    lib.reactor_step_result_frame_count.restype = ctypes.c_uint32
    lib.reactor_step_result_frame_count.argtypes = [result, ctypes.c_uint32]

    frame = [result, ctypes.c_uint32, ctypes.c_uint32]
    lib.reactor_step_result_frame_encoding.restype = ctypes.c_char_p
    lib.reactor_step_result_frame_encoding.argtypes = frame
    lib.reactor_step_result_frame_dtype.restype = ctypes.c_char_p
    lib.reactor_step_result_frame_dtype.argtypes = frame
    lib.reactor_step_result_frame_shape.restype = ctypes.POINTER(ctypes.c_uint32)
    lib.reactor_step_result_frame_shape.argtypes = [*frame, ctypes.POINTER(ctypes.c_uint32)]
    lib.reactor_step_result_frame_data.restype = ctypes.c_void_p
    lib.reactor_step_result_frame_data.argtypes = [*frame, ctypes.POINTER(ctypes.c_size_t)]
    lib.reactor_step_result_frame_metadata.restype = ctypes.c_void_p
    lib.reactor_step_result_frame_metadata.argtypes = [*frame, ctypes.POINTER(ctypes.c_size_t)]
    lib.reactor_step_result_frame_capture_time_us.restype = ctypes.c_int
    lib.reactor_step_result_frame_capture_time_us.argtypes = [
        *frame,
        ctypes.POINTER(ctypes.c_int64),
    ]
    lib.reactor_step_result_free.restype = None
    lib.reactor_step_result_free.argtypes = [result]


# Lazy singleton
_lib: ctypes.CDLL | None = None


def get_lib() -> ctypes.CDLL:
    global _lib
    if _lib is None:
        _lib = _load()
    return _lib


_robot_lib: ctypes.CDLL | None = None


def get_robot_lib() -> ctypes.CDLL:
    """libreactor_robot, loaded on first use: what `reactor_sdk.robot` calls."""
    global _robot_lib
    if _robot_lib is None:
        _robot_lib = _load_robot()
    return _robot_lib


# ---------------------------------------------------------------------------
# C callback types
# ---------------------------------------------------------------------------

# (const char*, void*) -> void
ON_STRING_FN = ctypes.CFUNCTYPE(None, ctypes.c_char_p, ctypes.c_void_p)

# (const char*, const char*, void*) -> void  [on_track]
ON_TRACK_FN = ctypes.CFUNCTYPE(None, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p)

# (track, data, width, height, frame_id, timestamp_us, user_data, user_data_len, userdata)
ON_FRAME_FN = ctypes.CFUNCTYPE(
    None,
    ctypes.c_char_p,  # track name ("" = unattributable, never NULL)
    ctypes.c_void_p,  # data (BGRA bytes)
    ctypes.c_uint32,  # width
    ctypes.c_uint32,  # height
    ctypes.c_uint64,  # frame_id   (0 = no metadata)
    ctypes.c_uint64,  # timestamp_us (0 = no metadata)
    ctypes.c_void_p,  # user_data  (NULL = no metadata)
    ctypes.c_uint32,  # user_data_len
    ctypes.c_void_p,  # userdata
)

# (const char*, const int16_t*, uint32_t, uint32_t, uint32_t, void*) -> void  [on_audio]
ON_AUDIO_FN = ctypes.CFUNCTYPE(
    None,
    ctypes.c_char_p,  # track name
    ctypes.c_void_p,
    ctypes.c_uint32,
    ctypes.c_uint32,
    ctypes.c_uint32,
    ctypes.c_void_p,
)

# (int, const char*, const char*, void*) -> void  [completion]
COMPLETION_FN = ctypes.CFUNCTYPE(
    None, ctypes.c_int, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p
)


# (int ok, ReactorStepResult* result, const char* error_json, void*) -> void.
# `result` is c_void_p, not a pointer type ctypes would wrap: it arrives owned,
# and has to be handed back to reactor_step_result_free as the same address.
STEP_COMPLETION_FN = ctypes.CFUNCTYPE(
    None, ctypes.c_int, ctypes.c_void_p, ctypes.c_char_p, ctypes.c_void_p
)


class ReactorRobotActions(ctypes.Structure):
    """The actions of one step, as `reactor_robot_on_actions` hands them over.

    Borrowed for the duration of the callback: every pointer in it is invalid
    once the callback returns.
    """

    _fields_ = [
        ("step", ctypes.c_uint64),
        ("capture_time_us", ctypes.c_int64),
        ("chunk", ctypes.POINTER(ctypes.c_double)),  # rows * columns, row-major
        ("rows", ctypes.c_size_t),
        ("columns", ctypes.c_size_t),
        ("dt_ms", ctypes.c_double),
        ("names", ctypes.POINTER(ctypes.c_char_p)),  # `columns` names, or NULL
        ("extra_json", ctypes.c_char_p),
        ("generate_ms", ctypes.c_double),
        ("observation_age_ms", ctypes.c_double),
        ("episode_id", ctypes.c_uint64),  # from 1; 0 when the model runs no episodes
    ]


# (const ReactorRobotActions*, void*) -> void
ROBOT_ON_ACTIONS_FN = ctypes.CFUNCTYPE(None, ctypes.POINTER(ReactorRobotActions), ctypes.c_void_p)


class ReactorPendingOutcome(ctypes.Structure):
    """What became of one capture, as `reactor_robot_send_pending` hands it
    to its callback.

    Borrowed for the duration of the callback: every pointer in it is invalid
    once the callback returns.
    """

    _fields_ = [
        ("capture_time_us", ctypes.c_int64),
        ("outcome", ctypes.c_int),  # PENDING_*
        ("actions", ctypes.POINTER(ReactorRobotActions)),  # with PENDING_ACTIONS, else NULL
        ("answered_capture_time_us", ctypes.c_int64),  # with PENDING_SKIPPED
        ("step", ctypes.c_uint64),  # with PENDING_FAILED
        ("episode_id", ctypes.c_uint64),  # with PENDING_OTHER_EPISODE; 0 = none
        ("message", ctypes.c_char_p),  # why there are no actions; never NULL
    ]


# (const ReactorPendingOutcome*, void*) -> void
ROBOT_ON_PENDING_FN = ctypes.CFUNCTYPE(None, ctypes.POINTER(ReactorPendingOutcome), ctypes.c_void_p)


class ReactorRobotActionRow(ctypes.Structure):
    """One row of a chunk, as `reactor_robot_execute` hands it over when due.

    Borrowed for the duration of the callback: `values` is invalid once the
    callback returns.
    """

    _fields_ = [
        ("step", ctypes.c_uint64),
        ("index", ctypes.c_size_t),
        ("rows", ctypes.c_size_t),
        ("values", ctypes.POINTER(ctypes.c_double)),  # `columns` values
        ("columns", ctypes.c_size_t),
        ("due_us", ctypes.c_int64),
        ("capture_time_us", ctypes.c_int64),
        ("dt_ms", ctypes.c_double),
        ("episode_id", ctypes.c_uint64),  # 0 when the model runs no episodes
    ]


# (const ReactorRobotActionRow*, void*) -> void
ROBOT_EXECUTE_FN = ctypes.CFUNCTYPE(None, ctypes.POINTER(ReactorRobotActionRow), ctypes.c_void_p)


class ReactorRobotHold(ctypes.Structure):
    """A hold as it started, as `reactor_robot_on_hold` hands it over.

    Borrowed for the duration of the callback.
    """

    _fields_ = [
        ("reason", ctypes.c_char_p),
        ("since_us", ctypes.c_int64),
        ("last_step", ctypes.c_int64),  # -1 when no chunk came before it
        ("detail", ctypes.c_char_p),  # or NULL
    ]


# (const ReactorRobotHold*, void*) -> void
ROBOT_ON_HOLD_FN = ctypes.CFUNCTYPE(None, ctypes.POINTER(ReactorRobotHold), ctypes.c_void_p)

# (const char* boundary_json, void*) -> void
ROBOT_ON_EPISODE_FN = ctypes.CFUNCTYPE(None, ctypes.c_char_p, ctypes.c_void_p)


class ReactorRobotConnectionEvent(ctypes.Structure):
    """A step of the robot's connection, as `reactor_robot_on_connection`
    hands it over.

    Borrowed for the duration of the callback.
    """

    _fields_ = [
        ("state", ctypes.c_char_p),
        ("attempt", ctypes.c_uint32),
        ("session_id", ctypes.c_char_p),  # or NULL
        ("detail", ctypes.c_char_p),  # or NULL
    ]


# (const ReactorRobotConnectionEvent*, void*) -> void
ROBOT_ON_CONNECTION_FN = ctypes.CFUNCTYPE(
    None, ctypes.POINTER(ReactorRobotConnectionEvent), ctypes.c_void_p
)


class ReactorRobotFrame(ctypes.Structure):
    """A camera frame a reader set with `reactor_robot_camera` hands back.

    `data` stays the reader's own; the library copies it as soon as the reader
    returns.
    """

    _fields_ = [
        ("format", ctypes.c_uint32),  # PIXEL_FORMAT_*
        ("width", ctypes.c_uint32),
        ("height", ctypes.c_uint32),
        ("data", ctypes.c_void_p),  # width * height * 3 bytes in RGB8
        ("len", ctypes.c_size_t),
    ]


# (ReactorRobotFrame*, void*) -> int: 1 = a frame, 0 = none this tick, < 0 = failed
ROBOT_READ_FRAME_FN = ctypes.CFUNCTYPE(
    ctypes.c_int, ctypes.POINTER(ReactorRobotFrame), ctypes.c_void_p
)

# (const char** state_json_out, void*) -> int: 1 = a state, 0 = none, < 0 = failed
ROBOT_READ_STATE_FN = ctypes.CFUNCTYPE(
    ctypes.c_int, ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p
)

# (size_t index, const char** error_out, void*) -> int: 0 = go on, else stop
ROBOT_BEFORE_EACH_FN = ctypes.CFUNCTYPE(
    ctypes.c_int, ctypes.c_size_t, ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p
)


class ReactorViewFrame(ctypes.Structure):
    """A frame of a watched output: a camera's view inside
    `ReactorOperatorActions`, or any watched output as
    `reactor_operator_on_frame` hands it over.

    Borrowed for the duration of the callback.
    """

    _fields_ = [
        ("track", ctypes.c_char_p),  # the camera's name, or another output's
        ("width", ctypes.c_uint32),
        ("height", ctypes.c_uint32),
        ("data", ctypes.POINTER(ctypes.c_uint8)),  # BGRA, `len` bytes
        ("len", ctypes.c_size_t),
        ("capture_time_us", ctypes.c_int64),  # -1 for none, from on_frame
    ]


class ReactorOperatorActions(ctypes.Structure):
    """A step's actions joined to the frames of the capture it observed, as
    `reactor_operator_on_actions` hands them over.

    Borrowed for the duration of the callback: every pointer in it is invalid
    once the callback returns.
    """

    _fields_ = [
        ("actions", ReactorRobotActions),
        ("frames", ctypes.POINTER(ReactorViewFrame)),  # `frame_count`, or NULL
        ("frame_count", ctypes.c_size_t),
        ("missing", ctypes.POINTER(ctypes.c_char_p)),  # `missing_count`, or NULL
        ("missing_count", ctypes.c_size_t),
    ]


# (const ReactorOperatorActions*, void*) -> void
OPERATOR_ON_ACTIONS_FN = ctypes.CFUNCTYPE(
    None, ctypes.POINTER(ReactorOperatorActions), ctypes.c_void_p
)

# (const char* boundary_json, void*) -> void
OPERATOR_ON_EPISODE_FN = ctypes.CFUNCTYPE(None, ctypes.c_char_p, ctypes.c_void_p)

# (const ReactorViewFrame*, void*) -> void
OPERATOR_ON_FRAME_FN = ctypes.CFUNCTYPE(None, ctypes.POINTER(ReactorViewFrame), ctypes.c_void_p)

# (void*) -> void: something changed that a take on the stream may give
OPERATOR_EPISODES_READY_FN = ctypes.CFUNCTYPE(None, ctypes.c_void_p)


class ReactorCallbacks(ctypes.Structure):
    _fields_ = [
        ("on_status", ON_STRING_FN),
        ("on_error", ON_STRING_FN),
        ("on_message", ON_STRING_FN),
        ("on_runtime_message", ON_STRING_FN),
        ("on_track", ON_TRACK_FN),
        ("on_capabilities", ON_STRING_FN),
        ("on_session_id", ON_STRING_FN),
        ("on_frame", ON_FRAME_FN),
        ("on_audio", ON_AUDIO_FN),
        ("userdata", ctypes.c_void_p),
    ]
