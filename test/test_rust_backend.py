import io
import random

import pytest

from msgpack import ExtraData, ExtType, OutOfData, Timestamp, fallback

rust = pytest.importorskip("msgpack._rust")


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


def test_native_one_shot_dispatch(monkeypatch):
    class Unused:
        def __init__(self, *_args, **_kwargs):
            pytest.fail("default builtin decoding fell back to the Python stream")

    monkeypatch.setattr(rust, "Unpacker", Unused)
    value = {"x": [None, 2**64 - 1, -3, b"x", 0.75, "◆", {"dupe": True}]}
    assert rust.unpackb(_pack(rust, value)) == value
    assert rust.unpackb(b"\xc0") is None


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
