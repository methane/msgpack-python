"""Opt-in native Rust MessagePack backend."""

from ._rmsgpack import Packer, Unpacker, unpackb

__all__ = ["Packer", "Unpacker", "unpackb"]
