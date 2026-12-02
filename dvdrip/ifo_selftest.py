"""IFO のオフセットが合っているか、合成データで確かめる。"""

from __future__ import annotations

import struct
import tempfile
from pathlib import Path

from dvdrip.ifo import read_titles


def _be16(n: int) -> bytes:
    return struct.pack(">H", n)


def _be32(n: int) -> bytes:
    return struct.pack(">I", n)


def _bcd(n: int) -> int:
    return ((n // 10) << 4) | (n % 10)


def _sector(payload: bytes) -> bytes:
    if len(payload) > 2048:
        raise RuntimeError("セクタに収まらない")
    return payload + b"\x00" * (2048 - len(payload))


def build_fixture(root: Path) -> None:
    video = root / "VIDEO_TS"
    video.mkdir()

    pgc = bytearray(16)
    pgc[4] = _bcd(1)
    pgc[5] = _bcd(2)
    pgc[6] = _bcd(3)
    pgcit = bytearray()
    pgcit += _be16(1) + _be16(0) + _be32(15)
    pgcit += bytes(4) + _be32(16)
    pgcit += pgc

    ptt = bytearray()
    ptt += _be16(1) + _be16(0) + _be32(20)
    ptt += _be32(12)
    ptt += _be16(3)
    ptt += _be16(1) + _be16(1)

    vts = bytearray(2048)
    vts[0:12] = b"DVDVIDEO-VTS"
    vts[200:204] = _be32(1)
    vts[204:208] = _be32(2)
    (video / "VTS_01_0.IFO").write_bytes(_sector(bytes(vts)) + _sector(bytes(ptt)) + _sector(bytes(pgcit)))

    info = bytearray(12)
    info[1] = 1
    info[2:4] = _be16(3)
    info[6] = 1
    info[7] = 1
    tt = _be16(1) + _be16(0) + _be32(19) + bytes(info)
    vmgi = bytearray(2048)
    vmgi[0:12] = b"DVDVIDEO-VMG"
    vmgi[196:200] = _be32(1)
    (video / "VIDEO_TS.IFO").write_bytes(_sector(bytes(vmgi)) + _sector(tt))


def main() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        build_fixture(root)
        titles = read_titles(root / "VIDEO_TS")
        assert len(titles) == 1, titles
        title = titles[0]
        assert title.number == 1
        assert title.chapters == 3, title
        assert title.duration_sec == 1 * 3600 + 2 * 60 + 3, title.duration_sec
    print("ifo selftest ok")


if __name__ == "__main__":
    main()
