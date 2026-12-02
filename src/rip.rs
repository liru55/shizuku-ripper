use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use std::os::windows::process::CommandExt;

use crate::bd::{self, BdPlaylist};

const CREATE_NO_WINDOW: u32 = 0x08000000;

pub fn ffmpeg_path() -> Result<PathBuf, String> {
    which("ffmpeg").ok_or_else(|| "ffmpeg が見つからない。Scoop などで入れてからもう一度開いて。".into())
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(format!("{name}.exe"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn css_directory() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
        }
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor"));
    candidates.into_iter().find(|dir| dir.join("libdvdcss-2.dll").is_file())
}

pub fn output_name(volume: &str, title_number: u16, extension: &str) -> String {
    let base = sanitize_stem(volume);
    let base = if base == "track" { "DVD".to_string() } else { base };
    format!("{base}_title{title_number:02}.{extension}")
}

pub fn bd_output_name(volume: &str, playlist_number: u16, extension: &str) -> String {
    let base = sanitize_stem(volume);
    let base = if base == "track" { "BD".to_string() } else { base };
    format!("{base}_pl{playlist_number:05}.{extension}")
}

pub fn cd_output_name(volume: &str, track: u8, title: Option<&str>, extension: &str) -> String {
    let stem = match title.map(str::trim).filter(|text| !text.is_empty()) {
        Some(title) => format!("{track:02} {title}"),
        None => output_name(volume, u16::from(track), extension)
            .trim_end_matches(&format!(".{extension}"))
            .replace("_title", "_track"),
    };
    format!("{}.{}", sanitize_stem(&stem), extension)
}

/// CD のアップコンバート先。
/// CD の 44.1kHz に対して整数倍のレートだけを選ぶ (44.1 -> 48 系への変換はしない)。
/// 元の音情報が増えるわけではないので、既定はオフ。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CdUpconvert {
    #[default]
    Off,
    K88_2,
    K176_4,
}

impl CdUpconvert {
    pub fn sample_rate(self) -> Option<u32> {
        match self {
            Self::Off => None,
            Self::K88_2 => Some(88_200),
            Self::K176_4 => Some(176_400),
        }
    }
}

/// FLAC 出力にアップコンバートの引数を付ける。
/// use_soxr=false のときは標準リサンプラーを使う (libsoxr 無しビルド向けの予備)。
fn add_upconvert_args(cmd: &mut Command, upconvert: CdUpconvert, use_soxr: bool) {
    let Some(rate) = upconvert.sample_rate() else {
        return;
    };
    let filter = if use_soxr {
        format!("aresample={rate}:resampler=soxr:precision=28:dither_method=triangular")
    } else {
        format!("aresample={rate}:dither_method=triangular")
    };
    cmd.arg("-af").arg(filter);
    cmd.args(["-sample_fmt", "s32", "-bits_per_raw_sample", "24"]);
}

#[derive(Clone, Debug, Default)]
pub struct MediaTags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub track: String,
}

/// 既存の音声ファイルにタグだけを付けて dest へ書き出す (音声は無劣化コピー)。
pub fn retag_file(source: &Path, dest: &Path, tags: &MediaTags) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    let temp;
    let out_path = if source == dest {
        temp = dest.with_extension(format!(
            "retag.{}",
            dest.extension().and_then(|ext| ext.to_str()).unwrap_or("tmp")
        ));
        &temp
    } else {
        temp = dest.to_path_buf();
        &temp
    };
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-y", "-i"])
        .arg(source)
        .args(["-c", "copy"]);
    add_tags(&mut cmd, tags);
    cmd.arg(out_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = cmd
        .status()
        .map_err(|err| format!("ffmpeg を起動できなかった: {err}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(out_path);
        return Err(format!(
            "{} にタグを付けられなかった。",
            source.display()
        ));
    }
    if source == dest {
        std::fs::rename(out_path, dest)
            .map_err(|err| format!("ファイルを置き換えられなかった: {err}"))?;
    }
    Ok(())
}

pub fn add_tags(cmd: &mut Command, tags: &MediaTags) {
    for (key, value) in [
        ("title", tags.title.trim()),
        ("artist", tags.artist.trim()),
        ("album", tags.album.trim()),
        ("album_artist", tags.artist.trim()),
        ("track", tags.track.trim()),
    ] {
        if !value.is_empty() {
            cmd.arg("-metadata").arg(format!("{key}={value}"));
        }
    }
}

fn sanitize_stem(value: &str) -> String {
    let mut stem: String = value
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => ch,
        })
        .collect();
    stem = stem.trim().trim_matches('.').to_string();
    if stem.is_empty() {
        "track".into()
    } else {
        stem
    }
}

pub fn rip_title(
    source: &Path,
    title_number: u16,
    destination: &Path,
    duration_sec: Option<u32>,
    transcode: bool,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    rip_title_chapters(
        source,
        title_number,
        destination,
        duration_sec,
        transcode,
        None,
        &MediaTags::default(),
        on_progress,
        cancel,
    )
}

pub fn rip_title_chapters(
    source: &Path,
    title_number: u16,
    destination: &Path,
    duration_sec: Option<u32>,
    transcode: bool,
    chapter: Option<u16>,
    tags: &MediaTags,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    }
    let mut cmd = Command::new(&ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-y")
        .arg("-f")
        .arg("dvdvideo")
        .arg("-title")
        .arg(title_number.to_string());
    if let Some(chapter) = chapter {
        cmd.arg("-chapter_start")
            .arg(chapter.to_string())
            .arg("-chapter_end")
            .arg(chapter.to_string());
    }
    cmd.arg("-i")
        .arg(source)
        .arg("-map")
        .arg("0")
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats");
    if transcode {
        cmd.args([
            "-c:v", "libx264", "-crf", "18", "-preset", "medium", "-c:a", "aac", "-b:a", "192k",
            "-c:s", "copy",
        ]);
    } else if dvd_has_pcm_audio(&ffmpeg, source, title_number, chapter) {
        cmd.args([
            "-c",
            "copy",
            "-c:a",
            "flac",
            "-disposition:v",
            "default",
            "-disposition:a",
            "default",
        ]);
    } else {
        cmd.args(["-c", "copy", "-disposition:v", "default", "-disposition:a", "default"]);
    }
    cmd.arg("-f").arg("matroska");
    add_tags(&mut cmd, tags);
    cmd.arg(destination);
    if let Some(dir) = css_directory() {
        let mut path = std::ffi::OsString::from(dir);
        path.push(";");
        if let Some(old) = std::env::var_os("PATH") {
            path.push(old);
        }
        cmd.env("PATH", path);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = cmd.spawn().map_err(|err| format!("ffmpeg を起動できなかった: {err}"))?;
    let stderr = child.stderr.take();
    let errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let errors_bg = errors.clone();
    let err_thread = thread::spawn(move || {
        if let Some(stderr) = stderr {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let text = line.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                let mut guard = errors_bg.lock().unwrap();
                guard.push(text);
                if guard.len() > 40 {
                    let drain = guard.len() - 40;
                    guard.drain(0..drain);
                }
            }
        }
    });

    let stdout = child.stdout.take().ok_or("ffmpeg の出力を読めなかった。")?;
    let reader = BufReader::new(stdout);
    for line in reader.lines().map_while(Result::ok) {
        if cancel.load(Ordering::Relaxed) {
            kill(child.id());
            let _ = child.wait();
            let _ = err_thread.join();
            return Err("書き出しを止めた。".into());
        }
        if let Some(stamp) = parse_out_time(line.trim()) {
            let ratio = duration_sec.and_then(|total| {
                if total == 0 {
                    None
                } else {
                    Some((stamp / total as f32).min(1.0))
                }
            });
            let secs = stamp as u32;
            on_progress(ratio, format!("経過 {}:{:02}", secs / 60, secs % 60));
        }
    }
    let status = child.wait().map_err(|err| format!("ffmpeg の終了を待てなかった: {err}"))?;
    let _ = err_thread.join();
    if cancel.load(Ordering::Relaxed) {
        return Err("書き出しを止めた。".into());
    }
    if !status.success() {
        if let Ok(meta) = std::fs::metadata(destination) {
            if meta.len() < 1024 * 1024 {
                let _ = std::fs::remove_file(destination);
            }
        }
        let guard = errors.lock().unwrap();
        let tail = if guard.is_empty() {
            format!("終了コード {}", status.code().unwrap_or(-1))
        } else {
            guard.iter().rev().take(8).cloned().collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
        };
        let lowered = tail.to_lowercase();
        let hint = if lowered.contains("css") || lowered.contains("libdvdcss") || lowered.contains("copyright") {
            "\nlibdvdcss-2.dll を読み込めていないみたい。vendor フォルダにあるか見て。"
        } else {
            ""
        };
        return Err(format!("ffmpeg が失敗した。\n{tail}{hint}"));
    }
    Ok(())
}

fn dvd_has_pcm_audio(ffmpeg: &Path, source: &Path, title_number: u16, chapter: Option<u16>) -> bool {
    let ffprobe = ffmpeg
        .parent()
        .map(|dir| dir.join("ffprobe.exe"))
        .filter(|path| path.is_file())
        .or_else(|| which("ffprobe"));
    let Some(ffprobe) = ffprobe else {
        return false;
    };
    let mut cmd = Command::new(ffprobe);
    cmd.arg("-v")
        .arg("error")
        .arg("-f")
        .arg("dvdvideo")
        .arg("-title")
        .arg(title_number.to_string());
    if let Some(chapter) = chapter {
        cmd.arg("-chapter_start")
            .arg(chapter.to_string())
            .arg("-chapter_end")
            .arg(chapter.to_string());
    }
    cmd.arg("-i")
        .arg(source)
        .arg("-show_entries")
        .arg("stream=codec_name")
        .arg("-of")
        .arg("csv=p=0");
    if let Some(dir) = css_directory() {
        let mut path = std::ffi::OsString::from(dir);
        path.push(";");
        if let Some(old) = std::env::var_os("PATH") {
            path.push(old);
        }
        cmd.env("PATH", path);
    }
    cmd.creation_flags(CREATE_NO_WINDOW);
    let Ok(output) = cmd.output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().any(|line| line.trim() == "pcm_dvd")
}

fn parse_out_time(line: &str) -> Option<f32> {
    let (key, raw) = line.split_once('=')?;
    let raw = raw.trim();
    if !raw.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let value: f32 = raw.parse().ok()?;
    match key {
        "out_time_ms" | "out_time_us" => Some(value / 1_000_000.0),
        _ => None,
    }
}

pub fn rip_cd_track(
    drive_letter: &str,
    start_sec: f64,
    duration_sec: f64,
    destination: &Path,
    compress: bool,
    upconvert: CdUpconvert,
    tags: &MediaTags,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    }
    let device = drive_letter.trim_end_matches(['\\', '/']);
    let build = |use_soxr: bool| {
        let mut cmd = Command::new(&ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-y")
            .arg("-ss")
            .arg(format!("{start_sec:.3}"))
            .arg("-t")
            .arg(format!("{duration_sec:.3}"))
            .arg("-f")
            .arg("libcdio")
            .arg("-paranoia_mode")
            .arg("overlap")
            .arg("-i")
            .arg(device)
            .arg("-vn")
            .arg("-progress")
            .arg("pipe:1")
            .arg("-nostats");
        if compress {
            cmd.args(["-c:a", "aac", "-b:a", "256k"]);
        } else {
            cmd.args(["-c:a", "flac"]);
            add_upconvert_args(&mut cmd, upconvert, use_soxr);
        }
        add_tags(&mut cmd, tags);
        cmd.arg(destination)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        cmd
    };
    run_cd_with_fallback(build, destination, duration_sec, upconvert, compress, &on_progress, cancel)
}

/// アップコンバート時はまず SoXR で変換し、libsoxr が無いビルドで失敗したら
/// 標準リサンプラーでもう一度だけ変換する。
fn run_cd_with_fallback(
    build: impl Fn(bool) -> Command,
    destination: &Path,
    duration_sec: f64,
    upconvert: CdUpconvert,
    compress: bool,
    on_progress: &(impl Fn(Option<f32>, String) + Send),
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let duration = Some(duration_sec.round() as u32);
    match run_ffmpeg(build(true), destination, duration, on_progress, cancel.clone()) {
        Ok(()) => Ok(()),
        Err(err) => {
            if compress || upconvert.sample_rate().is_none() || err.contains("止めた") {
                return Err(err);
            }
            on_progress(None, "SoXRが使えなかったので標準リサンプラーで変換し直している".into());
            run_ffmpeg(build(false), destination, duration, on_progress, cancel)
        }
    }
}

pub fn copy_data_disc(
    source: &Path,
    destination: &Path,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let files = collect_files(source)?;
    if files.is_empty() {
        return Err("コピーするファイルがなかった。".into());
    }
    std::fs::create_dir_all(destination).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    for (index, file) in files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err("書き出しを止めた。".into());
        }
        let relative = file.strip_prefix(source).unwrap_or(file);
        let target = destination.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| format!("フォルダを作れなかった: {err}"))?;
        }
        std::fs::copy(file, &target).map_err(|err| format!("{} をコピーできなかった: {err}", file.display()))?;
        let ratio = (index + 1) as f32 / files.len() as f32;
        on_progress(Some(ratio), format!("{} / {}", index + 1, files.len()));
    }
    Ok(())
}

fn collect_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| format!("{} を読めなかった: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("ファイル一覧を読めなかった: {err}"))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn run_ffmpeg(
    mut cmd: Command,
    destination: &Path,
    duration_sec: Option<u32>,
    on_progress: impl Fn(Option<f32>, String),
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut child = cmd.spawn().map_err(|err| format!("ffmpeg を起動できなかった: {err}"))?;
    let stderr = child.stderr.take();
    let errors = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let errors_bg = errors.clone();
    let err_thread = thread::spawn(move || {
        if let Some(stderr) = stderr {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let text = line.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                let mut guard = errors_bg.lock().unwrap();
                guard.push(text);
                if guard.len() > 40 {
                    let drain = guard.len() - 40;
                    guard.drain(0..drain);
                }
            }
        }
    });

    let stdout = child.stdout.take().ok_or("ffmpeg の出力を読めなかった。")?;
    let reader = BufReader::new(stdout);
    for line in reader.lines().map_while(Result::ok) {
        if cancel.load(Ordering::Relaxed) {
            kill(child.id());
            let _ = child.wait();
            let _ = err_thread.join();
            return Err("書き出しを止めた。".into());
        }
        if let Some(stamp) = parse_out_time(line.trim()) {
            let ratio = duration_sec.and_then(|total| {
                if total == 0 {
                    None
                } else {
                    Some((stamp / total as f32).min(1.0))
                }
            });
            let secs = stamp as u32;
            on_progress(ratio, format!("経過 {}:{:02}", secs / 60, secs % 60));
        }
    }
    let status = child.wait().map_err(|err| format!("ffmpeg の終了を待てなかった: {err}"))?;
    let _ = err_thread.join();
    if cancel.load(Ordering::Relaxed) {
        return Err("書き出しを止めた。".into());
    }
    if !status.success() {
        if let Ok(meta) = std::fs::metadata(destination) {
            if meta.len() < 1024 * 1024 {
                let _ = std::fs::remove_file(destination);
            }
        }
        let guard = errors.lock().unwrap();
        let tail = if guard.is_empty() {
            format!("終了コード {}", status.code().unwrap_or(-1))
        } else {
            guard
                .iter()
                .rev()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        };
        let lowered = tail.to_lowercase();
        let hint = if lowered.contains("css") || lowered.contains("libdvdcss") || lowered.contains("copyright") {
            "\nlibdvdcss-2.dll を読み込めていないみたい。vendor フォルダにあるか見て。"
        } else {
            ""
        };
        return Err(format!("ffmpeg が失敗した。\n{tail}{hint}"));
    }
    Ok(())
}

fn kill(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

// ---------- Blu-ray ----------

fn bluray_url(root: &Path) -> String {
    // libbluray には "bluray:K:" の形で渡す。"/K:/" のような URL 風の形だと
    // Windows ではドライブを開けないことがある。
    let path = root.to_string_lossy().replace('\\', "/");
    let path = path.trim_end_matches('/');
    format!("bluray:{path}")
}

/// exe と同じフォルダを子プロセスの PATH の先頭に入れた Command を作る。
/// exe の隣に同梱した libaacs.dll / libbdplus.dll を、ffmpeg/ffprobe の中の
/// libbluray が見つけられるようにするため。
fn command_with_bundled_path(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let mut paths: Vec<PathBuf> = vec![dir.to_path_buf()];
            if let Some(existing) = std::env::var_os("PATH") {
                paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
    }
    cmd
}

/// exe の隣に KEYDB.cfg が同梱されていたら、libaacs の置き場所
/// (%APPDATA%\aacs\KEYDB.cfg) へ、まだ無いときだけコピーする。
fn ensure_aacs_keydb() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let bundled = dir.join("KEYDB.cfg");
    if !bundled.is_file() {
        return;
    }
    let Some(appdata) = std::env::var_os("APPDATA") else {
        return;
    };
    let dest_dir = PathBuf::from(appdata).join("aacs");
    let dest = dest_dir.join("KEYDB.cfg");
    if dest.is_file() {
        return;
    }
    let _ = std::fs::create_dir_all(&dest_dir);
    let _ = std::fs::copy(&bundled, &dest);
}

fn apply_bd_codec(cmd: &mut Command, transcode: bool, has_pcm: bool) {
    if transcode {
        cmd.args([
            "-c:v", "libx264", "-crf", "18", "-preset", "medium", "-c:a", "aac", "-b:a", "192k",
            "-c:s", "copy",
        ]);
    } else if has_pcm {
        cmd.args([
            "-c",
            "copy",
            "-c:a",
            "flac",
            "-disposition:v",
            "default",
            "-disposition:a",
            "default",
        ]);
    } else {
        cmd.args(["-c", "copy", "-disposition:v", "default", "-disposition:a", "default"]);
    }
}

fn ffprobe_path(ffmpeg: &Path) -> Option<PathBuf> {
    ffmpeg
        .parent()
        .map(|dir| dir.join("ffprobe.exe"))
        .filter(|path| path.is_file())
        .or_else(|| which("ffprobe"))
}

fn probe_has_pcm_bluray(ffmpeg: &Path, root: &Path, playlist_number: u16) -> bool {
    let Some(ffprobe) = ffprobe_path(ffmpeg) else {
        return false;
    };
    let output = command_with_bundled_path(&ffprobe)
        .arg("-v")
        .arg("error")
        .arg("-playlist")
        .arg(playlist_number.to_string())
        .arg("-i")
        .arg(bluray_url(root))
        .arg("-show_entries")
        .arg("stream=codec_name")
        .arg("-of")
        .arg("csv=p=0")
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.trim() == "pcm_bluray"),
        Err(_) => false,
    }
}

fn probe_has_pcm_file(ffmpeg: &Path, file: &Path) -> bool {
    let Some(ffprobe) = ffprobe_path(ffmpeg) else {
        return false;
    };
    let output = Command::new(ffprobe)
        .arg("-v")
        .arg("error")
        .arg("-i")
        .arg(file)
        .arg("-show_entries")
        .arg("stream=codec_name")
        .arg("-of")
        .arg("csv=p=0")
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(out) => String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line.trim() == "pcm_bluray"),
        Err(_) => false,
    }
}

/// Blu-ray のプレイリストを取り込む。
/// まず ffmpeg の bluray プロトコル (libbluray) で読み、
/// 保護されていないディスクでそれが失敗したら STREAM の m2ts 連結に切り替える。
pub fn rip_bd_playlist(
    root: &Path,
    playlist: &BdPlaylist,
    destination: &Path,
    transcode: bool,
    chapter: Option<u16>,
    tags: &MediaTags,
    on_progress: impl Fn(Option<f32>, String) + Send + Clone,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    ensure_aacs_keydb();
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    }
    let (range_start, range_len) = match chapter {
        Some(ch) => playlist
            .chapter_range(ch)
            .ok_or_else(|| "チャプターの範囲が分からなかった。".to_string())?,
        None => (0.0, f64::from(playlist.duration_sec.unwrap_or(0))),
    };
    let duration_u32 = if range_len > 0.0 {
        Some(range_len.round() as u32)
    } else {
        None
    };

    // --- libbluray 経由 ---
    let protocol_result = {
        let mut cmd = command_with_bundled_path(&ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-y")
            .arg("-playlist")
            .arg(playlist.number.to_string());
        if let Some(ch) = chapter {
            cmd.arg("-chapter").arg(ch.to_string());
        }
        cmd.arg("-i")
            .arg(bluray_url(root))
            .arg("-map")
            .arg("0")
            .arg("-progress")
            .arg("pipe:1")
            .arg("-nostats");
        let has_pcm = probe_has_pcm_bluray(&ffmpeg, root, playlist.number);
        apply_bd_codec(&mut cmd, transcode, has_pcm);
        if chapter.is_some() && range_len > 0.0 {
            cmd.arg("-t").arg(format!("{range_len:.3}"));
        }
        cmd.arg("-f").arg("matroska");
        add_tags(&mut cmd, tags);
        cmd.arg(destination)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        run_ffmpeg(cmd, destination, duration_u32, on_progress.clone(), cancel.clone())
    };
    match protocol_result {
        Ok(()) => return Ok(()),
        Err(err) => {
            if cancel.load(Ordering::Relaxed) {
                return Err(err);
            }
            if err.contains("bd_open() failed") {
                return Err(format!(
                    "Blu-ray を開けなかった。\n{err}\nドライブにディスクが入っているか、ドライブを開ける状態か確認して。AACS で保護されているかどうかは、ディスクを開けたあとでないと分からない。"
                ));
            }
            if bd::has_aacs(root) {
                return Err(format!(
                    "Blu-ray を libbluray で読めなかった。\n{err}\nこのディスクは AACS で保護されているみたい。libaacs.dll と KEYDB.cfg（exe と同じフォルダに同梱）が要る。"
                ));
            }
            // 保護なしなら m2ts 連結で再挑戦する
            let _ = std::fs::remove_file(destination);
        }
    }

    // --- STREAM 連結 (フォールバック) ---
    let segments = bd::segments_for_range(playlist, range_start, range_start + range_len);
    if segments.is_empty() {
        return Err("取り込むクリップがなかった。".into());
    }
    let stream_dir = bd::bdmv_dir(root).join("STREAM");
    let mut list_text = String::new();
    for (name, in_sec, out_sec) in &segments {
        let file = stream_dir.join(format!("{name}.m2ts"));
        let shown = file.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
        list_text.push_str(&format!("file '{shown}'\ninpoint {in_sec:.3}\noutpoint {out_sec:.3}\n"));
    }
    let list_path = std::env::temp_dir().join(format!(
        "shizuku_rip_bd_{}_{}.txt",
        std::process::id(),
        playlist.number
    ));
    std::fs::write(&list_path, &list_text)
        .map_err(|err| format!("連結リストを作れなかった: {err}"))?;
    let first_file = stream_dir.join(format!("{}.m2ts", segments[0].0));
    let has_pcm = probe_has_pcm_file(&ffmpeg, &first_file);
    let mut cmd = Command::new(&ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-y")
        .arg("-f")
        .arg("concat")
        .arg("-safe")
        .arg("0")
        .arg("-i")
        .arg(&list_path)
        .arg("-map")
        .arg("0")
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats");
    apply_bd_codec(&mut cmd, transcode, has_pcm);
    cmd.arg("-f").arg("matroska");
    add_tags(&mut cmd, tags);
    cmd.arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    let result = run_ffmpeg(cmd, destination, duration_u32, on_progress, cancel);
    let _ = std::fs::remove_file(&list_path);
    result
}

/// CD 全体を 1 回の連続読みで WAV イメージに落とす。
/// トラックごとの -ss 指定は libcdio がディスク上で這うように遅くなるため、
/// 先に通しで読んでからローカルファイルで切り分ける方式にしている。
pub fn rip_cd_full_image(
    drive_letter: &str,
    destination: &Path,
    duration_sec: f64,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    }
    let device = drive_letter.trim_end_matches(['\\', '/']);
    let mut cmd = Command::new(&ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-y")
        .arg("-f")
        .arg("libcdio")
        .arg("-paranoia_mode")
        .arg("overlap")
        .arg("-i")
        .arg(device)
        .arg("-vn")
        .arg("-progress")
        .arg("pipe:1")
        .arg("-nostats")
        .args(["-c:a", "pcm_s16le"])
        .arg(destination)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    run_ffmpeg(cmd, destination, Some(duration_sec.round() as u32), on_progress, cancel)
}

/// CD イメージ（WAV）から 1 トラックを切り出してタグを付ける。ファイル入力なので一瞬で終わる。
#[allow(clippy::too_many_arguments)]
pub fn split_cd_track(
    image: &Path,
    start_sec: f64,
    duration_sec: f64,
    destination: &Path,
    compress: bool,
    upconvert: CdUpconvert,
    tags: &MediaTags,
    on_progress: impl Fn(Option<f32>, String) + Send,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let ffmpeg = ffmpeg_path()?;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("保存先を作れなかった: {err}"))?;
    }
    let build = |use_soxr: bool| {
        let mut cmd = Command::new(&ffmpeg);
        cmd.arg("-hide_banner")
            .arg("-y")
            .arg("-ss")
            .arg(format!("{start_sec:.3}"))
            .arg("-t")
            .arg(format!("{duration_sec:.3}"))
            .arg("-i")
            .arg(image)
            .arg("-vn")
            .arg("-progress")
            .arg("pipe:1")
            .arg("-nostats");
        if compress {
            cmd.args(["-c:a", "aac", "-b:a", "256k"]);
        } else {
            cmd.args(["-c:a", "flac"]);
            add_upconvert_args(&mut cmd, upconvert, use_soxr);
        }
        add_tags(&mut cmd, tags);
        cmd.arg(destination)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        cmd
    };
    run_cd_with_fallback(build, destination, duration_sec, upconvert, compress, &on_progress, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upconvert_rates_are_integer_multiples_of_cd() {
        assert_eq!(CdUpconvert::Off.sample_rate(), None);
        assert_eq!(CdUpconvert::K88_2.sample_rate(), Some(88_200));
        assert_eq!(CdUpconvert::K176_4.sample_rate(), Some(176_400));
        for rate in [88_200u32, 176_400] {
            assert_eq!(rate % 44_100, 0);
        }
    }
}
