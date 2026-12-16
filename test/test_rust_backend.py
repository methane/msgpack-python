import io
import random
from array import array

import pytest

from msgpack import BufferFull, ExtraData, ExtType, OutOfData, Timestamp, fallback

rust = pytest.importorskip("msgpack._rust")


def test_feed_exact_bytes_limit_and_resume():
    stream = rust.Unpacker(max_buffer_size=4)
    stream.feed(b"\x02\x92\x01")
    assert stream.unpack() == 2
    with pytest.raises(OutOfData):
        stream.unpack()
    with pytest.raises(BufferFull):
        stream.feed(b"\x02\x03\x04")
    assert stream.tell() == 1
    stream.feed(b"\x02\x03")
    assert stream.unpack() == [1, 2]
    assert stream.unpack() == 3
    assert stream.tell() == 5


def test_skip_raises_out_of_data_and_resumes():
    stream = rust.Unpacker()
    with pytest.raises(OutOfData):
        stream.skip()
    stream.feed(b"\x92\x01")
    with pytest.raises(OutOfData):
        stream.skip()
    stream.feed(b"\x02\x2a")
    assert stream.skip() is None
    assert stream.tell() == 3
    assert stream.unpack() == 42
    assert stream.tell() == 4
    with pytest.raises(OutOfData):
        stream.skip()


def test_skip_file_eof():
    stream = rust.Unpacker(io.BytesIO(b"\x2a"), read_size=1)
    assert stream.skip() is None
    assert stream.tell() == 1
    with pytest.raises(OutOfData):
        stream.skip()


def test_feed_bytes_subclass_uses_buffer_size():
    class Payload(bytes):
        def __len__(self):
            raise AssertionError("feed should use the actual buffer size")

    stream = rust.Unpacker(max_buffer_size=1)
    with pytest.raises(BufferFull):
        stream.feed(Payload(b"\x2a\x2b"))
    stream.feed(Payload(b"\x2a"))
    assert stream.unpack() == 42


def test_unpack_zero_dimensional_buffer():
    with memoryview(b"\x2a").cast("B", shape=[]) as view:
        assert rust.unpackb(view) == 42
        stream = rust.Unpacker(max_buffer_size=1)
        stream.feed(view)
        assert stream.unpack() == 42


def test_unpack_buffer_multidimensional_and_strided():
    wire = bytearray(b"\x93\x01\x02\x03")
    with memoryview(wire).cast("B", shape=[2, 2]) as view:
        assert len(view) == 2 and view.nbytes == 4
        assert rust.unpackb(view) == [1, 2, 3]
        stream = rust.Unpacker(max_buffer_size=4)
        stream.feed(view)
        assert stream.unpack() == [1, 2, 3]
        with pytest.raises(BufferFull):
            rust.Unpacker(max_buffer_size=3).feed(view)
    wire.extend(b"!")

    with memoryview(b"\x93!\x01!\x02!\x03!")[::2] as view:
        assert rust.unpackb(view) == [1, 2, 3]
        stream = rust.Unpacker()
        stream.feed(view)
        assert stream.unpack() == [1, 2, 3]


def test_unpack_buffer_rejects_multibyte_items():
    data = array("H", [1])
    with pytest.raises(BufferError, match="multi-byte"):
        rust.unpackb(data)
    with pytest.raises(BufferError, match="multi-byte"):
        rust.Unpacker().feed(data)
    data.append(2)  # The failed calls released the temporary views.


def test_unpack_buffer_rejects_fortran_only_layout():
    np = pytest.importorskip("numpy")
    data = np.array([[0x93, 2], [1, 3]], dtype="uint8", order="F")
    with memoryview(data) as view:
        assert view.f_contiguous and not view.c_contiguous
        with pytest.raises(TypeError, match="not C-contiguous"):
            rust.unpackb(view)
        stream = rust.Unpacker()
        with pytest.raises(TypeError, match="not C-contiguous"):
            stream.feed(view)
        stream.feed(view.tobytes(order="A"))
        assert stream.unpack() == [1, 2, 3]


def _pack(backend, value, **kwargs):
    return backend.Packer(**kwargs).pack(value)


@pytest.mark.parametrize("modern", [False, True])
def test_wire_parity(modern):
    rng = random.Random(91)
    ints = [
        -(2**63),
        -32769,
        -129,
        -33,
        -32,
        -1,
        0,
        127,
        128,
        255,
        256,
        65535,
        65536,
        2**32 - 1,
        2**32,
        2**63,
        2**64 - 1,
    ]
    lengths = [0, 1, 2, 4, 8, 15, 16, 31, 32, 255, 256, 65535, 65536]
    values = ints + [None, True, False, 1.25, "すもも🍑", b"sample"]
    values += ["x" * n for n in lengths] + [b"x" * n for n in lengths]
    values += [ExtType(5, b"x" * n) for n in lengths]
    values += [Timestamp(1, 0), Timestamp(1, 123), Timestamp(-1, 0)]
    values += [{"outer": [n, "猫", {"n": n + 1}]} for n in range(32)]
    small = [None, -3, 2**48, "寿司", [], {}, True, False]
    values += [[rng.choice(small) for _ in range(rng.randrange(40))] for _ in range(120)]
    for value in values:
        encoded = _pack(rust, value, use_bin_type=modern)
        assert encoded == _pack(fallback, value, use_bin_type=modern)
        if modern:
            assert rust.unpackb(encoded) == fallback.unpackb(encoded)
        else:
            assert rust.unpackb(encoded, raw=True) == fallback.unpackb(encoded, raw=True)


def test_stream_splits_and_file_reader():
    value = {"str": "あ" * 32, "bin": b"x" * 280, "ext": ExtType(4, b"ab"), "n": 2**48}
    data = _pack(rust, value)
    # Check every split through marker bytes, lengths, and payloads.
    for split in range(len(data)):
        stream = rust.Unpacker()
        stream.feed(data[:split])
        with pytest.raises(OutOfData):
            stream.unpack()
        assert stream.tell() == 0
        stream.feed(data[split:])
        assert stream.unpack() == value
        assert stream.tell() == len(data)
    stream = rust.Unpacker(io.BytesIO(data * 2), read_size=1)
    assert list(stream) == [value, value]


def test_backend_does_not_use_python_codec(monkeypatch):
    def unused(*args, **kwargs):
        pytest.fail("native codec delegated to fallback.py")

    for cls, method in ((fallback.Packer, "pack"), (fallback.Unpacker, "unpack")):
        monkeypatch.setattr(cls, method, unused)
    monkeypatch.setattr(fallback, "unpackb", unused)
    assert rust.Packer.__module__ == "msgpack._rmsgpack"
    assert rust.Unpacker.__module__ == "msgpack._rmsgpack"
    assert not issubclass(rust.Packer, fallback.Packer)
    assert not issubclass(rust.Unpacker, fallback.Unpacker)
    value = {"x": [None, 2**64 - 1, -3, b"x", 0.75, "◆", {"dupe": True}]}
    assert rust.unpackb(_pack(rust, value)) == value
    assert rust.unpackb(_pack(rust, value), use_list=True) == value
    assert rust.unpackb(b"\xc0") is None


def test_native_hooks_reject_reentry_and_resume():
    value = ExtType(9, b"payload")

    def hook(code, body):
        with pytest.raises(RuntimeError, match="borrow"):
            unpacker.feed(b"\x2a")
        with pytest.raises(RuntimeError, match="borrow"):
            unpacker.unpack()
        return ExtType(code, body)

    unpacker = rust.Unpacker(ext_hook=hook)
    unpacker.feed(_pack(rust, value) + b"\x2a")
    assert unpacker.unpack() == value
    assert unpacker.unpack() == 42

    def default(_):
        with pytest.raises(RuntimeError, match="borrow"):
            packer.pack(42)
        return "converted"

    packer = rust.Packer(default=default)
    assert rust.unpackb(packer.pack(object())) == "converted"


def test_native_input_and_output_views_own_their_bytes():
    data = bytearray(b"\x91\x2a")
    unpacker = rust.Unpacker()
    unpacker.feed(data)
    data[:] = b"new and different"
    assert unpacker.unpack() == [42]

    packer = rust.Packer(autoreset=False)
    packer.pack(42)
    view = packer.getbuffer()
    packer.reset()
    packer.pack(1)
    assert bytes(view) == b"\x2a"
    assert packer.bytes() == b"\x01"


def test_native_packer_reinit_and_pairs():
    packer = rust.Packer(autoreset=False)
    packer.pack("discarded on explicit reinitialization")
    packer.__init__(autoreset=True)
    assert packer.bytes() == b""
    assert rust.unpackb(packer.pack_map_pairs([["x", 1], ["y", 2]])) == {"x": 1, "y": 2}


def test_native_timestamp_wire_codec(monkeypatch):
    def unused(*args, **kwargs):
        pytest.fail("native timestamp codec delegated wire handling to Python")

    monkeypatch.setattr(Timestamp, "from_bytes", unused)
    monkeypatch.setattr(Timestamp, "to_bytes", unused)
    for ts in (Timestamp(1), Timestamp(2, 3), Timestamp(-1, 999_999_999)):
        data = _pack(rust, ts)
        assert rust.unpackb(data) == ts
        assert rust.unpackb(data, timestamp=2) == ts.to_unix_nano()


def test_options_and_extra_data():
    assert rust.unpackb(b"\x81\xa1x\x01", object_pairs_hook=tuple) == (("x", 1),)
    with pytest.raises(ExtraData) as caught:
        rust.unpackb(b"\x01\x02")
    assert caught.value.unpacked == 1
    assert caught.value.extra == b"\x02"
    assert type(caught.value.extra) is bytes
    text = "\ud800"
    encoded = _pack(rust, text, unicode_errors="surrogatepass")
    assert rust.unpackb(encoded, unicode_errors="surrogatepass") == text


@pytest.mark.parametrize("chunk_size", [1, 127, 16384, 65536])
def test_stream_resumes_beyond_window(chunk_size):
    item = {"array": list(range(17_000)), "blob": b"z" * 35_000, "text": "界" * 7000}
    data = _pack(rust, item)
    unpacker = rust.Unpacker()
    baseline = rust.Unpacker()
    baseline.feed(data)
    assert baseline.unpack() == item
    for start in range(0, len(data), chunk_size):
        chunk = data[start : start + chunk_size]
        unpacker.feed(chunk)
        if start + len(chunk) < len(data):
            with pytest.raises(OutOfData):
                unpacker.unpack()
    assert unpacker.unpack() == item
    assert unpacker.tell() == baseline.tell() == len(data)
    assert list(rust.Unpacker(io.BytesIO(data), read_size=113)) == [item]


def test_offset_survives_prefix_compaction():
    first = _pack(rust, ["前", "置", "き"])
    second = _pack(rust, [42, "long text", {"end": True}])
    decoder = rust.Unpacker()
    decoder.feed(first + second[:5])
    assert decoder.unpack() == ["前", "置", "き"]
    with pytest.raises(OutOfData):
        decoder.unpack()
    with pytest.raises(ValueError, match="Cannot switch"):
        decoder.read_bytes(1)
    decoder.feed(second[5:])
    assert decoder.unpack() == [42, "long text", {"end": True}]
    assert decoder.tell() == len(first + second)


@pytest.mark.parametrize("feed_one_byte", [False, True])
def test_stream_callbacks_once(feed_one_byte):
    seen = []
    item = [ExtType(7, b"sample"), {"x": [1, 2]}, ExtType(8, b"after")]
    data = _pack(rust, item)

    def ext_hook(code, body):
        seen.append(("ext", code))
        return ExtType(code, body)

    def object_hook(obj):
        seen.append(("map", tuple(obj)))
        return obj

    if feed_one_byte:
        unpacker = rust.Unpacker(ext_hook=ext_hook, object_hook=object_hook)
        for byte in data[:-1]:
            unpacker.feed(bytes([byte]))
            with pytest.raises(OutOfData):
                unpacker.unpack()
        assert seen == []
        unpacker.feed(data[-1:])
    else:
        unpacker = rust.Unpacker(
            io.BytesIO(data), read_size=1, ext_hook=ext_hook, object_hook=object_hook
        )
    assert unpacker.unpack() == item
    assert seen == [("ext", 7), ("map", ("x",)), ("ext", 8)]
    assert unpacker.tell() == len(data)


def test_reinit_drops_partial_native_state():
    unpacker = rust.Unpacker()
    unpacker.feed(_pack(rust, [1, "pending"])[:-1])
    with pytest.raises(OutOfData):
        unpacker.unpack()
    with pytest.raises(ValueError, match="Cannot switch"):
        unpacker.read_bytes(1)
    unpacker.__init__()
    unpacker.feed(_pack(rust, {"new": None}))
    assert unpacker.unpack() == {"new": None}


def test_stream_file_read_does_not_exceed_buffer_limit():
    data = _pack(rust, b"a" * 65)
    reader = io.BytesIO(data * 2)
    unpacker = rust.Unpacker(reader, max_buffer_size=len(data), read_size=7)
    assert unpacker.unpack() == b"a" * 65
    assert reader.tell() == len(data)
    assert unpacker.unpack() == b"a" * 65
    assert unpacker.tell() == len(data) * 2


def test_failed_hook_does_not_replay_complete_item():
    calls = []

    def ext_hook(code, body):
        calls.append((code, body))
        raise RuntimeError("application callback failed")

    decoder = rust.Unpacker(ext_hook=ext_hook)
    first = _pack(rust, [ExtType(5, b"payload"), 2])
    decoder.feed(first + _pack(rust, "next item"))
    with pytest.raises(RuntimeError, match="application callback failed"):
        decoder.unpack()
    assert decoder.tell() == len(first)
    assert decoder.unpack() == "next item"
    assert calls == [(5, b"payload")]
