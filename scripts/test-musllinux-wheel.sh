#!/bin/sh
# Run in a fresh Python Alpine container, without the build toolchain or prebuilts.
set -eu
python -m venv /tmp/smoke
PY=/tmp/smoke/bin/python
"$PY" -m pip install --quiet --upgrade "pip>=26.2.2"
"$PY" -m pip install --no-index /io/dist/*.whl
cd /tmp
unset REACTOR_FFI_LIB REACTOR_ROBOT_LIB PYTHONPATH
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
robot_library = pathlib.Path(_ffi._find_robot_lib()).resolve()
assert robot_library.is_relative_to(site), (robot_library, site)
robot = _ffi.get_robot_lib()
assert robot.reactor_robot_clock_now_us() >= 0
robot.reactor_robot_free_string(None)
print(f'{reactor_sdk.__version__}: bundled libraries load and run on musl: {library}, {robot_library}')
PY
"$PY" -m pip install --quiet pytest pytest-asyncio
"$PY" -m pytest -v -o cache_dir=/tmp/pytest-cache /io/sdks/python/tests/test_ffi_bindings.py \
    /io/sdks/python/tests/test_client.py
