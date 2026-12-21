"""Bundle libreactor_ffi and libreactor_robot into the wheel, and tag the wheel
for its platform.

The SDK is pure Python — it reaches the native library through ctypes, never
through a CPython extension — so nothing here compiles anything. What it does is
turn what would otherwise be a `py3-none-any` wheel into a platform wheel carrying
the right binary, which is the only way `pip install reactor-sdk` can work without
asking users to build Rust.

Two consequences of ctypes worth knowing, because they shape the tags:

* No libpython is linked, so one wheel serves every supported interpreter. The
  Python tag stays `py3` and the ABI tag stays `none`; only the platform tag varies.
* The library is loaded by name at first use, so it only has to *be* in the package
  directory. `reactor_sdk/_ffi.py` looks there second, after ``REACTOR_FFI_LIB``.

Set ``REACTOR_FFI_LIB`` to bundle a specific binary. With nothing set, the build
looks for a release build in the Cargo workspace and falls back to a pure wheel if
there is none — which is what keeps ``pip install -e .`` and the test suite working
in a checkout with no Rust build.

``libreactor_robot``, the library of ``reactor_sdk.robot``, goes into the same
wheel beside it, found the same way through ``REACTOR_ROBOT_LIB``
(``cargo build -p reactor-robot-lib --release``). A wheel without it still works
for everything but ``reactor_sdk.robot``. It is bundled only with
libreactor_ffi: a pure wheel bundles neither.
"""

from __future__ import annotations

import os
import sys
import sysconfig
from pathlib import Path
from typing import Any

from hatchling.builders.hooks.plugin.interface import BuildHookInterface

#: Package-relative destination. Must match the names `reactor_sdk/_ffi.py` looks for.
LIB_NAMES = {
    "darwin": "libreactor_ffi.dylib",
    "win32": "reactor_ffi.dll",
}
DEFAULT_LIB_NAME = "libreactor_ffi.so"

#: The same for libreactor_robot. Must match the names `_find_robot_lib` looks for.
ROBOT_LIB_NAMES = {
    "darwin": "libreactor_robot.dylib",
    "win32": "reactor_robot.dll",
}
DEFAULT_ROBOT_LIB_NAME = "libreactor_robot.so"


def _expected_lib_name() -> str:
    return LIB_NAMES.get(sys.platform, DEFAULT_LIB_NAME)


def _expected_robot_lib_name() -> str:
    return ROBOT_LIB_NAMES.get(sys.platform, DEFAULT_ROBOT_LIB_NAME)


def _platform_tag() -> str:
    """The wheel's platform tag.

    ``REACTOR_WHEEL_PLATFORM_TAG`` wins when set, and the macOS/Windows release builds
    set it. The inferred value is a fallback for local builds, and it is only a
    guess: ``sysconfig.get_platform()`` reports the floor *the interpreter* was built
    against, not the one the bundled library actually needs. Those differ — Rust
    targets macOS 11 on arm64 by default while libwebrtc needs 13 on x86_64 — and a
    tag that understates the requirement is the bad direction, because pip installs
    the wheel and the failure surfaces later as a load error.

    On Linux the inferred value is a bare ``linux_x86_64``, which PyPI rejects
    outright; the workflow runs ``auditwheel`` to find the manylinux or musllinux
    tag the binary has actually earned.
    """
    override = os.environ.get("REACTOR_WHEEL_PLATFORM_TAG")
    if override:
        return override
    return sysconfig.get_platform().replace("-", "_").replace(".", "_")


def _locate_library(root: Path) -> Path | None:
    """Find the native library to bundle, or None to build a pure wheel."""
    return _locate(root, "REACTOR_FFI_LIB", _expected_lib_name())


def _locate_robot_library(root: Path) -> Path | None:
    """Find libreactor_robot to bundle, or None to leave it out."""
    return _locate(root, "REACTOR_ROBOT_LIB", _expected_robot_lib_name())


def _locate(root: Path, env: str, name: str) -> Path | None:
    """The file `env` names, else `name` in the workspace's release build."""
    override = os.environ.get(env)
    if override:
        candidate = Path(override)
        if not candidate.is_file():
            raise FileNotFoundError(f"{env} points at {candidate}, which does not exist")
        return candidate

    # sdks/python -> repo root
    for target_dir in (root.parent.parent / "target" / "release",):
        candidate = target_dir / name
        if candidate.is_file():
            return candidate
    return None


class BundleNativeLibraryHook(BuildHookInterface):
    PLUGIN_NAME = "bundle-native-library"

    def initialize(self, version: str, build_data: dict[str, Any]) -> None:
        if self.target_name != "wheel":
            return

        library = _locate_library(Path(self.root))
        if library is None:
            self.app.display_warning(
                f"{_expected_lib_name()} not found — building a pure-Python wheel. "
                "It will need REACTOR_FFI_LIB set at runtime, or the library copied "
                "next to the installed package. Set REACTOR_FFI_LIB at build time, "
                "or run `cargo build -p reactor-ffi --release`, to bundle it."
            )
            return

        build_data["force_include"][str(library)] = f"reactor_sdk/{_expected_lib_name()}"

        robot_library = _locate_robot_library(Path(self.root))
        if robot_library is None:
            self.app.display_warning(
                f"{_expected_robot_lib_name()} not found — the wheel has no "
                "reactor_sdk.robot library. Set REACTOR_ROBOT_LIB at build time, or "
                "run `cargo build -p reactor-robot-lib --release`, to bundle it."
            )
        else:
            build_data["force_include"][str(robot_library)] = (
                f"reactor_sdk/{_expected_robot_lib_name()}"
            )
            self.app.display_info(f"bundling {robot_library}")

        # Not pure_python, because an `any` wheel carrying a macOS dylib would install
        # happily on Linux and fail at the first call.
        build_data["pure_python"] = False

        # Tagged explicitly rather than via infer_tag, which would read the *build
        # interpreter's* ABI and stamp something like cp313-cp313 — locking a wheel to
        # one interpreter version for no reason. ctypes links no libpython, so a single
        # wheel serves every interpreter the project supports; only the platform
        # varies.
        build_data["tag"] = f"py3-none-{_platform_tag()}"

        self.app.display_info(f"bundling {library} into a {build_data['tag']} wheel")
