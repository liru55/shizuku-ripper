"""DVD リッピングの画面。"""

from __future__ import annotations

import queue
import threading
import tkinter as tk
from pathlib import Path
from tkinter import filedialog, messagebox, ttk

from dvdrip.drives import OpticalDrive, list_optical_drives
from dvdrip.ifo import DvdTitle, format_duration, looks_encrypted, read_titles, video_ts_dir
from dvdrip.rip import RipCancelled, output_name, rip_title


class App(tk.Tk):
    def __init__(self) -> None:
        super().__init__()
        self.title("DVD リップ")
        self.geometry("860x560")
        self.minsize(760, 480)
        self._drives: list[OpticalDrive] = []
        self._titles: list[DvdTitle] = []
        self._events: queue.Queue[tuple[str, object]] = queue.Queue()
        self._cancel = threading.Event()
        self._busy = False
        self._build()
        self.after(100, self._poll)
        self.refresh_drives()

    def _build(self) -> None:
        style = ttk.Style(self)
        if "vista" in style.theme_names():
            style.theme_use("vista")
        self.columnconfigure(0, weight=1)
        self.rowconfigure(1, weight=1)

        top = ttk.Frame(self, padding=12)
        top.grid(row=0, column=0, sticky="ew")
        top.columnconfigure(1, weight=1)
        ttk.Label(top, text="ドライブ").grid(row=0, column=0, sticky="w")
        self.drive_box = ttk.Combobox(top, state="readonly")
        self.drive_box.grid(row=0, column=1, sticky="ew", padx=(8, 8))
        self.drive_box.bind("<<ComboboxSelected>>", lambda _e: self.load_titles())
        ttk.Button(top, text="再読み込み", command=self.refresh_drives).grid(row=0, column=2)

        body = ttk.Panedwindow(self, orient=tk.HORIZONTAL)
        body.grid(row=1, column=0, sticky="nsew", padx=12)

        left = ttk.Frame(body, padding=(0, 8, 8, 0))
        right = ttk.Frame(body, padding=(8, 8, 0, 0))
        body.add(left, weight=3)
        body.add(right, weight=2)
        left.rowconfigure(1, weight=1)
        left.columnconfigure(0, weight=1)
        right.columnconfigure(1, weight=1)

        ttk.Label(left, text="タイトル").grid(row=0, column=0, sticky="w")
        self.titles = tk.Listbox(left, exportselection=False, activestyle="dotbox", font=("Yu Gothic UI", 11))
        self.titles.grid(row=1, column=0, sticky="nsew", pady=(6, 0))
        scroll = ttk.Scrollbar(left, command=self.titles.yview)
        scroll.grid(row=1, column=1, sticky="ns", pady=(6, 0))
        self.titles.configure(yscrollcommand=scroll.set)
        self.titles.bind("<<ListboxSelect>>", lambda _e: self._fill_filename())

        ttk.Label(right, text="保存先").grid(row=0, column=0, sticky="w")
        self.out_dir = tk.StringVar(value=str(Path.home() / "Videos"))
        ttk.Entry(right, textvariable=self.out_dir).grid(row=0, column=1, sticky="ew", padx=8)
        ttk.Button(right, text="参照", command=self._pick_dir).grid(row=0, column=2)

        ttk.Label(right, text="ファイル名").grid(row=1, column=0, sticky="w", pady=(10, 0))
        self.out_name = tk.StringVar()
        ttk.Entry(right, textvariable=self.out_name).grid(row=1, column=1, columnspan=2, sticky="ew", padx=(8, 0), pady=(10, 0))

        self.mode = tk.StringVar(value="copy")
        modes = ttk.LabelFrame(right, text="画質", padding=8)
        modes.grid(row=2, column=0, columnspan=3, sticky="ew", pady=(14, 0))
        ttk.Radiobutton(modes, text="そのままコピー（速い・画質そのまま）", variable=self.mode, value="copy").pack(anchor="w")
        ttk.Radiobutton(modes, text="H.264 に圧縮（遅い・容量が小さい）", variable=self.mode, value="x264").pack(anchor="w", pady=(4, 0))

        buttons = ttk.Frame(right)
        buttons.grid(row=3, column=0, columnspan=3, sticky="ew", pady=(14, 0))
        self.start_btn = ttk.Button(buttons, text="書き出す", command=self.start_rip)
        self.start_btn.pack(side="left")
        self.stop_btn = ttk.Button(buttons, text="止める", command=self.stop_rip, state="disabled")
        self.stop_btn.pack(side="left", padx=(8, 0))

        self.progress = ttk.Progressbar(right, mode="determinate", maximum=100)
        self.progress.grid(row=4, column=0, columnspan=3, sticky="ew", pady=(16, 0))
        self.status = tk.StringVar(value="ドライブを探している。")
        ttk.Label(right, textvariable=self.status, wraplength=280).grid(row=5, column=0, columnspan=3, sticky="w", pady=(8, 0))

        log_frame = ttk.Frame(self, padding=(12, 8, 12, 12))
        log_frame.grid(row=2, column=0, sticky="nsew")
        log_frame.columnconfigure(0, weight=1)
        self.log = tk.Text(log_frame, height=7, wrap="word", state="disabled", font=("Yu Gothic UI", 10))
        self.log.grid(row=0, column=0, sticky="ew")

    def _say(self, text: str) -> None:
        self.status.set(text)
        self.log.configure(state="normal")
        self.log.insert("end", text + "\n")
        self.log.see("end")
        self.log.configure(state="disabled")

    def _pick_dir(self) -> None:
        chosen = filedialog.askdirectory(initialdir=self.out_dir.get() or str(Path.home()))
        if chosen:
            self.out_dir.set(chosen)

    def refresh_drives(self) -> None:
        if self._busy:
            return
        self.status.set("ドライブを探している。")
        threading.Thread(target=self._load_drives, daemon=True).start()

    def _load_drives(self) -> None:
        try:
            drives = list_optical_drives()
        except Exception as exc:
            self._events.put(("error", str(exc)))
            return
        self._events.put(("drives", drives))

    def load_titles(self) -> None:
        if self._busy:
            return
        drive = self._current_drive()
        if drive is None:
            return
        if not drive.has_video_ts:
            self.titles.delete(0, "end")
            self._titles = []
            self._say(f"{drive.root.drive} に DVD-Video が見当たらない。ディスクを入れて再読み込みして。")
            return
        self.status.set("タイトルを読んでいる。")
        threading.Thread(target=self._load_titles, args=(drive,), daemon=True).start()

    def _load_titles(self, drive: OpticalDrive) -> None:
        try:
            titles = read_titles(video_ts_dir(drive.root))
            encrypted = looks_encrypted(video_ts_dir(drive.root))
        except Exception as exc:
            self._events.put(("error", str(exc)))
            return
        self._events.put(("titles", (drive, titles, encrypted)))

    def _current_drive(self) -> OpticalDrive | None:
        index = self.drive_box.current()
        if index < 0 or index >= len(self._drives):
            return None
        return self._drives[index]

    def _selected_title(self) -> DvdTitle | None:
        picked = self.titles.curselection()
        if not picked:
            return None
        index = picked[0]
        if index >= len(self._titles):
            return None
        return self._titles[index]

    def _fill_filename(self) -> None:
        drive = self._current_drive()
        title = self._selected_title()
        if drive and title:
            self.out_name.set(output_name(drive.volume_name, title.number))

    def start_rip(self) -> None:
        if self._busy:
            return
        drive = self._current_drive()
        title = self._selected_title()
        if drive is None or title is None:
            messagebox.showinfo("DVD リップ", "ドライブとタイトルを選んで。")
            return
        name = self.out_name.get().strip() or output_name(drive.volume_name, title.number)
        if not name.lower().endswith(".mkv"):
            name += ".mkv"
        dest = Path(self.out_dir.get()).expanduser() / name
        if dest.exists():
            ok = messagebox.askyesno("DVD リップ", f"{dest.name} はすでにある。上書きする？")
            if not ok:
                return
        self._busy = True
        self._cancel.clear()
        self.start_btn.configure(state="disabled")
        self.stop_btn.configure(state="normal")
        self.progress.configure(mode="indeterminate" if not title.duration_sec else "determinate")
        if not title.duration_sec:
            self.progress.start(12)
        else:
            self.progress["value"] = 0
        self._say(f"タイトル {title.number} を {dest} に書き出している。")
        threading.Thread(
            target=self._rip,
            args=(drive.root, title, dest, self.mode.get() == "x264"),
            daemon=True,
        ).start()

    def _rip(self, root: Path, title: DvdTitle, dest: Path, transcode: bool) -> None:
        def on_progress(ratio: float | None, text: str) -> None:
            self._events.put(("progress", (ratio, text)))

        try:
            rip_title(
                root,
                title.number,
                dest,
                duration_sec=title.duration_sec,
                transcode=transcode,
                on_progress=on_progress,
                cancel=self._cancel,
            )
        except RipCancelled as exc:
            self._events.put(("cancelled", str(exc)))
            return
        except Exception as exc:
            self._events.put(("error", str(exc)))
            return
        self._events.put(("done", str(dest)))

    def stop_rip(self) -> None:
        self._cancel.set()
        self.status.set("止めている。")

    def _poll(self) -> None:
        try:
            while True:
                kind, payload = self._events.get_nowait()
                self._apply(kind, payload)
        except queue.Empty:
            pass
        self.after(100, self._poll)

    def _apply(self, kind: str, payload: object) -> None:
        if kind == "drives":
            drives = payload
            assert isinstance(drives, list)
            self._drives = drives
            self.drive_box["values"] = [item.label for item in drives]
            if drives:
                self.drive_box.current(0)
                self.load_titles()
            else:
                self._say("光学ドライブが見つからない。")
            return
        if kind == "titles":
            drive, titles, encrypted = payload  # type: ignore[misc]
            self._titles = list(titles)
            self.titles.delete(0, "end")
            for title in self._titles:
                self.titles.insert("end", title.label)
            if self._titles:
                longest = max(self._titles, key=lambda item: item.duration_sec or 0)
                self.titles.selection_set(self._titles.index(longest))
                self._fill_filename()
                note = f"{len(self._titles)} 本。いちばん長いのはタイトル {longest.number}（{format_duration(longest.duration_sec)}）。"
                if encrypted:
                    note += " 中身は暗号化されていそう。書き出しで失敗したら libdvdcss が要る。"
                self._say(note)
            return
        if kind == "progress":
            ratio, text = payload  # type: ignore[misc]
            if isinstance(ratio, float):
                self.progress.stop()
                self.progress.configure(mode="determinate")
                self.progress["value"] = ratio * 100
            self.status.set(str(text))
            return
        if kind == "done":
            self._finish()
            self.progress["value"] = 100
            self._say(f"終わった。{payload}")
            messagebox.showinfo("DVD リップ", f"保存したよ。\n{payload}")
            return
        if kind == "cancelled":
            self._finish()
            self._say(str(payload))
            return
        if kind == "error":
            self._finish()
            self._say(str(payload))
            messagebox.showerror("DVD リップ", str(payload))

    def _finish(self) -> None:
        self._busy = False
        self.progress.stop()
        self.start_btn.configure(state="normal")
        self.stop_btn.configure(state="disabled")


def main() -> None:
    App().mainloop()
