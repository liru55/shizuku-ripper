"""ffmpeg の dvdvideo でタイトルを MKV にする。"""

from __future__ import annotations

import shutil
import subprocess
import threading
from collections.abc import Callable
from pathlib import Path

CREATE_NO_WINDOW = 0x08000000

ProgressCb = Callable[[float | None, str], None]


class RipCancelled(RuntimeError):
    pass


def ffmpeg_path() -> str:
    found = shutil.which("ffmpeg")
    if not found:
        raise RuntimeError("ffmpeg が見つからない。Scoop などで入れてからもう一度開いて。")
    return found


def output_name(volume: str, title_number: int) -> str:
    base = "".join(ch if ch not in '<>:"/\\|?*' else "_" for ch in (volume or "DVD")).strip(" .")
    if not base:
        base = "DVD"
    return f"{base}_title{title_number:02d}.mkv"


def _parse_out_time(line: str) -> float | None:
    if line.startswith("out_time_ms="):
        raw = line.split("=", 1)[1].strip()
        if raw.isdigit():
            return int(raw) / 1_000_000
    if line.startswith("out_time_us="):
        raw = line.split("=", 1)[1].strip()
        if raw.isdigit():
            return int(raw) / 1_000_000
    return None


def rip_title(
    source: Path,
    title_number: int,
    destination: Path,
    *,
    duration_sec: int | None,
    transcode: bool,
    on_progress: ProgressCb,
    cancel: threading.Event,
) -> None:
    ffmpeg = ffmpeg_path()
    destination.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-y",
        "-f",
        "dvdvideo",
        "-title",
        str(title_number),
        "-i",
        str(source),
        "-map",
        "0",
        "-progress",
        "pipe:1",
        "-nostats",
    ]
    if transcode:
        cmd += [
            "-c:v",
            "libx264",
            "-crf",
            "18",
            "-preset",
            "medium",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-c:s",
            "copy",
        ]
    else:
        cmd += ["-c", "copy"]
    cmd += ["-f", "matroska", str(destination)]

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=CREATE_NO_WINDOW,
    )
    errors: list[str] = []

    def _stderr() -> None:
        assert proc.stderr is not None
        for line in proc.stderr:
            text = line.strip()
            if text:
                errors.append(text)
                if len(errors) > 40:
                    del errors[:-40]

    thread = threading.Thread(target=_stderr, daemon=True)
    thread.start()
    assert proc.stdout is not None
    try:
        for line in proc.stdout:
            if cancel.is_set():
                _kill(proc)
                raise RipCancelled("書き出しを止めた。")
            stamp = _parse_out_time(line.strip())
            if stamp is None:
                continue
            ratio = None
            if duration_sec and duration_sec > 0:
                ratio = min(1.0, stamp / duration_sec)
            on_progress(ratio, f"経過 {int(stamp // 60)}:{int(stamp % 60):02d}")
    finally:
        if cancel.is_set() and proc.poll() is None:
            _kill(proc)
        proc.wait(timeout=30)
        thread.join(timeout=2)

    if cancel.is_set():
        raise RipCancelled("書き出しを止めた。")
    if proc.returncode != 0:
        tail = "\n".join(errors[-8:]) or f"終了コード {proc.returncode}"
        if destination.exists() and destination.stat().st_size < 1024 * 1024:
            destination.unlink(missing_ok=True)
        hint = ""
        lowered = tail.lower()
        if "css" in lowered or "libdvdcss" in lowered or "copyright" in lowered:
            hint = "\n暗号化されたディスクみたい。ffmpeg と同じ場所に libdvdcss が要る。"
        raise RuntimeError(f"ffmpeg が失敗した。\n{tail}{hint}")


def _kill(proc: subprocess.Popen[str]) -> None:
    subprocess.run(
        ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
        capture_output=True,
        creationflags=CREATE_NO_WINDOW,
        check=False,
    )
