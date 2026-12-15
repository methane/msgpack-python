"""Opt-in Rust wire codec with the existing Python stream and hook machinery."""

import sys
from functools import wraps

from . import fallback as _py
from ._rmsgpack import (
    StreamFormatError,
    StreamStackError,
    StreamState,
    pack_builtin,
    read_token,
    unpack_builtin,
    write_header,
)


class Packer(_py.Packer):
    __doc__ = _py.Packer.__doc__
    __bytes__ = _py.Packer.bytes

    def _pack(self, obj, nest_limit=_py.DEFAULT_RECURSE_LIMIT):
        if nest_limit >= 0:
            data = pack_builtin(
                obj,
                bool(self._use_bin_type),
                bool(self._use_float),
                bool(self._strict_types),
                type(self._unicode_errors) is str and self._unicode_errors == "strict",
                _py.DEFAULT_RECURSE_LIMIT - nest_limit,
            )
            if data is not None:
                return self._buffer.write(data)
            if type(obj) is _py.Timestamp:
                return self._write_ext(-1, obj.to_bytes())
            if type(obj) is _py.ExtType:
                return self._write_ext(obj.code, obj.data)
        return super()._pack(obj, nest_limit)

    def _header(self, kind, n, code=0):
        if not 0 <= n <= 0xFFFFFFFF:
            raise ValueError("MessagePack item is too large")
        return self._buffer.write(write_header(kind, n, bool(self._use_bin_type), code))

    def _pack_array_header(self, n):
        return self._header(_py.TYPE_ARRAY, n)

    def _pack_map_header(self, n):
        return self._header(_py.TYPE_MAP, n)

    def _pack_raw_header(self, n):
        return self._header(_py.TYPE_RAW, n)

    def _pack_bin_header(self, n):
        return self._header(_py.TYPE_BIN, n)

    def _write_ext(self, code, data):
        self._header(_py.TYPE_EXT, len(data), code)
        return self._buffer.write(data)

    def pack_ext_type(self, typecode, data):
        if not isinstance(typecode, int):
            raise TypeError("typecode must have int type.")
        if not 0 <= typecode <= 127:
            raise ValueError("typecode should be 0-127")
        if not isinstance(data, bytes):
            raise TypeError("data must have bytes type")
        self._write_ext(typecode, data)
        if self._autoreset:
            result = self.bytes()
            self.reset()
            return result
        return None


def _not_reentrant(method):
    @wraps(method)
    def guarded(self, *args, **kwargs):
        if getattr(self, "_busy", False):
            raise RuntimeError("Unpacker is already executing")
        self._busy = True
        try:
            return method(self, *args, **kwargs)
        finally:
            self._busy = False

    return guarded


def _check_input_view(view):
    if view.itemsize != 1:
        raise BufferError("cannot unpack from multi-byte object")
    if view.f_contiguous and not view.c_contiguous:
        raise TypeError("cannot unpack a Fortran-contiguous buffer that is not C-contiguous")


class Unpacker(_py.Unpacker):
    __doc__ = _py.Unpacker.__doc__

    @_not_reentrant
    def __init__(self, file_like=None, **kwargs):
        super().__init__(file_like, **kwargs)
        self._python_parse = False
        self._need = 1
        limits = (
            self._max_str_len,
            self._max_bin_len,
            self._max_array_len,
            self._max_map_len,
            self._max_ext_len,
        )
        default_conversion = (
            self._use_list is True
            and not self._raw
            and self._strict_map_key
            and type(self._timestamp) is int
            and self._timestamp == 0
            and self._list_hook is None
            and self._object_hook is None
            and self._object_pairs_hook is None
            and self._ext_hook is _py.ExtType
            and type(self._unicode_errors) is str
            and self._unicode_errors == "strict"
        )
        if all(type(n) is int and -sys.maxsize - 1 <= n <= sys.maxsize for n in limits):
            self._stream = StreamState(not default_conversion, limits)
        else:
            self._stream = None

    @_not_reentrant
    def feed(self, next_bytes):
        assert self._feeding
        if type(next_bytes) is bytes:
            self._append_input(next_bytes, len(next_bytes))
            return
        with memoryview(next_bytes) as view:
            _check_input_view(view)
            self._append_input(view, view.nbytes, not view.c_contiguous)

    def _append_input(self, data, size, copy=False):
        if len(self._buffer) - self._buff_i + size > self._max_buffer_size:
            raise _py.BufferFull
        if self._buf_checkpoint > 0:
            del self._buffer[: self._buf_checkpoint]
            self._buff_i -= self._buf_checkpoint
            self._buf_checkpoint = 0
        # extend reads a C-contiguous view as a flat byte buffer, regardless
        # of its shape. Keep explicit C-order copying for strided input.
        self._buffer.extend(data.tobytes() if copy else data)

    unpack = _not_reentrant(_py.Unpacker.unpack)
    __next__ = next = _not_reentrant(_py.Unpacker.__next__)
    skip = _not_reentrant(_py.Unpacker.skip)
    read_map_header = _not_reentrant(_py.Unpacker.read_map_header)
    read_array_header = _not_reentrant(_py.Unpacker.read_array_header)

    @_not_reentrant
    def read_bytes(self, n):
        if self._stream is not None and self._stream.started:
            raise ValueError("Cannot switch unpacking methods while an object is incomplete")
        return super().read_bytes(n)

    def _unpack(self, execute=_py.EX_CONSTRUCT):
        if self._stream is None or self._python_parse:
            return super()._unpack(execute)
        if execute != _py.EX_CONSTRUCT:
            if self._stream.started:
                raise ValueError("Cannot switch unpacking methods while an object is incomplete")
            return super()._unpack(execute)

        # _buff_i remains at this object's start. _reserve may compact the
        # bytearray, but the native cursor is relative to the object, not it.
        while True:
            offset = self._stream.offset
            self._reserve(offset + self._need)
            start = self._buff_i + offset
            end = start + max(16 * 1024, self._need)
            # Only an immutable bytes window crosses into Rust. Reserve,
            # feed and bytearray compaction never invalidate Rust state.
            sample = bytes(memoryview(self._buffer)[start:end])
            try:
                used, need, constructed, result = self._stream.advance(sample)
            except StreamFormatError as exc:
                self._stream_failed()
                raise _py.FormatError(str(exc)) from None
            except StreamStackError as exc:
                self._stream_failed()
                raise _py.StackError(str(exc)) from None
            except Exception:
                self._stream_failed()
                raise
            if not used:
                self._need = need
                continue
            self._need = 1
            if constructed:
                self._buff_i += used
                return result
            # The whole object has arrived. Invoke hooks exactly once without
            # resetting Python's cursor between a scan and a callback.
            end = self._buff_i + used
            self._python_parse = True
            try:
                return super()._unpack(execute)
            except BaseException:
                # Don't restart a complete item whose hook already ran.
                self._buff_i = end
                self._consume()
                raise
            finally:
                self._python_parse = False

    def _reserve(self, n, raise_outofdata=True):
        if self._feeding:
            return super()._reserve(n, raise_outofdata)
        buffer = self._buffer
        if len(buffer) - self._buff_i >= n:
            return
        if self._buf_checkpoint:
            del buffer[: self._buf_checkpoint]
            self._buff_i -= self._buf_checkpoint
            self._buf_checkpoint = 0
        target = self._buff_i + n
        if target > self._max_buffer_size:
            raise _py.BufferFull
        while len(buffer) < target:
            capacity = self._max_buffer_size - len(buffer)
            request = min(max(self._read_size, target - len(buffer)), capacity)
            data = self.file_like.read(request)
            if not isinstance(data, bytes):
                raise TypeError("file_like.read() must return bytes")
            if not data:
                if raise_outofdata:
                    self._buff_i = self._buf_checkpoint
                    raise _py.OutOfData
                break
            if len(data) > capacity:
                raise _py.BufferFull
            buffer.extend(data)

    def _stream_failed(self):
        self._need = 1
        self._buff_i += self._stream.error_offset
        self._consume()

    def _read_header(self):
        self._reserve(1)
        while True:
            i = self._buff_i
            try:
                size, kind, n, obj = read_token(bytes(self._buffer[i : i + 9]))
            except ValueError as exc:
                raise _py.FormatError(str(exc)) from None
            if size > 0:
                break
            # _reserve can compact the buffer or roll back on an incomplete read.
            self._reserve(-size)
        self._buff_i += size
        if kind == _py.TYPE_IMMEDIATE:
            return kind, 0, obj
        if kind == _py.TYPE_ARRAY:
            limit, name = self._max_array_len, "max_array_len"
        elif kind == _py.TYPE_MAP:
            limit, name = self._max_map_len, "max_map_len"
        elif kind == _py.TYPE_RAW:
            limit, name = self._max_str_len, "max_str_len"
        elif kind == _py.TYPE_BIN:
            limit, name = self._max_bin_len, "max_bin_len"
        else:
            limit, name = self._max_ext_len, "max_ext_len"
        if n > limit:
            raise ValueError(f"{n} exceeds {name}({limit})")
        if kind in (_py.TYPE_RAW, _py.TYPE_BIN):
            return kind, n, self._read(n)
        if kind == _py.TYPE_EXT:
            return kind, obj, self._read(n)
        return kind, n, None

    def _get_extradata(self):
        return bytes(super()._get_extradata())


_NATIVE_DEFAULTS = {
    "use_list": True,
    "raw": False,
    "strict_map_key": True,
    "object_hook": None,
    "object_pairs_hook": None,
    "list_hook": None,
    "ext_hook": _py.ExtType,
    "unicode_errors": None,
}


def unpackb(packed, **kwargs):
    """Decode one object with the Rust token parser; see msgpack.unpackb."""
    if type(packed) is bytes and all(
        name in _NATIVE_DEFAULTS and value is _NATIVE_DEFAULTS[name]
        for name, value in kwargs.items()
    ):
        result = unpack_builtin(packed)
        if result is not None:
            return result[0]
    with memoryview(packed) as view:
        _check_input_view(view)
        unpacker = Unpacker(None, max_buffer_size=view.nbytes, **kwargs)
        unpacker._append_input(view, view.nbytes, not view.c_contiguous)
        unpacker._stream = None
    try:
        value = unpacker._unpack()
    except _py.OutOfData:
        raise ValueError("Unpack failed: incomplete input") from None
    except RecursionError:
        raise _py.StackError from None
    if unpacker._got_extradata():
        raise _py.ExtraData(value, unpacker._get_extradata())
    return value
