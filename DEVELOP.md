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

Rust handles the wire headers and primitive encodings. Exact builtins have a
native packing path, and default `unpackb(bytes)` builds common Python values
without the Python streaming layer. Default streaming can decode one fully
buffered object natively from a bounded 16 KiB snapshot. Stream buffering,
partial reads, hooks, non-default options and exceptional cases still use
Python orchestration around the Rust wire parser. There is no Cython backend call in this mode.

This is not yet a drop-in release backend. It has the Python fallback's
streaming rollback semantics (including hooks on retried partial objects),
does not implement the Cython Packer's buffer protocol or `buf_size` allocation
hint, and has no release wheel integration. It is not tested on free-threaded
CPython, PyPy, macOS, or Windows. The existing Cython-specific allocation and
partial-state-ownership tests do not apply to this backend.
