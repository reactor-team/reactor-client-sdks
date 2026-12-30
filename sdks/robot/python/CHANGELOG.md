# Changelog

All notable changes to `reactor-robot-sdk` (import `reactor_robot`) are
documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.0.0/);
versioning follows [Semantic Versioning](https://semver.org/). The package is
experimental: before 1.0, a minor release may change its API.

## [Unreleased]

### Added

- `Robot.halt()` stops the playback of `Robot.execute()`: the rows not played
  yet are dropped, and no chunk plays until `Robot.resume()`, across episodes,
  reconnects and a new `connect()`. The robot stays connected. Before, nothing
  but `close()` did, which ends the session: `Robot.stop()` ends the captures
  only, and the chunks received still play. `Robot.halted` says whether it is
  halted, and `on_hold` hears it with the new reason `"halted"`. After a
  resume the robot moves again with the first chunk of a capture taken since.
  The native library adds `reactor_robot_halt`, `reactor_robot_resume` and
  `reactor_robot_halted`, and Rust `Robot::halt`, `resume` and `halted`.
- `Robot.end_episode()` takes a `result` (`"success"`, `"failure"` or
  `"aborted"`) and a `detail`, and `Episode.end()` does the same inside a `with`
  block. Before, only an `Operator` could say how an episode turned out, and
  every episode a robot ended was recorded as `aborted`, a simulator's successes
  included. The native library adds `reactor_robot_end_episode_with`, and Rust
  `Robot::end_episode_with`.
- A capture of a stepped robot takes a camera's past frames, each under its own
  `capture_time_us`, so a simulator that played a chunk can send the frame of
  every row to a model with a history. A streamed robot refuses such a capture.
- `Robot.execute(callback, on_error="halt")` halts the playback when the
  callback raises, so no row plays after one it refused. The default,
  `"continue"`, plays the next row, as before.

### Fixed

- `Robot.send()` and `send_observation()` give `None` for a stepped step that
  worked and has no actions, as from a policy with nothing new to play. The
  future used to fail with `CaptureFailedError`, as if the policy had failed.
  A step that failed or was refused still raises it. Typed code now sees
  `RobotFuture[Actions | None]`. The native library reports such a step as
  `REACTOR_PENDING_NO_ACTIONS`.
- A robot can drive a model that declares the fields of its state (`proprio` in
  the runtime's `ReactorRobotApp`). Such a model takes each field as a parameter
  of `observe`, but the robot always sent them under one `state` object, which
  the model refuses: every capture of a stepped robot failed, and a streamed
  robot got no actions and no error. The robot now reads the model's schema as
  it connects and sends the state the way the model declares it.
  `Capture.state()` takes the same mapping as before. `connect()` fails if the
  model does not send its schema. Rust has `StateLayout`.
- A stepped robot sends the states of the captures replaced while a step ran,
  not only their frames, to a model with a `history` above 1. The model used to
  see past frames next to a repeated state. In Rust, `StepSink::step` takes an
  `Earlier`, the frames and the states.
- A row whose `Robot.execute` callback raised now counts as not played, as the
  docstring said: the robot's `executed` report leaves it out, and the
  playback stats count it as failed. Before, the library could not tell, and
  counted and reported the row as played. Playback still goes on with the
  next row, unless `on_error="halt"`. A callback that ends with `SystemExit`
  or `KeyboardInterrupt` counts as one that raised.
- `Robot.run_episodes()` no longer loses the episodes that finished, nor
  leaves the episode in progress running on the model, when it stops early.
  On an error, or on Ctrl-C, it first ends the episode in progress as aborted;
  the exception raised has the episodes that finished as its `finished`
  attribute. Ctrl-C now reaches the run while it waits on the library, cancels
  it, and is raised again once the episode was aborted. The native library
  adds `reactor_episodes_run_cancel`, and `reactor_episodes_run_wait` takes a
  `timeout_ms` and stores the finished episodes also on error. In Rust,
  `Robot::run_episodes` takes a `CancelToken` and fails with
  `RunEpisodesStopped`, which carries the finished episodes and the episode it
  aborted.
- `Actions.capture_to_action_ms` carries the latency the runtime sends with
  each `actions` message: milliseconds from the capture on the robot to the
  chunk sent, across both clocks. It is None before the robot reported its
  clock offset, and from a runtime that does not send it. The SDK used to
  drop it. `OperatorActions` has it too. The native `ReactorRobotActions`
  ends with `capture_to_action_ms` and `has_capture_to_action_ms`, and Rust
  `Actions` has `capture_to_action_ms: Option<f64>`.
- `Robot.stop()` can no longer deadlock. The robot held one lock across the
  network calls of `start_episode`, `end_episode`, `record_episode` and
  `episode_steps`, and `stop()`, `send()`, `capture()` and `run_stats` waited
  for it; a signal handler that called `stop()` while the main thread was in
  one of those calls never returned. The robot now holds its lock only to read
  its state, never across a native call that waits, and `stop()` takes no lock
  at all. A `close()` while a call is in progress on another thread no longer
  frees the native robot under that call: the robot is released once the call
  returns.
- `Robot.on_actions` without an event loop no longer queues chunks for
  `dispatch()` without limit. After a stall, `dispatch()` delivered every
  queued chunk, oldest first, so the robot acted on stale chunks. By default
  only the newest chunk waits now: a newer one replaces it, and
  `Robot.dropped_actions` counts those dropped. `on_actions(..., maxsize=n)`
  keeps the newest `n` (oldest dropped), and `maxsize=None` keeps the old
  unbounded queue. `Operator.actions()` keeps its bound of 64.
- `CaptureSkippedError`, `CaptureFailedError` and `CaptureOtherEpisodeError`
  are subclasses of `RobotError`, so `except RobotError` catches them. A
  skipped capture is a normal outcome in streamed mode, as the model steps on
  the newest observation.
- A call on a robot that is closed, or never connected, raises the new
  `RobotClosedError`, a subclass of `RobotError` and of `RuntimeError`, which
  it raised before. One `except RobotError` now covers a closed robot and a
  disconnected one (`NotConnectedError`).

### Changed

- **Breaking:** `Robot.end_episode()`, `record_episode()`, `episode_steps()`,
  `run_episode()` and `run_episodes()`, and `Episode.run()`, `steps()` and
  `record()`, return a `RobotFuture`, as every other call that goes over the
  network does: `await` it, or block on it with `result(timeout)`. They used to
  block and return the value. `before_each` of `run_episodes` runs on the run's
  own thread; cancelling its future, or Ctrl-C while `result()` waits, cancels
  the run and aborts the episode in progress.

- `libreactor_robot` has an ABI version of its own, 7:
  `reactor_robot_abi_version()` and `REACTOR_ROBOT_ABI_VERSION` in
  `reactor_robot.h`. `reactor_robot` refuses a library of another version at
  load with `AbiMismatchError`. Version 7 changes the execute callback,
  `reactor_robot_execute_fn`: it returns an `int`, `REACTOR_ROBOT_ROW_PLAYED`
  (0) for a row the robot played and any other value for one it did not. In
  Rust, `Robot::execute` takes a callback that returns `()` or a `RowOutcome`.

## [0.1.0]

### Added

- **The robot SDK is its own package.** `reactor-robot-sdk`, imported as
  `reactor_robot`, holds what was `reactor_sdk.robot` in `reactor-sdk` 1.17.0,
  with its own version and its own wheel, which carries `libreactor_robot`
  only. It does not depend on `reactor-sdk`. `reactor-sdk[robot]` installs it,
  and `reactor_sdk.robot` re-exports it.
- `Participant.connect(session_id, token, role=...)` joins a robot's session as
  any role the model declares that does not step the policy. The role is
  required. A participant watches outputs (`watch`, `on_frame`), receives the
  joined actions (`on_actions`, `actions()`) and sends the commands the
  model's `joined` lists for its role (`commands`, `send_command`); any other
  command raises `CommandNotAllowedError` and nothing is sent. A role that
  steps is refused at connect. `Operator` is a `Participant` that joins as
  `operator` by default and adds the episode commands and the episode stream.
- `Robot(..., role=...)` and `Operator.connect(..., role=...)` join as another
  role than `robot` and `operator`. A robot's role must step the policy, an
  operator's must not, whatever its name; the connect fails otherwise.
- `reactor_robot.AuthError`, `fetch_jwt`, `DEFAULT_API_URL` and
  `LOCAL_API_URL`: the package's own copies of `reactor_sdk`'s.

### Changed

- Exchanging `api_key` for a token raises `reactor_robot.AuthError`, not
  `reactor_sdk.AuthError`, and the package logs to the `reactor_robot` logger,
  not `reactor_sdk.robot`.
- `from reactor_robot import *` no longer fails: `__all__` named
  `EpisodeSummary` without importing it.

### Moved from reactor-sdk

The robot changes made in `reactor-sdk` after 1.17.0 and not released there.

#### Added

- `reactor_robot.Robot.on_episode(callback)` hears each episode boundary
  of the session, whoever started or ended the episode: an `Episode` when one
  starts, with its task, seed and metadata, and an `EpisodeEnded` when one
  ends. Before, a robot knew only the episodes it started itself, so it could
  not set the scene for an episode an operator or an evaluation script
  started. Each boundary is heard once, in order with the actions. The native
  library adds `reactor_robot_on_episode`. Experimental, as the rest of
  `reactor_robot`.
- `reactor_robot.Operator.send_command(command, data)` sends the model's
  commands from the operator's own connection, and returns the model's reply,
  or None when it answered with no message. `Operator.commands` lists the
  commands the model's `joined` gives the operator's role, without `join`. A command the role
  may not send raises the new `CommandNotAllowedError`, and nothing is sent.
  With these, an operator sets a policy's inputs (`set_<field>`), calls its
  events and pauses it (`set_policy_enabled`) without a second `Reactor`
  connection. Experimental, as the rest of `reactor_robot`.
- `reactor_robot.Operator.on_frame(callback)` hands over every frame of
  the watched outputs as it arrives: the camera's name and a `ViewFrame` with
  the capture stamp its metadata carries, to show the live cameras. It holds
  only the newest frame of each track that the callback has not had, so a slow
  callback sees fewer frames, not older ones. Before, an operator got a
  camera's frames only inside the actions, one per step. Experimental, as the
  rest of `reactor_robot`.

#### Changed

- `reactor_robot` uses a second native library, `libreactor_robot`. The
  robot's and the operator's functions (`reactor_robot_*`,
  `reactor_operator_*`, `reactor_capture_*` and `reactor_episode_run_*`) moved
  there from `libreactor_ffi`, with the same names and signatures. The
  `reactor-robot-sdk` wheel carries `libreactor_robot` only. Strings that
  `libreactor_robot` returns are released with its own
  `reactor_robot_free_string`, not with `reactor_free_string`. Set
  `REACTOR_ROBOT_LIB` to load `libreactor_robot` from another path, as
  `REACTOR_FFI_LIB` does for `libreactor_ffi`. A local build makes it with
  `cargo build -p reactor-robot-lib --release`.
- `ViewFrame.capture_time_us` is `int | None`: `on_frame` gives None for a
  frame with no stamp. Frames inside `OperatorActions` always have one.
- `Operator.episodes()` and `Robot.run_episodes()` run in `libreactor_robot`,
  so every binding gets the same rules. `episodes()` takes the episodes and
  their actions from the library's stream (`reactor_operator_episodes`),
  which groups the actions of each episode, holds up to `maxsize` of them,
  drops the oldest when full, and closes an episode at its end, at the next
  start or when the stream or the operator closes. The stream also holds up
  to `maxsize` episodes not yet taken: when one more starts, the oldest one
  not taken, which has always ended already, is discarded with its actions.
  `run_episodes()` runs its loop in the library (`reactor_robot_episodes_run`)
  and calls `before_each` on the caller's thread; what `before_each` raises
  stops the loop and is raised as before. The signatures and the results do not change. A negative
  `max_steps` is now refused before the first `before_each`, not after the
  first episode started; and `close()` from another thread between two
  episodes raises `NotConnectedError`, as it already did during one, instead
  of `RuntimeError`.

#### Fixed

- An `Operator` joins a step's actions to the frame of their capture also when
  the frame arrives after the actions, as it does with a policy that answers
  in a few milliseconds: the video is slower than the data channel. Before,
  such actions came with the camera in `missing`, step after step. Now the
  operator holds actions until each watched view has shown their frame, or a
  later one, which means the frame never comes; what the model sent after
  them waits behind them, in order. No timeout: a view no longer watched, a
  disconnect or a lost session hand over what waits at once. Up to 64 events
  are held: past that, the oldest held actions go with their camera in
  `missing`, so a view that stops showing frames holds no more.
