"""Opt-in Rust wire codec with the existing Python stream and hook machinery."""

from functools import wraps

from . import fallback as _py
from ._rmsgpack import pack_builtin, read_token, unpack_builtin, unpack_prefix, write_header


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


class Unpacker(_py.Unpacker):
    __doc__ = _py.Unpacker.__doc__

    @_not_reentrant
    def __init__(self, file_like=None, **kwargs):
        super().__init__(file_like, **kwargs)
        self._fast_stream = not (kwargs.keys() - {"read_size"})
        self._python_parse = False
    feed = _not_reentrant(_py.Unpacker.feed)
    unpack = _not_reentrant(_py.Unpacker.unpack)
    __next__ = next = _not_reentrant(_py.Unpacker.__next__)
    skip = _not_reentrant(_py.Unpacker.skip)
    read_bytes = _not_reentrant(_py.Unpacker.read_bytes)
    read_map_header = _not_reentrant(_py.Unpacker.read_map_header)
    read_array_header = _not_reentrant(_py.Unpacker.read_array_header)

    def _unpack(self, execute=_py.EX_CONSTRUCT):
        if not self._fast_stream or self._python_parse or execute != _py.EX_CONSTRUCT:
            return super()._unpack(execute)
        self._reserve(1)
        i = self._buff_i
        # Bound copying per object. Never borrow a mutable bytearray while
        # building objects that may trigger the Python allocator or GC.
        sample = bytes(memoryview(self._buffer)[i : i + 16 * 1024])
        result = unpack_prefix(sample)
        if result is not None:
            used, value = result
            self._buff_i += used
            return value
        self._python_parse = True
        try:
            return super()._unpack(execute)
        finally:
            self._python_parse = False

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


def unpackb(packed, **kwargs):
    """Decode one object with the Rust token parser; see msgpack.unpackb."""
    if not kwargs and type(packed) is bytes:
        result = unpack_builtin(packed)
        if result is not None:
            return result[0]
    view = memoryview(packed)
    try:
        if view.itemsize != 1:
            raise BufferError("cannot unpack from multi-byte object")
        size = view.nbytes
        # A multidimensional byte buffer's len() is its leading dimension.
        # Normalize it before handing it to the stream feeder.
        packed = view.tobytes() if view.ndim != 1 else view
        unpacker = Unpacker(None, max_buffer_size=size, **kwargs)
        unpacker.feed(packed)
        unpacker._fast_stream = False
    finally:
        view.release()
    try:
        value = unpacker._unpack()
    except _py.OutOfData:
        raise ValueError("Unpack failed: incomplete input") from None
    except RecursionError:
        raise _py.StackError from None
    if unpacker._got_extradata():
        raise _py.ExtraData(value, unpacker._get_extradata())
    return value
