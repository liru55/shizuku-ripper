mod bd;
mod cd;
mod drives;
mod ifo;
mod rip;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

use bd::BdPlaylist;
use cd::CdTrack;
use drives::{Media, OpticalDrive};
use eframe::egui;
use ifo::DvdTitle;

#[derive(Clone)]
enum Row {
    Dvd(DvdTitle),
    Chapter { title: u16, chapter: u16, total: u16 },
    Bd(BdPlaylist),
    BdChapter { title: BdPlaylist, chapter: u16, total: u16 },
    Cd(CdTrack),
    Data,
}

impl Row {
    fn label(&self) -> String {
        match self {
            Self::Dvd(title) => title.label(),
            Self::Chapter { title, chapter, total } => {
                format!("    タイトル {title}  チャプター {chapter:02} / {total:02}")
            }
            Self::Bd(playlist) => playlist.label(),
            Self::BdChapter { title, chapter, total } => {
                format!(
                    "    プレイリスト {:05}  チャプター {chapter:02} / {total:02}",
                    title.number
                )
            }
            Self::Cd(track) => track.label(),
            Self::Data => "中のファイルをフォルダにコピー".into(),
        }
    }

    fn label_main(&self) -> String {
        match self {
            Self::Dvd(title) => title.label_main(),
            Self::Bd(playlist) => playlist.label_main(),
            Self::Cd(track) => {
                let name = track.title.as_deref().unwrap_or("");
                if name.is_empty() {
                    format!("トラック {:02}", track.number)
                } else {
                    format!("トラック {:02}    {name}", track.number)
                }
            }
            _ => self.label(),
        }
    }

    fn duration_text(&self) -> Option<String> {
        match self {
            Self::Dvd(title) => Some(
                title
                    .duration_sec
                    .map(ifo::format_duration)
                    .unwrap_or_else(|| "時間不明".to_string()),
            ),
            Self::Bd(playlist) => Some(
                playlist
                    .duration_sec
                    .map(ifo::format_duration)
                    .unwrap_or_else(|| "時間不明".to_string()),
            ),
            Self::Cd(track) => Some(cd::format_mmss(track.duration_sec)),
            _ => None,
        }
    }
}

fn with_bd_chapters(playlists: Vec<BdPlaylist>) -> Vec<Row> {
    let mut rows = Vec::new();
    for playlist in playlists {
        let total = playlist.chapters();
        let title = playlist.clone();
        rows.push(Row::Bd(playlist));
        for chapter in 1..=total {
            rows.push(Row::BdChapter {
                title: title.clone(),
                chapter,
                total,
            });
        }
    }
    rows
}

fn with_chapters(titles: Vec<DvdTitle>) -> Vec<Row> {
    let mut rows = Vec::new();
    for title in titles {
        let total = title.chapters.max(1);
        let number = title.number;
        rows.push(Row::Dvd(title));
        for chapter in 1..=total {
            rows.push(Row::Chapter {
                title: number,
                chapter,
                total,
            });
        }
    }
    rows
}

enum Event {
    Drives(Result<Vec<OpticalDrive>, String>),
    Titles {
        id: usize,
        result: Result<(Vec<DvdTitle>, bool), String>,
    },
    BdTitles {
        id: usize,
        result: Result<(Vec<BdPlaylist>, bool), String>,
    },
    Progress(Option<f32>, String),
    Finished(Result<PathBuf, String>),
}

struct App {
    drives: Vec<OpticalDrive>,
    drive_index: usize,
    titles: Vec<Row>,
    title_index: Option<usize>,
    picked: BTreeSet<usize>,
    out_dir: String,
    out_name: String,
    transcode: bool,
    cd_upconvert: rip::CdUpconvert,
    status: String,
    log: String,
    progress: f32,
    busy: bool,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Event>,
    tx: mpsc::Sender<Event>,
    scan_id: usize,
    bulk_open: bool,
    bulk_text: String,
    bulk_album: String,
    bulk_artist: String,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            drives: Vec::new(),
            drive_index: 0,
            titles: Vec::new(),
            title_index: None,
            picked: BTreeSet::new(),
            out_dir: dirs_videos(),
            out_name: String::new(),
            transcode: false,
            cd_upconvert: rip::CdUpconvert::Off,
            status: "ドライブを探している。".into(),
            log: String::new(),
            progress: 0.0,
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
            tx,
            scan_id: 0,
            bulk_open: false,
            bulk_text: String::new(),
            bulk_album: String::new(),
            bulk_artist: String::new(),
        };
        app.say_only_status();
        app.spawn_drives();
        app
    }

    fn say(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.status = text.clone();
        self.log.push_str(&text);
        self.log.push('\n');
    }

    fn say_only_status(&mut self) {}

    fn spawn_drives(&mut self) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Event::Drives(drives::list_optical_drives()));
        });
    }

    fn open_folder(&mut self) {
        let Some(picked) = rfd::FileDialog::new().pick_folder() else {
            return;
        };
        let Some(drive) = detect_disc_folder(&picked) else {
            self.say(
                "そのフォルダに VIDEO_TS も BDMV も見つからなかった。ディスクのルートか、VIDEO_TS / BDMV フォルダを選んで。",
            );
            return;
        };
        self.drives.push(drive);
        self.drive_index = self.drives.len() - 1;
        self.spawn_titles();
    }

    fn spawn_titles(&mut self) {
        let Some(drive) = self.drives.get(self.drive_index).cloned() else {
            return;
        };
        if drive.root.as_os_str().is_empty() {
            self.titles.clear();
            self.focus(None);
            self.say("光学ドライブは見えているけど、ドライブレターが付いていない。ディスクを入れ直して再読み込みして。");
            return;
        }
        match drive.media {
            Media::Empty => {
                self.titles.clear();
                self.focus(None);
                self.say(format!(
                    "{} は空みたい。ディスクを入れて再読み込みして。",
                    drive.root.display()
                ));
                return;
            }
            Media::AudioCd => {
                self.titles = drive.tracks.iter().cloned().map(Row::Cd).collect();
                self.focus(if self.titles.is_empty() { None } else { Some(0) });
                for line in &drive.cd_log {
                    self.log.push_str(line);
                    self.log.push('\n');
                }
                let mut note = format!("音楽CD。{} 曲ある。", drive.tracks.len());
                if let Some(source) = &drive.cd_note {
                    note.push_str(&format!(" {source}。"));
                } else if drive.tracks.iter().all(|track| track.title.is_none()) {
                    note.push_str(" 曲名は見つからなかった。");
                }
                self.say(note);
                return;
            }
            Media::Data => {
                self.titles = vec![Row::Data];
                self.focus(Some(0));
                self.say("データCD。選んで書き出すと、中のファイルをフォルダにコピーする。");
                return;
            }
            Media::Bluray => {
                self.scan_id += 1;
                let id = self.scan_id;
                self.status = "プレイリストを読んでいる。".into();
                let tx = self.tx.clone();
                let root = drive.root.clone();
                thread::spawn(move || {
                    let bdmv = bd::bdmv_dir(&root);
                    let result = bd::read_playlists(&bdmv)
                        .map(|playlists| (playlists, bd::has_aacs(&root)));
                    let _ = tx.send(Event::BdTitles { id, result });
                });
                return;
            }
            Media::Dvd => {}
        }
        self.scan_id += 1;
        let id = self.scan_id;
        self.status = "タイトルを読んでいる。".into();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let video = ifo::video_ts_dir(&drive.root);
            let result = ifo::read_titles(&video).map(|titles| {
                let dll = rip::css_directory().is_some();
                (titles, dll)
            });
            let _ = tx.send(Event::Titles { id, result });
        });
    }

    fn focus(&mut self, index: Option<usize>) {
        self.title_index = index;
        self.picked.clear();
        if let Some(index) = index {
            self.picked.insert(index);
        }
        self.fill_name();
    }

    fn toggle_pick(&mut self, index: usize, ctrl: bool, shift: bool) {
        if shift {
            let anchor = self.title_index.unwrap_or(index);
            let (start, end) = if anchor <= index {
                (anchor, index)
            } else {
                (index, anchor)
            };
            if !ctrl {
                self.picked.clear();
            }
            for item in start..=end {
                self.picked.insert(item);
            }
        } else if ctrl {
            if !self.picked.insert(index) {
                self.picked.remove(&index);
            }
        } else {
            self.picked.clear();
            self.picked.insert(index);
        }
        self.title_index = Some(index);
        self.fill_name();
    }

    fn open_bulk(&mut self) {
        if let Some(drive) = self.drives.get(self.drive_index) {
            self.bulk_text = drive
                .tracks
                .iter()
                .map(|track| track.title.clone().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            self.bulk_album = drive
                .tracks
                .first()
                .and_then(|track| track.album.clone())
                .unwrap_or_default();
            self.bulk_artist = drive
                .tracks
                .first()
                .and_then(|track| track.artist.clone())
                .unwrap_or_default();
        }
        self.bulk_open = true;
    }

    fn apply_bulk_titles(&mut self) {
        let album = self.bulk_album.trim().to_string();
        let artist = self.bulk_artist.trim().to_string();
        let lines: Vec<String> = self.bulk_text.lines().map(str::to_string).collect();
        let mut changed = 0usize;
        let tracks = {
            let Some(drive) = self.drives.get_mut(self.drive_index) else {
                return;
            };
            if drive.media != Media::AudioCd {
                return;
            }
            for (index, track) in drive.tracks.iter_mut().enumerate() {
                if let Some(line) = lines.get(index) {
                    let (title, line_artist) = parse_bulk_line(line);
                    if !title.is_empty() {
                        track.title = Some(title);
                        changed += 1;
                    }
                    if let Some(line_artist) = line_artist {
                        track.artist = Some(line_artist);
                    }
                }
                if !album.is_empty() {
                    track.album = Some(album.clone());
                }
                if !artist.is_empty() && track.artist.is_none() {
                    track.artist = Some(artist.clone());
                }
            }
            if changed > 0 && drive.cd_note.is_none() {
                drive.cd_note = Some("手入力で曲名を設定".to_string());
            }
            drive.tracks.clone()
        };
        self.titles = tracks.into_iter().map(Row::Cd).collect();
        self.fill_name();
        self.bulk_open = false;
        self.say(format!(
            "曲名をまとめて反映した。{changed} 曲分。ファイル名とタグにも使う。"
        ));
    }

    /// 一括入力の内容を、フォルダ内の既存ファイルへタグ＋ファイル名として付ける。
    fn start_folder_tagging(&mut self) {
        if self.busy {
            return;
        }
        self.apply_bulk_titles();
        let Some(drive) = self.drives.get(self.drive_index).cloned() else {
            return;
        };
        if drive.media != Media::AudioCd {
            return;
        }
        let Some(dir) = rfd::FileDialog::new().pick_folder() else {
            return;
        };
        let mut files: Vec<PathBuf> = match std::fs::read_dir(&dir) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| {
                                ["flac", "mp3", "m4a", "wav", "ogg", "opus", "aif", "aiff"]
                                    .contains(&ext.to_ascii_lowercase().as_str())
                            })
                            .unwrap_or(false)
                })
                .collect(),
            Err(err) => {
                self.say(format!("フォルダを読めなかった: {err}"));
                return;
            }
        };
        files.sort_by_key(|path| {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            (number_in_name(&name), name)
        });
        if files.is_empty() {
            self.say("そのフォルダに音声ファイルが無かった。");
            return;
        }
        let total = drive.tracks.len();
        let pair_count = files.len().min(total);
        let pairs: Vec<(PathBuf, CdTrack)> = files
            .into_iter()
            .zip(drive.tracks.iter().cloned())
            .collect();
        let volume = drive.volume_name.clone();
        self.busy = true;
        self.progress = 0.0;
        self.cancel.store(false, Ordering::Relaxed);
        let tx = self.tx.clone();
        let cancel = self.cancel.clone();
        thread::spawn(move || {
            let result = tag_files(&dir, &volume, pairs, total, &tx, &cancel);
            let _ = tx.send(Event::Finished(result));
        });
        self.say(format!(
            "{pair_count} 件のファイルにタイトルを付けている。終わったら知らせる。"
        ));
    }

    fn fill_name(&mut self) {
        let Some(drive) = self.drives.get(self.drive_index) else {
            return;
        };
        let volume = drive.volume_name.clone();
        let Some(index) = self.title_index else {
            return;
        };
        let Some(title) = self.titles.get(index).cloned() else {
            return;
        };
        if self.picked.len() > 1 {
            self.out_name = "複数選択中は1本ごとのファイル名".into();
            return;
        }
        self.out_name = match title {
            Row::Bd(playlist) => rip::bd_output_name(&volume, playlist.number, "mkv"),
            Row::BdChapter { title, chapter, .. } => {
                bd_chapter_file(std::path::Path::new(""), &volume, title.number, chapter)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("pl{:05}_c{chapter:02}.mkv", title.number))
            }
            Row::Dvd(title) => rip::output_name(&volume, title.number, "mkv"),
            Row::Chapter { title, chapter, .. } => {
                chapter_file(std::path::Path::new(""), &volume, title, chapter)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("title{title:02}_c{chapter:02}.mkv"))
            }
            Row::Cd(track) => cd_filename(&volume, &track),
            Row::Data => {
                if volume.trim().is_empty() {
                    "CD".to_string()
                } else {
                    volume.trim().to_string()
                }
            }
        };
    }

    fn start_rip(&mut self) {
        if self.busy {
            return;
        }
        let Some(drive) = self.drives.get(self.drive_index).cloned() else {
            self.say("ドライブを選んで。");
            return;
        };
        let indexes: Vec<usize> = if self.picked.is_empty() {
            self.title_index.into_iter().collect()
        } else {
            self.picked.iter().copied().collect()
        };
        let rows: Vec<Row> = indexes
            .into_iter()
            .filter_map(|index| self.titles.get(index).cloned())
            .collect();
        if rows.is_empty() {
            self.say("トラックを選んで。Ctrl で複数、Shift で範囲を選べる。");
            return;
        }
        let single_name = if rows.len() == 1 {
            self.out_name.trim().to_string()
        } else {
            String::new()
        };
        self.busy = true;
        self.progress = 0.0;
        self.cancel.store(false, Ordering::Relaxed);
        self.say(format!("{} 本を書き出している。", rows.len()));
        let tx = self.tx.clone();
        let cancel = self.cancel.clone();
        let transcode = self.transcode;
        let upconvert = self.cd_upconvert;
        let out_dir = PathBuf::from(&self.out_dir);
        thread::spawn(move || {
            let result = rip_selected(&drive, &out_dir, &single_name, transcode, upconvert, &rows, &tx, &cancel);
            let _ = tx.send(Event::Finished(result));
        });
    }

    fn start_all_chapters(&mut self) {
        if self.busy {
            return;
        }
        let Some(drive) = self.drives.get(self.drive_index).cloned() else {
            self.say("ドライブを選んで。");
            return;
        };
        let out_dir = PathBuf::from(&self.out_dir);
        let transcode = self.transcode;
        let volume = drive.volume_name.clone();
        match drive.media {
            Media::Dvd => {
                let titles: Vec<ifo::DvdTitle> = self
                    .titles
                    .iter()
                    .filter_map(|row| match row {
                        Row::Dvd(title) => Some(title.clone()),
                        _ => None,
                    })
                    .collect();
                if titles.is_empty() {
                    self.say("タイトルを読み込んでからにして。");
                    return;
                }
                let jobs: Vec<(u16, u16)> = titles
                    .iter()
                    .flat_map(|title| {
                        let count = title.chapters.max(1);
                        (1..=count).map(move |chapter| (title.number, chapter))
                    })
                    .collect();
                self.busy = true;
                self.progress = 0.0;
                self.cancel.store(false, Ordering::Relaxed);
                self.say(format!("チャプター {} 個を分けて書き出す。", jobs.len()));
                let tx = self.tx.clone();
                let cancel = self.cancel.clone();
                let root = drive.root.clone();
                thread::spawn(move || {
                    let result = rip_chapters(&root, &volume, &out_dir, transcode, &jobs, &tx, &cancel);
                    let _ = tx.send(Event::Finished(result));
                });
            }
            Media::Bluray => {
                let playlists: Vec<BdPlaylist> = self
                    .titles
                    .iter()
                    .filter_map(|row| match row {
                        Row::Bd(playlist) => Some(playlist.clone()),
                        _ => None,
                    })
                    .collect();
                if playlists.is_empty() {
                    self.say("プレイリストを読み込んでからにして。");
                    return;
                }
                let jobs: Vec<(BdPlaylist, u16)> = playlists
                    .iter()
                    .flat_map(|playlist| {
                        let count = playlist.chapters();
                        let title = playlist.clone();
                        (1..=count).map(move |chapter| (title.clone(), chapter))
                    })
                    .collect();
                self.busy = true;
                self.progress = 0.0;
                self.cancel.store(false, Ordering::Relaxed);
                self.say(format!("チャプター {} 個を分けて書き出す。", jobs.len()));
                let tx = self.tx.clone();
                let cancel = self.cancel.clone();
                let root = drive.root.clone();
                thread::spawn(move || {
                    let result =
                        rip_bd_chapters(&root, &volume, &out_dir, transcode, &jobs, &tx, &cancel);
                    let _ = tx.send(Event::Finished(result));
                });
            }
            Media::AudioCd => {
                let tracks: Vec<cd::CdTrack> = self
                    .titles
                    .iter()
                    .filter_map(|row| match row {
                        Row::Cd(track) => Some(track.clone()),
                        _ => None,
                    })
                    .collect();
                if tracks.is_empty() {
                    self.say("トラックを読み込んでからにして。");
                    return;
                }
                self.busy = true;
                self.progress = 0.0;
                self.cancel.store(false, Ordering::Relaxed);
                self.say(format!("トラック {} 曲を書き出す。", tracks.len()));
                let tx = self.tx.clone();
                let cancel = self.cancel.clone();
                let upconvert = self.cd_upconvert;
                let letter = drive.root.to_string_lossy().chars().take(2).collect::<String>();
                thread::spawn(move || {
                    let result = rip_all_tracks(&letter, &volume, &out_dir, transcode, upconvert, &tracks, &tx, &cancel);
                    let _ = tx.send(Event::Finished(result));
                });
            }
            Media::Data | Media::Empty => {
                self.say("チャプターがあるのは DVD と Blu-ray と音楽CD。")
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Drives(Ok(drives)) => {
                    self.drives = drives;
                    self.drive_index = 0;
                    if self.drives.is_empty() {
                        self.say("光学ドライブが見つからない。");
                    } else {
                        self.spawn_titles();
                    }
                }
                Event::Drives(Err(err)) => self.say(err),
                Event::Titles { id, result } => {
                    if id != self.scan_id {
                        continue;
                    }
                    match result {
                        Ok((titles, dll)) => {
                            let longest = titles.iter().enumerate().max_by_key(|(_, title)| {
                                title.duration_sec.unwrap_or(0)
                            }).map(|(index, title)| (index, title.number, title.duration_sec));
                            let longest_number = longest.map(|(_, number, _)| number);
                            self.titles = with_chapters(titles);
                            let focus = longest_number.and_then(|number| {
                                self.titles.iter().position(|row| match row {
                                    Row::Chapter {
                                        title, chapter, ..
                                    } if *title == number && *chapter == 1 => true,
                                    _ => false,
                                })
                            });
                            self.focus(focus);
                            if let Some((_, number, duration)) = longest {
                                let mut note = format!(
                                    "{} 本。チャプターを1本ずつ選んで書き出せる。いちばん長いのはタイトル {}（{}）。",
                                    self.titles.iter().filter(|row| matches!(row, Row::Dvd(_))).count(),
                                    number,
                                    duration
                                        .map(ifo::format_duration)
                                        .unwrap_or_else(|| "時間不明".into())
                                );
                                if dll {
                                    note.push_str(" 保護のかかったディスクは libdvdcss で読む。");
                                } else {
                                    note.push_str(" libdvdcss-2.dll が見つからない。保護されたディスクは読めない。");
                                }
                                self.say(note);
                            }
                        }
                        Err(err) => self.say(err),
                    }
                }
                Event::BdTitles { id, result } => {
                    if id != self.scan_id {
                        continue;
                    }
                    match result {
                        Ok((playlists, aacs)) => {
                            let longest = playlists
                                .iter()
                                .max_by_key(|pl| pl.duration_sec.unwrap_or(0))
                                .map(|pl| (pl.number, pl.duration_sec));
                            let count = playlists.len();
                            self.titles = with_bd_chapters(playlists);
                            let focus = longest.and_then(|(number, _)| {
                                self.titles.iter().position(|row| match row {
                                    Row::BdChapter { title, chapter, .. }
                                        if title.number == number && *chapter == 1 =>
                                    {
                                        true
                                    }
                                    _ => false,
                                })
                            });
                            self.focus(focus);
                            let mut note = format!(
                                "Blu-ray。プレイリスト {} 本。チャプターを1本ずつ選んで書き出せる。",
                                count
                            );
                            if let Some((number, duration)) = longest {
                                note.push_str(&format!(
                                    "いちばん長いのはプレイリスト {:05}（{}）。",
                                    number,
                                    duration
                                        .map(ifo::format_duration)
                                        .unwrap_or_else(|| "時間不明".into())
                                ));
                            }
                            if aacs {
                                note.push_str(
                                    " AACS で保護されているディスク。libaacs で読める場合だけ取り込める。",
                                );
                            } else {
                                note.push_str(" 保護は検出されなかった。");
                            }
                            self.say(note);
                        }
                        Err(err) => self.say(err),
                    }
                }
                Event::Progress(ratio, text) => {
                    if let Some(ratio) = ratio {
                        self.progress = ratio;
                    }
                    self.status = text;
                }
                Event::Finished(result) => {
                    self.busy = false;
                    match result {
                        Ok(path) => {
                            self.progress = 1.0;
                            self.say(format!("終わった。{}", path.display()));
                        }
                        Err(err) => self.say(err),
                    }
                }
            }
        }
        if self.busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);

        // F12: アプリ自身の描画を BMP で保存する (表示確認用)
        if ctx.input(|input| input.key_pressed(egui::Key::F12)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                egui::UserData::default(),
            ));
        }
        let shot = ctx.input(|input| {
            input.events.iter().find_map(|event| {
                if let egui::Event::Screenshot { image, .. } = event {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(image) = shot {
            let dir = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|parent| parent.to_path_buf()))
                .unwrap_or_else(|| PathBuf::from("."));
            let path = dir.join("selfshot.bmp");
            match save_bmp(&path, &image) {
                Ok(()) => self.say(format!("自己スクショを保存した: {}", path.display())),
                Err(err) => self.say(format!("自己スクショの保存に失敗した: {err}")),
            }
        }

        // ---------- ヘッダー ----------
        egui::TopBottomPanel::top("header")
            .exact_height(66.0)
            .frame(egui::Frame::new())
            .show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                let painter = ui.painter_at(rect);
                // 横グラデーション (濃紺 -> ピンク寄り)
                let strips = 32;
                for i in 0..strips {
                    let t0 = i as f32 / strips as f32;
                    let t1 = (i + 1) as f32 / strips as f32;
                    let color = lerp_color(DEEP, egui::Color32::from_rgb(0x2a, 0x0f, 0x26), t0);
                    let strip = egui::Rect::from_min_max(
                        egui::pos2(
                            rect.left() + rect.width() * t0,
                            rect.top(),
                        ),
                        egui::pos2(rect.left() + rect.width() * t1 + 1.0, rect.bottom()),
                    );
                    painter.rect_filled(strip, 0.0, color);
                }
                // 下端のレース風ドット
                let mut x = rect.left() + 8.0;
                let mut pink_dot = true;
                while x < rect.right() - 4.0 {
                    painter.circle_filled(
                        egui::pos2(x, rect.bottom() - 4.0),
                        1.6,
                        if pink_dot { PINK } else { CYAN },
                    );
                    pink_dot = !pink_dot;
                    x += 14.0;
                }
                painter.line_segment(
                    [
                        egui::pos2(rect.left(), rect.bottom() - 0.5),
                        egui::pos2(rect.right(), rect.bottom() - 0.5),
                    ],
                    egui::Stroke::new(1.0_f32, CYAN.gamma_multiply(0.5)),
                );

                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.add_space(9.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("♡").size(24.0).strong().color(PINK));
                            ui.label(
                                egui::RichText::new("しずくリッパー")
                                    .size(23.0)
                                    .strong()
                                    .color(egui::Color32::from_rgb(0xf5, 0xfb, 0xff)),
                            );
                        });
                        ui.label(
                            egui::RichText::new("DVD ・ Blu-ray ・ CD を、かわいく取り込む")
                                .size(11.5)
                                .color(CYAN),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(14.0);
                        if let Some(drive) = self.drives.get(self.drive_index) {
                            let badge = match drive.media {
                                Media::Dvd => "DVD-Video",
                                Media::Bluray => "Blu-ray",
                                Media::AudioCd => "音楽CD",
                                Media::Data => "データ",
                                Media::Empty => "ディスクなし",
                            };
                            let label = egui::RichText::new(format!(" {badge} "))
                                .size(12.5)
                                .strong()
                                .color(DEEP);
                            ui.add(
                                egui::Button::new(label)
                                    .fill(CYAN)
                                    .corner_radius(10)
                                    .sense(egui::Sense::hover()),
                            );
                        }
                    });
                });
            });

        // ---------- ステータスバー ----------
        egui::TopBottomPanel::bottom("statusbar")
            .exact_height(40.0)
            .frame(
                egui::Frame::new()
                    .fill(PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, CYAN.gamma_multiply(0.35))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(10.0);
                    let dot_color = if self.busy { PINK } else { CYAN };
                    let (dot_rect, _) = ui
                        .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot_rect.center(), 4.5, dot_color);
                    ui.label(
                        egui::RichText::new(&self.status)
                            .size(13.0)
                            .color(egui::Color32::from_rgb(0xe8, 0xf6, 0xff)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(format!("{}%", (self.progress * 100.0) as i32))
                                .size(12.5)
                                .color(PINK),
                        );
                        let (bar_rect, _) = ui.allocate_exact_size(
                            egui::vec2(200.0, 10.0),
                            egui::Sense::hover(),
                        );
                        let painter = ui.painter_at(bar_rect);
                        painter.rect_filled(bar_rect, 5.0, CARD);
                        if self.progress > 0.0 {
                            let filled = egui::Rect::from_min_max(
                                bar_rect.min,
                                egui::pos2(
                                    bar_rect.left() + bar_rect.width() * self.progress.min(1.0),
                                    bar_rect.bottom(),
                                ),
                            );
                            painter.rect_filled(filled, 5.0, PINK);
                        }
                    });
                });
            });

        // ---------- サイドバー ----------
        egui::SidePanel::left("side")
            .exact_width(318.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(DEEP)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                card(ui, "ドライブ", |ui| {
                    let labels: Vec<String> =
                        self.drives.iter().map(OpticalDrive::label).collect();
                    // ボタン表示は短くする。長いラベルをそのまま出すと、コンボボックスの
                    // 最小幅がラベル幅まで膨らみ、サイドバー全体を引き伸ばしてしまう。
                    let selected = self
                        .drives
                        .get(self.drive_index)
                        .map(|drive| {
                            let letter: String =
                                drive.root.to_string_lossy().chars().take(2).collect();
                            let name = if drive.volume_name.trim().is_empty() {
                                "名前なし"
                            } else {
                                drive.volume_name.trim()
                            };
                            let short: String = name.chars().take(14).collect();
                            let ellipsis = if name.chars().count() > 14 { "…" } else { "" };
                            format!("{letter}  {short}{ellipsis}")
                        })
                        .unwrap_or_else(|| "なし".into());
                    egui::ComboBox::from_id_salt("drive")
                        .selected_text(selected)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for (index, label) in labels.iter().enumerate() {
                                if ui
                                    .selectable_label(self.drive_index == index, label)
                                    .clicked()
                                {
                                    self.drive_index = index;
                                    self.spawn_titles();
                                }
                            }
                        });
                    ui.add_space(8.0);
                    ui.columns(2, |cols| {
                        if cols[0]
                            .add_sized(
                                [cols[0].available_width(), 30.0],
                                egui::Button::new("再読み込み"),
                            )
                            .clicked()
                            && !self.busy
                        {
                            self.status = "ドライブを探している。".into();
                            self.spawn_drives();
                        }
                        if cols[1]
                            .add_sized(
                                [cols[1].available_width(), 30.0],
                                egui::Button::new("フォルダから開く"),
                            )
                            .clicked()
                            && !self.busy
                        {
                            self.open_folder();
                        }
                    });
                });

                ui.add_space(10.0);
                card(ui, "保存先", |ui| {
                    ui.label(egui::RichText::new("フォルダ").size(12.0).color(MUTED));
                    ui.horizontal(|ui| {
                        let width = ui.available_width() - 62.0;
                        ui.add(egui::TextEdit::singleline(&mut self.out_dir).desired_width(width));
                        if ui.button("参照").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                self.out_dir = dir.display().to_string();
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("ファイル名").size(12.0).color(MUTED));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.out_name)
                            .desired_width(ui.available_width()),
                    );
                });

                ui.add_space(10.0);
                card(ui, "書き出し", |ui| {
                    let media = self.drives.get(self.drive_index).map(|drive| drive.media);
                    if media == Some(Media::AudioCd) {
                        ui.label("音楽CDはロスレス（FLAC）で書き出す。");
                        ui.add_space(4.0);
                        ui.radio_value(&mut self.cd_upconvert, rip::CdUpconvert::Off, "そのまま（44.1kHz／16bit）");
                        ui.radio_value(&mut self.cd_upconvert, rip::CdUpconvert::K88_2, "88.2kHz／24bit にアップコンバート");
                        ui.radio_value(&mut self.cd_upconvert, rip::CdUpconvert::K176_4, "176.4kHz／24bit にアップコンバート");
                        ui.label(
                            egui::RichText::new("元の音情報は増えないよ。再生機器に合わせたいときだけ使ってね。")
                                .size(11.0)
                                .color(MUTED),
                        );
                        ui.add_space(4.0);
                    } else if media != Some(Media::Data) && media != Some(Media::Empty) {
                        if ui
                            .radio_value(&mut self.transcode, false, "そのままコピー（速い・画質そのまま）")
                            .changed()
                        {
                            self.fill_name();
                        }
                        if ui
                            .radio_value(&mut self.transcode, true, "H.264 に圧縮（遅い・容量が小さい）")
                            .changed()
                        {
                            self.fill_name();
                        }
                        ui.add_space(4.0);
                    }
                    ui.add_enabled_ui(!self.busy, |ui| {
                        let main_button = egui::Button::new(
                            egui::RichText::new("♡ 選んだものを書き出す")
                                .size(15.5)
                                .strong()
                                .color(egui::Color32::from_rgb(0x2a, 0x08, 0x20)),
                        )
                        .fill(PINK)
                        .corner_radius(11);
                        if ui
                            .add_sized([ui.available_width(), 42.0], main_button)
                            .clicked()
                        {
                            self.start_rip();
                        }
                        ui.add_space(6.0);
                        let all_label = if media == Some(Media::AudioCd) {
                            "全トラックを書き出す"
                        } else {
                            "全チャプターを書き出す"
                        };
                        if ui
                            .add_sized(
                                [ui.available_width(), 32.0],
                                egui::Button::new(all_label),
                            )
                            .clicked()
                        {
                            self.start_all_chapters();
                        }
                    });
                    if self.busy {
                        ui.add_space(6.0);
                        if ui
                            .add_sized(
                                [ui.available_width(), 32.0],
                                egui::Button::new(
                                    egui::RichText::new("止める").color(PINK),
                                ),
                            )
                            .clicked()
                        {
                            self.cancel.store(true, Ordering::Relaxed);
                            self.status = "止めている。".into();
                        }
                    }
                });

                let drive = self.drives.get(self.drive_index);
                if let Some(drive) = drive {
                    if drive.media == Media::AudioCd && !drive.tracks.is_empty() {
                        let tracks = drive.tracks.clone();
                        let found = drive.cd_note.is_some();
                        let album_hint = tracks
                            .first()
                            .and_then(|track| track.album.clone())
                            .unwrap_or_else(|| drive.volume_name.clone());
                        let artist_hint = tracks
                            .first()
                            .and_then(|track| track.artist.clone())
                            .unwrap_or_default();
                        ui.add_space(10.0);
                        card(ui, "MusicBrainz", |ui| {
                            if found {
                                ui.label(
                                    egui::RichText::new("このCDは曲名が取れている。")
                                        .size(12.5)
                                        .color(MUTED),
                                );
                                ui.add_space(6.0);
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 32.0],
                                        egui::Button::new("Disc IDのページを開く"),
                                    )
                                    .clicked()
                                {
                                    if let Some(url) = cd::cdtoc_page_url(&tracks) {
                                        open_url(&url);
                                        self.say("MusicBrainzのDisc IDページを開いた。");
                                    }
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new(
                                        "MusicBrainzに無かった。登録すると次から自動で曲名が付く。先に下の「曲名をまとめて入力」で曲名を入れておくと、下書きにそのまま入る。",
                                    )
                                    .size(12.5)
                                    .color(MUTED),
                                );
                                ui.add_space(6.0);
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 34.0],
                                        egui::Button::new(
                                            egui::RichText::new("新規リリースの下書きを開く")
                                                .strong()
                                                .color(egui::Color32::from_rgb(0x2a, 0x08, 0x20)),
                                        )
                                        .fill(PINK)
                                        .corner_radius(10),
                                    )
                                    .clicked()
                                {
                                    let html =
                                        cd::seed_html(&tracks, &album_hint, &artist_hint);
                                    let path =
                                        std::env::temp_dir().join("shizuku_mb_seed.html");
                                    match std::fs::write(&path, html) {
                                        Ok(()) => {
                                            open_url(&path.display().to_string());
                                            self.say(
                                                "新規リリースの下書きを開いた。開いたページの手順どおりに進めれば登録できる。",
                                            );
                                        }
                                        Err(err) => {
                                            self.say(format!("下書きを作れなかった: {err}"));
                                        }
                                    }
                                }
                                ui.add_space(6.0);
                                if ui
                                    .add_sized(
                                        [ui.available_width(), 32.0],
                                        egui::Button::new("Disc IDを紐付ける / 登録する"),
                                    )
                                    .clicked()
                                {
                                    if let Some(url) = cd::attach_url(&tracks) {
                                        open_url(&url);
                                        self.say(
                                            "ブラウザでMusicBrainzを開いた。既存リリースへの紐付けか、新規リリース登録を進めてね。",
                                        );
                                    }
                                }
                                ui.label(
                                    egui::RichText::new(
                                        "既存のリリースに Disc ID だけ付けたいときはこちら。",
                                    )
                                    .size(11.5)
                                    .color(MUTED),
                                );
                            }
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(4.0);
                            let bulk_label = if self.bulk_open {
                                "一括入力を閉じる"
                            } else {
                                "曲名をまとめて入力"
                            };
                            if ui
                                .add_sized(
                                    [ui.available_width(), 32.0],
                                    egui::Button::new(bulk_label),
                                )
                                .clicked()
                            {
                                if self.bulk_open {
                                    self.bulk_open = false;
                                } else {
                                    self.open_bulk();
                                }
                            }
                            ui.label(
                                egui::RichText::new(
                                    "曲目リストを貼れば、全曲分を一度に反映できる。",
                                )
                                .size(11.5)
                                .color(MUTED),
                            );
                        });
                    }
                }
            });

        // ---------- メイン ----------
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(DEEP)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("タイトル").size(16.0).strong().color(PINK));
                    ui.label(
                        egui::RichText::new(format!(
                            "{} 件 / {} 件選択中",
                            self.titles.len(),
                            self.picked.len()
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new("Ctrl で複数 ・ Shift で範囲")
                                .size(11.5)
                                .color(MUTED),
                        );
                    });
                });
                ui.add_space(6.0);

                let editor_h = if self.bulk_open { 248.0 } else { 0.0 };
                let list_height = (ui.available_height() - 132.0 - editor_h).max(100.0);
                egui::Frame::new()
                    .fill(PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, CYAN.gamma_multiply(0.35)))
                    .corner_radius(12)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(list_height)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if self.titles.is_empty() {
                                    ui.add_space(18.0);
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            egui::RichText::new("♡")
                                                .size(26.0)
                                                .color(PINK),
                                        );
                                        ui.label(
                                            egui::RichText::new(
                                                "ディスクを入れるか、フォルダから開いてね",
                                            )
                                            .color(MUTED),
                                        );
                                    });
                                    ui.add_space(18.0);
                                }
                                let mut clicked = None;
                                for (index, row) in self.titles.iter().enumerate() {
                                    let selected = self.picked.contains(&index);
                                    let is_parent = matches!(
                                        row,
                                        Row::Dvd(_) | Row::Bd(_) | Row::Cd(_) | Row::Data
                                    );
                                    let height = if is_parent { 34.0 } else { 27.0 };
                                    let (rect, response) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width(), height),
                                        egui::Sense::click(),
                                    );
                                    let painter = ui.painter_at(rect);
                                    if selected {
                                        painter.rect_filled(rect, 8.0, PINK_DARK);
                                        painter.rect_stroke(
                                            rect,
                                            8.0,
                                            egui::Stroke::new(1.0_f32, PINK.gamma_multiply(0.55)),
                                            egui::StrokeKind::Inside,
                                        );
                                        painter.rect_filled(
                                            egui::Rect::from_min_max(
                                                rect.min,
                                                egui::pos2(rect.left() + 3.5, rect.bottom()),
                                            ),
                                            2.0,
                                            PINK,
                                        );
                                    } else if response.hovered() {
                                        painter.rect_filled(
                                            rect,
                                            8.0,
                                            egui::Color32::from_rgb(0x16, 0x1a, 0x36),
                                        );
                                    } else if index % 2 == 1 {
                                        painter.rect_filled(
                                            rect,
                                            8.0,
                                            egui::Color32::from_rgb(0x0b, 0x0e, 0x20),
                                        );
                                    }
                                    let text_color = if is_parent {
                                        egui::Color32::from_rgb(0xf2, 0xf9, 0xff)
                                    } else {
                                        MUTED
                                    };
                                    let font = egui::FontId::proportional(if is_parent {
                                        14.5
                                    } else {
                                        13.0
                                    });
                                    painter.text(
                                        egui::pos2(
                                            rect.left() + if is_parent { 14.0 } else { 30.0 },
                                            rect.center().y,
                                        ),
                                        egui::Align2::LEFT_CENTER,
                                        row.label_main(),
                                        font,
                                        text_color,
                                    );
                                    if let Some(duration) = row.duration_text() {
                                        painter.text(
                                            egui::pos2(rect.right() - 14.0, rect.center().y),
                                            egui::Align2::RIGHT_CENTER,
                                            duration,
                                            egui::FontId::monospace(12.5),
                                            CYAN.gamma_multiply(0.8),
                                        );
                                    }
                                    if response.clicked() {
                                        clicked = Some(index);
                                    }
                                    ui.add_space(2.0);
                                }
                                if let Some(index) = clicked {
                                    let (ctrl, shift) = ui.input(|input| {
                                        (
                                            input.modifiers.command || input.modifiers.ctrl,
                                            input.modifiers.shift,
                                        )
                                    });
                                    self.toggle_pick(index, ctrl, shift);
                                }
                            });
                    });

                if self.bulk_open {
                    ui.add_space(10.0);
                    let mut do_apply = false;
                    let mut do_close = false;
                    let mut do_folder = false;
                    egui::Frame::new()
                        .fill(PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, PINK.gamma_multiply(0.4)))
                        .corner_radius(12)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new("曲名をまとめて入力")
                                    .size(14.0)
                                    .strong()
                                    .color(PINK),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "1行に1曲ずつ。先頭の番号 (01. など) は自動で外す。空行の曲はそのまま。「曲名 - アーティスト (3:09)」の形ならアーティストと時間も読み取る。",
                                )
                                .size(11.5)
                                .color(MUTED),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("アルバム").size(12.0).color(MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.bulk_album)
                                        .desired_width(200.0),
                                );
                                ui.label(
                                    egui::RichText::new("アーティスト").size(12.0).color(MUTED),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.bulk_artist)
                                        .desired_width(180.0),
                                );
                            });
                            ui.add_space(4.0);
                            ui.add(
                                egui::TextEdit::multiline(&mut self.bulk_text)
                                    .desired_rows(7)
                                    .desired_width(f32::INFINITY)
                                    .font(egui::FontId::proportional(12.5)),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add_sized(
                                        [150.0, 32.0],
                                        egui::Button::new(
                                            egui::RichText::new("この内容で反映")
                                                .strong()
                                                .color(egui::Color32::from_rgb(0x2a, 0x08, 0x20)),
                                        )
                                        .fill(PINK)
                                        .corner_radius(10),
                                    )
                                    .clicked()
                                {
                                    do_apply = true;
                                }
                                if ui.button("閉じる").clicked() {
                                    do_close = true;
                                }
                                if ui
                                    .button("フォルダ内のファイルに付ける")
                                    .on_hover_text(
                                        "取り込み済みのファイルへ、この曲名でタグとファイル名を付ける",
                                    )
                                    .clicked()
                                {
                                    do_folder = true;
                                }
                            });
                        });
                    if do_folder {
                        self.start_folder_tagging();
                    } else if do_apply {
                        self.apply_bulk_titles();
                    } else if do_close {
                        self.bulk_open = false;
                    }
                }

                ui.add_space(10.0);
                ui.label(egui::RichText::new("ログ").size(14.0).strong().color(PINK));
                ui.add_space(4.0);
                egui::Frame::new()
                    .fill(PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, CYAN.gamma_multiply(0.35)))
                    .corner_radius(12)
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(96.0)
                            .stick_to_bottom(true)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&self.log)
                                            .font(egui::FontId::monospace(12.0))
                                            .color(MUTED),
                                    )
                                    .selectable(true),
                                );
                            });
                    });
            });
    }
}

/// ファイル名の中の最初の整数 (トラック番号の推定用)。
fn number_in_name(name: &str) -> i64 {
    let mut current = String::new();
    for ch in name.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            break;
        }
    }
    current.parse().unwrap_or(i64::MAX)
}

/// フォルダ内のファイルへ、タグ付けとリネームをまとめて行う。
fn tag_files(
    dir: &std::path::Path,
    volume: &str,
    pairs: Vec<(PathBuf, CdTrack)>,
    total: usize,
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let total_pairs = pairs.len();
    let count = total_pairs.max(1) as f32;
    for (index, (source, track)) in pairs.into_iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("タグ付けを止めた。".into());
        }
        let ext = source
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("flac")
            .to_string();
        let base = cd_filename(volume, &track);
        let named = PathBuf::from(&base).with_extension(&ext);
        let dest = dir.join(named.file_name().unwrap_or_default());
        let tags = cd_tags(&track, total);
        rip::retag_file(&source, &dest, &tags)?;
        if dest != source {
            let _ = std::fs::remove_file(&source);
        }
        let _ = tx.send(Event::Progress(
            Some(((index + 1) as f32 / count).min(1.0)),
            format!("タグ付け中 {}/{}", index + 1, total_pairs),
        ));
    }
    Ok(dir.to_path_buf())
}

/// 一括入力の行頭にある曲番号らしいものを外す ("01." "1)" "トラック3" など)。
fn strip_track_prefix(line: &str) -> String {
    let mut s = line.trim();
    for prefix in ["トラック", "Track", "track", "TRACK"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
            break;
        }
    }
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let rest = &s[digits.len()..];
        s = rest.trim_start_matches(['.', '．', ')', '）', ':', '：', '-', '、', ' ']);
    }
    s.trim().to_string()
}

/// 行末の時間表記 "(3:09)" "（3:09）" " 3:09" を外す。
fn strip_duration_suffix(text: &str) -> String {
    let s = text.trim();
    // "(m:ss)" / "（m:ss）" 形式
    for (open, close) in [('(', ')'), ('（', '）')] {
        if s.ends_with(close) {
            if let Some(start) = s.rfind(open) {
                let inner = &s[start + open.len_utf8()..s.len() - close.len_utf8()];
                if is_duration_text(inner) {
                    return s[..start].trim().to_string();
                }
            }
        }
    }
    // 末尾の " m:ss" 形式
    if let Some(space) = s.rfind(' ') {
        let tail = &s[space + 1..];
        if is_duration_text(tail) {
            return s[..space].trim().to_string();
        }
    }
    s.to_string()
}

fn is_duration_text(text: &str) -> bool {
    let Some((minutes, seconds)) = text.trim().split_once(':') else {
        return false;
    };
    !minutes.is_empty()
        && minutes.chars().all(|c| c.is_ascii_digit())
        && seconds.len() == 2
        && seconds.chars().all(|c| c.is_ascii_digit())
}

/// 一括入力の1行を (曲名, アーティスト) に分解する。
/// "1. 軍艦 - コロムビア男声合唱団 (3:09)" のような形式に対応する。
fn parse_bulk_line(line: &str) -> (String, Option<String>) {
    let body = strip_duration_suffix(&strip_track_prefix(line));
    if let Some((title, artist)) = body.split_once(" - ") {
        let artist = strip_duration_suffix(artist);
        let artist = artist.trim().to_string();
        if !artist.is_empty() {
            return (title.trim().to_string(), Some(artist));
        }
    }
    (body.trim().to_string(), None)
}

/// egui のスクリーンショットを 24bit BMP で保存する。
fn save_bmp(path: &std::path::Path, image: &egui::ColorImage) -> Result<(), String> {
    let [w, h] = image.size;
    if w == 0 || h == 0 {
        return Err("画像が空だった".into());
    }
    let row_bytes = w * 3;
    let padded_row = (row_bytes + 3) & !3;
    let data_size = padded_row * h;
    let file_size = 54 + data_size;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        let row_start = out.len();
        for x in 0..w {
            let pixel = image.pixels[y * w + x];
            out.push(pixel.b());
            out.push(pixel.g());
            out.push(pixel.r());
        }
        while out.len() - row_start < padded_row {
            out.push(0);
        }
    }
    std::fs::write(path, out).map_err(|err| err.to_string())
}

fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t) as u8 };
    egui::Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

fn card(ui: &mut egui::Ui, title: &str, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(egui::Stroke::new(1.0_f32, CYAN.gamma_multiply(0.35)))
        .corner_radius(12)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(title).size(14.5).strong().color(PINK));
            ui.add_space(6.0);
            contents(ui);
        });
}

fn open_url(target: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", target])
        .creation_flags(0x0800_0000)
        .spawn();
}

fn detect_disc_folder(picked: &std::path::Path) -> Option<OpticalDrive> {
    let name = picked
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (root, media) = if picked.join("BDMV").join("index.bdmv").is_file() {
        (picked.to_path_buf(), Media::Bluray)
    } else if picked.join("VIDEO_TS").join("VIDEO_TS.IFO").is_file() {
        (picked.to_path_buf(), Media::Dvd)
    } else if name.eq_ignore_ascii_case("BDMV") && picked.join("index.bdmv").is_file() {
        (picked.parent()?.to_path_buf(), Media::Bluray)
    } else if name.eq_ignore_ascii_case("VIDEO_TS")
        && picked.join("VIDEO_TS.IFO").is_file()
    {
        (picked.parent()?.to_path_buf(), Media::Dvd)
    } else {
        return None;
    };
    let volume = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "フォルダ".into());
    Some(OpticalDrive {
        root,
        volume_name: volume,
        model: "フォルダから".into(),
        media,
        tracks: Vec::new(),
        cd_note: None,
        cd_log: Vec::new(),
    })
}

fn dirs_videos() -> String {
    std::env::var_os("USERPROFILE")
        .map(|home| PathBuf::from(home).join("Videos").display().to_string())
        .unwrap_or_else(|| ".".into())
}

fn rip_selected(
    drive: &drives::OpticalDrive,
    out_dir: &std::path::Path,
    single_name: &str,
    transcode: bool,
    upconvert: rip::CdUpconvert,
    rows: &[Row],
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let total = rows.len().max(1) as f32;
    let letter = drive.root.to_string_lossy().chars().take(2).collect::<String>();
    let cd_image = prepare_cd_image(drive, rows, out_dir, tx, cancel)?;
    let mut last = out_dir.to_path_buf();
    for (index, row) in rows.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("書き出しを止めた。".into());
        }
        let auto = match row {
            Row::Bd(item) => rip::bd_output_name(&drive.volume_name, item.number, "mkv"),
            Row::BdChapter { title, chapter, .. } => {
                bd_chapter_file(std::path::Path::new(""), &drive.volume_name, title.number, *chapter)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("pl{:05}_c{chapter:02}.mkv", title.number))
            }
            Row::Dvd(item) => rip::output_name(&drive.volume_name, item.number, "mkv"),
            Row::Chapter { title, chapter, .. } => chapter_file(std::path::Path::new(""), &drive.volume_name, *title, *chapter)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("title{title:02}_c{chapter:02}.mkv")),
            Row::Cd(track) => cd_filename(&drive.volume_name, track),
            Row::Data => {
                if drive.volume_name.trim().is_empty() {
                    "CD".into()
                } else {
                    drive.volume_name.trim().to_string()
                }
            }
        };
        let name = if rows.len() == 1 && !single_name.is_empty() && single_name != "複数選択中は1本ごとのファイル名" {
            single_name.to_string()
        } else {
            auto
        };
        let dest = out_dir.join(name);
        last = dest.clone();
        let on_progress = |ratio: Option<f32>, text: String| {
            let done = index as f32 + ratio.unwrap_or(0.0);
            let frac = (done / total).min(1.0);
            let frac = if cd_image.is_some() { 0.9 + 0.1 * frac } else { frac };
            let _ = tx.send(Event::Progress(Some(frac), text));
        };
        match row {
            Row::Bd(item) => {
                let tags = bd_tags(&drive.volume_name, item.number, None);
                rip::rip_bd_playlist(
                    &drive.root,
                    item,
                    &dest,
                    transcode,
                    None,
                    &tags,
                    on_progress,
                    cancel.clone(),
                )?
            }
            Row::BdChapter { title, chapter, .. } => {
                let tags = bd_tags(&drive.volume_name, title.number, Some(*chapter));
                rip::rip_bd_playlist(
                    &drive.root,
                    title,
                    &dest,
                    transcode,
                    Some(*chapter),
                    &tags,
                    on_progress,
                    cancel.clone(),
                )?
            }
            Row::Dvd(item) => {
                let tags = dvd_tags(&drive.volume_name, item.number, None);
                rip::rip_title_chapters(
                    &drive.root,
                    item.number,
                    &dest,
                    item.duration_sec,
                    transcode,
                    None,
                    &tags,
                    &on_progress,
                    cancel.clone(),
                )?
            }
            Row::Chapter { title, chapter, .. } => {
                let tags = dvd_tags(&drive.volume_name, *title, Some(*chapter));
                rip::rip_title_chapters(
                    &drive.root,
                    *title,
                    &dest,
                    None,
                    transcode,
                    Some(*chapter),
                    &tags,
                    &on_progress,
                    cancel.clone(),
                )?
            }
            Row::Cd(track) => {
                let tags = cd_tags(track, drive.tracks.len());
                if let Some(image) = &cd_image {
                    rip::split_cd_track(
                        image,
                        track.start_sec,
                        track.duration_sec,
                        &dest,
                        false,
                        upconvert,
                        &tags,
                        &on_progress,
                        cancel.clone(),
                    )?
                } else {
                    rip::rip_cd_track(
                        &letter,
                        track.start_sec,
                        track.duration_sec,
                        &dest,
                        false,
                        upconvert,
                        &tags,
                        &on_progress,
                        cancel.clone(),
                    )?
                }
            }
            Row::Data => rip::copy_data_disc(&drive.root, &dest, &on_progress, cancel.clone())?,
        }
    }
    if let Some(image) = &cd_image {
        let _ = std::fs::remove_file(image);
    }
    Ok(last)
}

/// CD の行が含まれるときは、先にディスク全体を通し読みして WAV イメージを作る。
/// トラックごとのシークは libcdio がディスク上で極端に遅くなるため。
/// 進捗は全体の 90% を読み取り、残り 10% を切り分けに割り当てる。
fn prepare_cd_image(
    drive: &drives::OpticalDrive,
    rows: &[Row],
    out_dir: &std::path::Path,
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<PathBuf>, String> {
    if !rows.iter().any(|row| matches!(row, Row::Cd(_))) {
        return Ok(None);
    }
    let letter = drive.root.to_string_lossy().chars().take(2).collect::<String>();
    let total_sec = rows
        .iter()
        .filter_map(|row| match row {
            Row::Cd(track) => Some(track.start_sec + track.duration_sec),
            _ => None,
        })
        .fold(0.0f64, f64::max);
    let image = out_dir.join(".shizuku_cd_image.wav");
    let _ = std::fs::remove_file(&image);
    let on_progress = |ratio: Option<f32>, text: String| {
        let _ = tx.send(Event::Progress(
            ratio.map(|value| value * 0.9),
            format!("CD全体を読んでいる（{text}）"),
        ));
    };
    match rip::rip_cd_full_image(&letter, &image, total_sec, on_progress, cancel.clone()) {
        Ok(()) => Ok(Some(image)),
        Err(err) => {
            let _ = std::fs::remove_file(&image);
            Err(err)
        }
    }
}

fn cd_filename(volume: &str, track: &cd::CdTrack) -> String {
    let album = track.album.as_deref().filter(|text| !text.is_empty()).unwrap_or(volume);
    rip::cd_output_name(album, track.number, track.title.as_deref(), "flac")
}

fn cd_tags(track: &cd::CdTrack, total: usize) -> rip::MediaTags {
    rip::MediaTags {
        title: track
            .title
            .clone()
            .unwrap_or_else(|| format!("トラック {:02}", track.number)),
        artist: track.artist.clone().unwrap_or_default(),
        album: track.album.clone().unwrap_or_default(),
        track: format!("{}/{}", track.number, total.max(1)),
    }
}

fn dvd_tags(volume: &str, title: u16, chapter: Option<u16>) -> rip::MediaTags {
    let album = volume.trim().to_string();
    let name = match chapter {
        Some(chapter) => format!("{album} チャプター {chapter:02}"),
        None => format!("{album} タイトル {title:02}"),
    };
    rip::MediaTags {
        title: name,
        artist: String::new(),
        album,
        track: chapter.map(|chapter| chapter.to_string()).unwrap_or_else(|| title.to_string()),
    }
}

fn chapter_file(dir: &std::path::Path, volume: &str, title: u16, chapter: u16) -> PathBuf {
    let name = rip::output_name(volume, title, "mkv");
    let stem = name.trim_end_matches(".mkv");
    dir.join(format!("{stem}_c{chapter:02}.mkv"))
}

fn bd_tags(volume: &str, playlist: u16, chapter: Option<u16>) -> rip::MediaTags {
    let album = volume.trim().to_string();
    let name = match chapter {
        Some(chapter) => format!("{album} プレイリスト {playlist:05} チャプター {chapter:02}"),
        None => format!("{album} プレイリスト {playlist:05}"),
    };
    rip::MediaTags {
        title: name,
        artist: String::new(),
        album,
        track: chapter
            .map(|chapter| chapter.to_string())
            .unwrap_or_else(|| playlist.to_string()),
    }
}

fn bd_chapter_file(dir: &std::path::Path, volume: &str, playlist: u16, chapter: u16) -> PathBuf {
    let name = rip::bd_output_name(volume, playlist, "mkv");
    let stem = name.trim_end_matches(".mkv");
    dir.join(format!("{stem}_c{chapter:02}.mkv"))
}

fn rip_bd_chapters(
    root: &std::path::Path,
    volume: &str,
    out_dir: &std::path::Path,
    transcode: bool,
    jobs: &[(BdPlaylist, u16)],
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let total = jobs.len().max(1) as f32;
    for (index, (playlist, chapter)) in jobs.iter().enumerate() {
        let chapter = *chapter;
        if cancel.load(Ordering::Relaxed) {
            return Err("書き出しを止めた。".into());
        }
        let dest = bd_chapter_file(out_dir, volume, playlist.number, chapter);
        let _ = tx.send(Event::Progress(
            Some(index as f32 / total),
            format!(
                "プレイリスト {:05} チャプター {chapter} / {}",
                playlist.number,
                jobs.len()
            ),
        ));
        let tags = bd_tags(volume, playlist.number, Some(chapter));
        rip::rip_bd_playlist(
            root,
            playlist,
            &dest,
            transcode,
            Some(chapter),
            &tags,
            |ratio: Option<f32>, _text: String| {
                let done = index as f32 + ratio.unwrap_or(0.0);
                let _ = tx.send(Event::Progress(
                    Some((done / total).min(1.0)),
                    format!("プレイリスト {:05} チャプター {chapter}", playlist.number),
                ));
            },
            cancel.clone(),
        )
        .map_err(|err| {
            format!(
                "プレイリスト {:05} チャプター {chapter} で止まった。\n{err}",
                playlist.number
            )
        })?;
    }
    Ok(out_dir.to_path_buf())
}

fn rip_chapters(
    root: &std::path::Path,
    volume: &str,
    out_dir: &std::path::Path,
    transcode: bool,
    jobs: &[(u16, u16)],
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let total = jobs.len().max(1) as f32;
    for (index, (title, chapter)) in jobs.iter().copied().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("書き出しを止めた。".into());
        }
        let dest = chapter_file(out_dir, volume, title, chapter);
        let _ = tx.send(Event::Progress(
            Some(index as f32 / total),
            format!("タイトル {title} チャプター {chapter} / {}", jobs.len()),
        ));
        let tags = dvd_tags(volume, title, Some(chapter));
        rip::rip_title_chapters(
            root,
            title,
            &dest,
            None,
            transcode,
            Some(chapter),
            &tags,
            |ratio, _text| {
                let done = index as f32 + ratio.unwrap_or(0.0);
                let _ = tx.send(Event::Progress(
                    Some((done / total).min(1.0)),
                    format!("タイトル {title} チャプター {chapter}"),
                ));
            },
            cancel.clone(),
        )
        .map_err(|err| format!("タイトル {title} チャプター {chapter} で止まった。\n{err}"))?;
    }
    Ok(out_dir.to_path_buf())
}

fn rip_all_tracks(
    letter: &str,
    volume: &str,
    out_dir: &std::path::Path,
    _transcode: bool,
    upconvert: rip::CdUpconvert,
    tracks: &[cd::CdTrack],
    tx: &std::sync::mpsc::Sender<Event>,
    cancel: &Arc<AtomicBool>,
) -> Result<PathBuf, String> {
    let total = tracks.len().max(1) as f32;
    for (index, track) in tracks.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("書き出しを止めた。".into());
        }
        let dest = out_dir.join(cd_filename(volume, track));
        let tags = cd_tags(track, tracks.len());
        rip::rip_cd_track(
            letter,
            track.start_sec,
            track.duration_sec,
            &dest,
            false,
            upconvert,
            &tags,
            |ratio, _text| {
                let done = index as f32 + ratio.unwrap_or(0.0);
                let _ = tx.send(Event::Progress(
                    Some((done / total).min(1.0)),
                    format!("トラック {:02}", track.number),
                ));
            },
            cancel.clone(),
        )
        .map_err(|err| format!("トラック {:02} で止まった。\n{err}", track.number))?;
    }
    Ok(out_dir.to_path_buf())
}

const PINK: egui::Color32 = egui::Color32::from_rgb(0xff, 0x7a, 0xd9);
const CYAN: egui::Color32 = egui::Color32::from_rgb(0x22, 0xd3, 0xee);
const DEEP: egui::Color32 = egui::Color32::from_rgb(0x05, 0x06, 0x0f);
const PANEL: egui::Color32 = egui::Color32::from_rgb(0x0a, 0x0c, 0x1d);
const CARD: egui::Color32 = egui::Color32::from_rgb(0x10, 0x14, 0x2b);
const PINK_DARK: egui::Color32 = egui::Color32::from_rgb(0x33, 0x10, 0x2b);
const MUTED: egui::Color32 = egui::Color32::from_rgb(0x9a, 0xb3, 0xc8);

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    let ink = egui::Color32::from_rgb(0xe8, 0xf6, 0xff);
    let deep = egui::Color32::from_rgb(0x05, 0x06, 0x0f);
    let panel = egui::Color32::from_rgb(0x0a, 0x0c, 0x1d);
    let card = egui::Color32::from_rgb(0x10, 0x14, 0x2b);
    let pink_dark = egui::Color32::from_rgb(0x33, 0x10, 0x2b);
    let cyan_dim = egui::Color32::from_rgba_premultiplied(0x22, 0xd3, 0xee, 0x66);
    visuals.panel_fill = deep;
    visuals.window_fill = panel;
    visuals.faint_bg_color = egui::Color32::from_rgb(0x0d, 0x10, 0x23);
    visuals.extreme_bg_color = egui::Color32::from_rgb(0x03, 0x04, 0x0a);
    visuals.override_text_color = Some(ink);
    visuals.hyperlink_color = CYAN;
    visuals.selection.bg_fill = pink_dark;
    visuals.selection.stroke = egui::Stroke::new(1.0_f32, PINK);
    visuals.widgets.noninteractive.bg_fill = panel;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, cyan_dim);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, ink);
    visuals.widgets.inactive.bg_fill = card;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, cyan_dim);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(0x23, 0x12, 0x30);
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.2_f32, PINK);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink);
    visuals.widgets.active.bg_fill = pink_dark;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.2_f32, PINK);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, ink);
    visuals.widgets.open.bg_fill = card;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0_f32, CYAN);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, ink);
    let radius = egui::CornerRadius::same(9);
    visuals.widgets.inactive.corner_radius = radius;
    visuals.widgets.hovered.corner_radius = radius;
    visuals.widgets.active.corner_radius = radius;
    visuals.widgets.open.corner_radius = radius;
    visuals.widgets.noninteractive.corner_radius = radius;
    visuals.window_corner_radius = egui::CornerRadius::same(12);
    ctx.set_visuals(visuals);
}

fn load_japanese_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\YuGothM.ttc",
        r"C:\Windows\Fonts\YuGothR.ttc",
        r"C:\Windows\Fonts\meiryo.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
    ];
    let Some(bytes) = candidates.iter().find_map(|path| std::fs::read(path).ok()) else {
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    let mut data = egui::FontData::from_owned(bytes);
    data.index = 0;
    fonts.font_data.insert("jp".to_owned(), std::sync::Arc::new(data));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            list.insert(0, "jp".to_owned());
        }
    }
    ctx.set_fonts(fonts);
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([980.0, 680.0]),
        ..Default::default()
    };
    eframe::run_native(
        "しずくリッパー ♡ DVD・Blu-ray・CD",
        options,
        Box::new(|cc| {
            load_japanese_font(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{parse_bulk_line, strip_track_prefix};

    #[test]
    fn strips_track_numbers() {
        assert_eq!(strip_track_prefix("01. 青い春"), "青い春");
        assert_eq!(strip_track_prefix("1) 青い春"), "青い春");
        assert_eq!(strip_track_prefix("トラック 3 青い春"), "青い春");
        assert_eq!(strip_track_prefix("Track 12 - 青い春"), "青い春");
        assert_eq!(strip_track_prefix("青い春"), "青い春");
        assert_eq!(strip_track_prefix("  07 青い春  "), "青い春");
        assert_eq!(strip_track_prefix(""), "");
    }

    #[test]
    fn parses_bulk_lines_with_artist_and_duration() {
        assert_eq!(
            parse_bulk_line("1. 軍艦 - コロムビア男声合唱団 (3:09)"),
            ("軍艦".to_string(), Some("コロムビア男声合唱団".to_string()))
        );
        assert_eq!(
            parse_bulk_line("11. 戦友 - アイ・ジョージ (6:47)"),
            ("戦友".to_string(), Some("アイ・ジョージ".to_string()))
        );
        assert_eq!(
            parse_bulk_line("3. 日本海軍 3:26"),
            ("日本海軍".to_string(), None)
        );
        assert_eq!(
            parse_bulk_line("そのままの曲名"),
            ("そのままの曲名".to_string(), None)
        );
    }
}
