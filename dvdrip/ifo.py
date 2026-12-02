"""VIDEO_TS の IFO からタイトル一覧を読む。

数値はディスク上ではビッグエンディアン。配置は libdvdread の vmgi_mat / tt_srpt / vtsi に合わせている。
"""

from __future__ import annotations

import struct
from dataclasses import dataclass
from pathlib import Path


SECTOR = 2048
VMGI_TT_SRPT = 196
VTSI_PTT_SRPT = 200
VTSI_PGCIT = 204
TITLE_INFO_SIZE = 12


@dataclass(frozen=True)
class DvdTitle:
    number: int
    vts: int
    vts_title: int
    chapters: int
    angles: int
    duration_sec: int | None

    @property
    def label(self) -> str:
        length = format_duration(self.duration_sec) if self.duration_sec else "時間不明"
        angle = f"  /  アングル {self.angles}" if self.angles > 1 else ""
        return f"タイトル {self.number}    {length}    {self.chapters} チャプター{angle}"


def format_duration(seconds: int | None) -> str:
    if seconds is None:
        return "不明"
    seconds = max(0, int(seconds))
    h, rem = divmod(seconds, 3600)
    m, s = divmod(rem, 60)
    if h:
        return f"{h}:{m:02d}:{s:02d}"
    return f"{m}:{s:02d}"


def _u16(buf: bytes, off: int) -> int:
    return struct.unpack_from(">H", buf, off)[0]


def _u32(buf: bytes, off: int) -> int:
    return struct.unpack_from(">I", buf, off)[0]


def _bcd_time(raw: bytes) -> int:
    def bcd(b: int) -> int:
        return ((b >> 4) & 0x0F) * 10 + (b & 0x0F)

    return bcd(raw[0]) * 3600 + bcd(raw[1]) * 60 + bcd(raw[2])


def _read_file(path: Path) -> bytes:
    try:
        return path.read_bytes()
    except OSError as exc:
        raise RuntimeError(f"{path.name} を読めなかった: {exc}") from exc


def _pgc_duration(vts: bytes, pgcit_sector: int, pgcn: int) -> int | None:
    if pgcit_sector <= 0 or pgcn <= 0:
        return None
    base = pgcit_sector * SECTOR
    if base + 8 > len(vts):
        return None
    count = _u16(vts, base)
    if pgcn > count:
        return None
    entry = base + 8 + (pgcn - 1) * 8
    if entry + 8 > len(vts):
        return None
    pgc_off = _u32(vts, entry + 4)
    pgc = base + pgc_off
    if pgc + 8 > len(vts):
        return None
    return _bcd_time(vts[pgc + 4 : pgc + 8])


def _first_pgc(vts: bytes, ptt_sector: int, vts_ttn: int) -> int | None:
    if ptt_sector <= 0 or vts_ttn <= 0:
        return None
    base = ptt_sector * SECTOR
    if base + 8 > len(vts):
        return None
    count = _u16(vts, base)
    if vts_ttn > count:
        return None
    rel = _u32(vts, base + 8 + (vts_ttn - 1) * 4)
    ttu = base + rel
    if ttu + 6 > len(vts):
        return None
    nr = _u16(vts, ttu)
    if nr <= 0 or ttu + 2 + 4 > len(vts):
        return None
    return _u16(vts, ttu + 2)


def read_titles(video_ts: Path) -> list[DvdTitle]:
    ifo_path = video_ts / "VIDEO_TS.IFO"
    if not ifo_path.is_file():
        bup = video_ts / "VIDEO_TS.BUP"
        ifo_path = bup if bup.is_file() else ifo_path
    vmgi = _read_file(ifo_path)
    if len(vmgi) < 200 or not vmgi.startswith(b"DVDVIDEO-VMG"):
        raise RuntimeError("VIDEO_TS.IFO が DVD-Video の管理情報じゃなかった。")

    tt_sector = _u32(vmgi, VMGI_TT_SRPT)
    tt_off = tt_sector * SECTOR
    if tt_off + 8 > len(vmgi):
        raise RuntimeError("タイトル一覧の位置が IFO の外を指している。")
    count = _u16(vmgi, tt_off)
    titles: list[DvdTitle] = []
    vts_cache: dict[int, bytes] = {}

    for index in range(count):
        pos = tt_off + 8 + index * TITLE_INFO_SIZE
        if pos + TITLE_INFO_SIZE > len(vmgi):
            break
        info = vmgi[pos : pos + TITLE_INFO_SIZE]
        angles = info[1]
        chapters = _u16(info, 2)
        vts = info[6]
        vts_ttn = info[7]
        if vts == 0:
            continue
        number = index + 1
        duration = None
        if vts not in vts_cache:
            vts_path = video_ts / f"VTS_{vts:02d}_0.IFO"
            if not vts_path.is_file():
                vts_path = video_ts / f"VTS_{vts:02d}_0.BUP"
            vts_cache[vts] = _read_file(vts_path) if vts_path.is_file() else b""
        blob = vts_cache[vts]
        if len(blob) > VTSI_PGCIT + 4 and blob.startswith(b"DVDVIDEO-VTS"):
            ptt = _u32(blob, VTSI_PTT_SRPT)
            pgcit = _u32(blob, VTSI_PGCIT)
            pgcn = _first_pgc(blob, ptt, vts_ttn)
            if pgcn:
                duration = _pgc_duration(blob, pgcit, pgcn)
        titles.append(
            DvdTitle(
                number=number,
                vts=vts,
                vts_title=vts_ttn,
                chapters=chapters,
                angles=angles,
                duration_sec=duration,
            )
        )
    if not titles:
        raise RuntimeError("本編タイトルが見つからなかった。")
    return titles


def video_ts_dir(drive_root: Path) -> Path:
    return drive_root / "VIDEO_TS"


def looks_encrypted(video_ts: Path) -> bool | None:
    """VOB の先頭が MPEG パックでなければ暗号化されていそう、とみなす。判定できないときは None。"""
    candidates = sorted(video_ts.glob("VTS_*_[1-9].VOB"))
    if not candidates:
        return None
    path = candidates[0]
    try:
        with path.open("rb") as handle:
            chunk = handle.read(16)
    except OSError:
        return None
    if len(chunk) < 4:
        return None
    return not chunk.startswith(b"\x00\x00\x01\xba")
