#!/bin/sh
# Run in a fresh Python Alpine container, without the build toolchain or prebuilts.
#
# REACTOR_WHEEL_PACKAGE picks what /io/dist holds, as build-musllinux-wheel.sh
# built it: sdk (default), reactor-sdk with libreactor_ffi; robot,
# reactor-robot-sdk with libreactor_robot.
set -eu
PACKAGE="${REACTOR_WHEEL_PACKAGE:-sdk}"
case "$PACKAGE" in
    sdk | robot) ;;
    *) echo "REACTOR_WHEEL_PACKAGE must be sdk or robot, not $PACKAGE" >&2; exit 1 ;;
esac
python -m venv /tmp/smoke
PY=/tmp/smoke/bin/python
"$PY" -m pip install --quiet --upgrade "pip>=26.2.2"
"$PY" -m pip install --no-index /io/dist/*.whl
cd /tmp
unset REACTOR_FFI_LIB REACTOR_ROBOT_LIB PYTHONPATH
"$PY" -m pip install --quiet pytest pytest-asyncio

if [ "$PACKAGE" = robot ]; then
    "$PY" - <<'PY'
import pathlib
import sysconfig

import reactor_robot
from reactor_robot import _ffi

library = pathlib.Path(_ffi._find_robot_lib()).resolve()
site = pathlib.Path(sysconfig.get_paths()['purelib']).resolve()
assert library.is_relative_to(site), (library, site)
lib = _ffi.get_robot_lib()
assert lib.reactor_robot_clock_now_us() >= 0
lib.reactor_robot_free_string(None)
print(f'{reactor_robot.__version__}: bundled library loads and runs on musl: {library}')
PY
    # The operator suite's tests against the real library, and its fakes,
    # plus TestRealLibrary, which calls the bundled library through most of
    # its bindings. numpy: test_reactor_robot_smoke.py builds frames with it.
    "$PY" -m pip install --quiet numpy
    "$PY" -m pytest -v -o cache_dir=/tmp/pytest-cache \
        /io/sdks/robot/python/tests/test_reactor_robot_operator.py \
        /io/sdks/robot/python/tests/test_reactor_robot_smoke.py::TestRealLibrary
    exit 0
fi

"$PY" - <<'PY'
import pathlib
import sysconfig

import reactor_sdk
from reactor_sdk import _ffi

library = pathlib.Path(_ffi._find_lib()).resolve()
site = pathlib.Path(sysconfig.get_paths()['purelib']).resolve()
assert library.is_relative_to(site), (library, site)
lib = _ffi.get_lib()
assert lib.reactor_status(None) == b'disconnected'
assert lib.reactor_destroy(None) == 0
print(f'{reactor_sdk.__version__}: bundled library loads and runs on musl: {library}')
PY
"$PY" -m pytest -v -o cache_dir=/tmp/pytest-cache /io/sdks/python/tests/test_ffi_bindings.py \
    /io/sdks/python/tests/test_client.py
