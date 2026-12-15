"""Run from repo root: python -m benchmark.rust_prototype."""

from io import BytesIO
from statistics import median
from timeit import repeat

from msgpack import _cmsgpack, _rust, fallback


def main():
    fixtures = {
        "small": {"id": 42, "name": "hello", "flags": [True, False, None], "data": b"payload"},
        "records": [
            {"id": i, "name": f"東京 {i}", "points": [i, i + 1, -i], "active": bool(i % 2)}
            for i in range(256)
        ],
    }
    print("fixture/backend                 pack µs    unpack µs   stream µs")
    for name, obj in fixtures.items():
        n = 5000 if name == "small" else 500
        payload = _cmsgpack.Packer().pack(obj)
        for label, backend in [("Cython", _cmsgpack), ("Rust", _rust), ("Python", fallback)]:
            assert backend.Packer().pack(obj) == payload
            assert backend.unpackb(payload) == obj
            pack = backend.Packer().pack

            def measure(f):
                return median(repeat(f, number=n, repeat=5)) * 1_000_000 / n

            p = measure(lambda: pack(obj))
            u = measure(lambda: backend.unpackb(payload))
            s = measure(lambda: list(backend.Unpacker(BytesIO(payload))))
            print(f"{name + '/' + label:25s} {p:12.2f} {u:12.2f} {s:12.2f}")


if __name__ == "__main__":
    main()
