# Developer's note

### Build

```
$ make cython
```


### Test

MessagePack uses `pytest` for testing.
Run test with following command:

```
$ make test
```

### GitHub Actions dependencies

Workflow action versions are pinned in `.github/workflows/actions.lock`.
After changing a `uses:` reference or adding a workflow, regenerate and verify
the lockfile with the official GitHub CLI extension:

```
$ gh extension install github/gh-actions-lock
$ gh actions-lock --no-narrow
$ gh actions-lock --verify --no-narrow
```

Review and commit the workflow changes together with the generated lockfile.
Do not edit the lockfile by hand. Dependabot updates the corresponding lockfile
entries when it updates action versions in onboarded workflows.

Keep the PyPI publish action's SHA reference: it also uses the reference to
select its Docker image. `--no-narrow` preserves this reference.

### Experimental Rust backend

The prototype uses PyO3 and leaves the default Cython build and wheel process
unchanged. Use a recent stable Rust toolchain and a GIL-enabled CPython with
development headers. From the repository root:

```sh
python rust/build_inplace.py
MSGPACK_RUST=1 python -m pytest -q
```

`MSGPACK_RUST=1` explicitly selects the prototype and fails to import if the
extension is missing. `MSGPACK_PUREPYTHON` takes precedence. The prototype can
run from a clean checkout without building the Cython extension. To compare
with Cython after building it, run `python -m benchmark.rust_prototype`.

The opt-in backend exposes native PyO3 `Packer`, `Unpacker`, and `unpackb`.
The Python module only re-exports them; it does not inherit from or delegate to
the pure-Python codec. Hooks, exception and extension value types, and the
standard Python datetime/Unicode APIs remain available.

The streaming decoder owns its byte buffer and saves a cursor relative to the
current object plus an iterative stack of owned partial results. There are no
borrowed input slices in the saved state. A single object is decoded across
feeds without restarting at its first byte. When callbacks or custom Unicode
error handling are configured, Rust first scans the object without running
them. It then decodes the complete object in Rust and invokes each callback
once. A completed object is consumed even if a callback fails. This differs
from Cython, which can call a hook before the outer object has arrived.
Unfinished input counts toward the buffer limit until the object completes,
and `tell()` reports completed operations, not partially staged progress.

The input APIs count buffer size in bytes, independent of shape. They accept
C-contiguous one-byte buffers as flat bytes, copy strided inputs in C order,
and reject Fortran-only contiguous views rather than silently reordering them.
To select physical order for a Fortran view, pass `view.tobytes(order="A")`
explicitly. The `Packer.getbuffer()` view is an immutable snapshot, not a
live export of the packer's internal buffer.

This is not yet a drop-in release backend. It has no release wheel integration
and has not been tested on free-threaded CPython, PyPy, macOS, or Windows.
The Cython-specific allocation and partial-state-ownership tests do not apply.
