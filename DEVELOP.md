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

Rust handles wire headers and primitive encodings. Exact builtins have a native
packing path, and common one-shot inputs decode natively with omitted or
explicitly supported default arguments. For regular streaming, Rust saves the
cursor relative to the object and an iterative stack of owned partial
containers. Only immutable input windows cross the language boundary;
there is no retained reference into the streaming input buffer. The input
window size is not an object-size threshold.

The one-shot and streaming input APIs count buffer size in bytes, independent
of shape. They accept C-contiguous one-byte buffers as flat bytes, copy
strided inputs in C order, and reject Fortran-only contiguous views rather
than silently reordering them. To select physical order for a Fortran view,
pass `view.tobytes(order="A")` explicitly.

For hooks and non-default decoding options, Rust scans to the end of the
current object without invoking Python hooks. The Python API layer then
decodes that complete object once. Hooks therefore run later than in the
Cython streaming implementation, and they do not re-run on a successful
resume. Built-in extension types use that same complete-object path.
Unfinished input counts toward the buffer limit until the object completes,
and `tell()` reports completed operations, not partially staged progress.
`skip` and the header-only methods still use the Python path.

This is not yet a drop-in release backend. It does not implement the Cython
Packer's buffer protocol or `buf_size` allocation hint and has no release
wheel integration. It is not tested on free-threaded CPython, PyPy, macOS,
or Windows. The existing Cython-specific allocation and
partial-state-ownership tests do not apply to this backend.
