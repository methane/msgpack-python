"""Build the opt-in Rust backend for the current CPython interpreter."""

import os
import shutil
import subprocess
import sys
import sysconfig
from pathlib import Path

root = Path(__file__).resolve().parent
if sys.implementation.name != "cpython" or sysconfig.get_config_var("Py_GIL_DISABLED"):
    raise SystemExit("Use a GIL-enabled CPython for this prototype.")

target = root / "target"
subprocess.run(
    [
        "cargo",
        "build",
        "--release",
        "--locked",
        "--manifest-path",
        str(root / "Cargo.toml"),
        "--target-dir",
        str(target),
    ],
    env={**os.environ, "PYO3_PYTHON": sys.executable},
    check=True,
)
lib = {
    "win32": "_rmsgpack.dll",
    "darwin": "lib_rmsgpack.dylib",
}.get(sys.platform, "lib_rmsgpack.so")
dst = root.parent / "msgpack" / ("_rmsgpack" + sysconfig.get_config_var("EXT_SUFFIX"))
shutil.copyfile(target / "release" / lib, dst)
print(dst)
