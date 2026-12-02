"""Windows の光学ドライブを探す。"""

from __future__ import annotations

import json
import subprocess
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class OpticalDrive:
    root: Path
    volume_name: str
    has_video_ts: bool

    @property
    def label(self) -> str:
        name = self.volume_name.strip() or "名前なし"
        mark = "DVD-Video" if self.has_video_ts else "ディスクなし、または DVD-Video 以外"
        return f"{self.root.drive}    {name}    （{mark}）"


_PS = r"""
$ErrorActionPreference = 'Stop'
$disks = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=5')
$list = foreach ($disk in $disks) {
  $root = $disk.DeviceID + '\'
  $ifo = Join-Path $root 'VIDEO_TS\VIDEO_TS.IFO'
  [pscustomobject]@{
    id = $disk.DeviceID
    name = [string]$disk.VolumeName
    dvd = [bool](Test-Path -LiteralPath $ifo)
  }
}
if ($list.Count -eq 0) { '[]' } else { $list | ConvertTo-Json -Compress }
"""


def list_optical_drives() -> list[OpticalDrive]:
    completed = subprocess.run(
        ["powershell", "-NoProfile", "-Command", _PS],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if completed.returncode != 0:
        detail = (completed.stderr or completed.stdout or "").strip()
        raise RuntimeError(detail or "光学ドライブの一覧を取れなかった。")
    raw = (completed.stdout or "").strip() or "[]"
    data = json.loads(raw)
    if isinstance(data, dict):
        data = [data]
    drives: list[OpticalDrive] = []
    for item in data:
        letter = str(item.get("id") or "").strip()
        if len(letter) < 2:
            continue
        drives.append(
            OpticalDrive(
                root=Path(letter + "\\"),
                volume_name=str(item.get("name") or ""),
                has_video_ts=bool(item.get("dvd")),
            )
        )
    return drives
