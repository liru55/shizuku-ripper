use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug)]
pub struct CdTrack {
    pub number: u8,
    pub start_sec: f64,
    pub duration_sec: f64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub lba: u32,
    pub leadout: u32,
}

impl CdTrack {
    pub fn label(&self) -> String {
        let name = self.title.as_deref().unwrap_or("");
        let gap = if name.is_empty() { "" } else { "    " };
        format!(
            "トラック {:02}{gap}{name}    {}",
            self.number,
            format_mmss(self.duration_sec)
        )
    }
}

pub fn format_mmss(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u32;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

pub struct CdInfo {
    pub tracks: Vec<CdTrack>,
    /// 曲名情報の出どころ (CD-Text / MusicBrainz / なし)
    pub source_note: Option<String>,
    /// 曲名取得の過程ログ (MusicBrainz 検索の詳細など)
    pub log: Vec<String>,
}

pub fn read_audio_tracks(root: &Path) -> Result<CdInfo, String> {
    let letter = root
        .to_string_lossy()
        .chars()
        .next()
        .filter(|ch| ch.is_ascii_alphabetic())
        .ok_or_else(|| "ドライブレターが読めない。".to_string())?;
    let device: Vec<u16> = format!("\\\\.\\{letter}:\0").encode_utf16().collect();
    unsafe { read_toc(&device) }
}

pub fn has_files(root: &Path) -> bool {
    fs::read_dir(root)
        .map(|entries| entries.flatten().any(|entry| entry.file_name() != "."))
        .unwrap_or(false)
}

const IOCTL_CDROM_READ_TOC_EX: u32 = 0x24054;
const GENERIC_READ: u32 = 0x8000_0000;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;
const INVALID_HANDLE: isize = -1;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut core::ffi::c_void,
        disposition: u32,
        flags: u32,
        template: isize,
    ) -> isize;
    fn DeviceIoControl(
        device: isize,
        code: u32,
        input: *const u8,
        input_len: u32,
        output: *mut u8,
        output_len: u32,
        returned: *mut u32,
        overlapped: *mut core::ffi::c_void,
    ) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetLastError() -> u32;
    fn MultiByteToWideChar(
        code_page: u32,
        flags: u32,
        src: *const u8,
        src_len: i32,
        dest: *mut u16,
        dest_len: i32,
    ) -> i32;
}

unsafe fn read_toc(device: &[u16]) -> Result<CdInfo, String> {
    let handle = unsafe {
        CreateFileW(
            device.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            0,
        )
    };
    if handle == INVALID_HANDLE || handle == 0 {
        return Err("CD を開けなかった。".into());
    }
    let input = [0x80u8, 0, 0, 0];
    let mut output = [0u8; 4 + 8 * 100];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_CDROM_READ_TOC_EX,
            input.as_ptr(),
            input.len() as u32,
            output.as_mut_ptr(),
            output.len() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 {
        unsafe { CloseHandle(handle) };
        return Err("CD の目次を読めなかった。".into());
    }
    let mut tracks = parse_toc(&output)?;
    let mut source_note = None;
    let mut log = Vec::new();
    match read_cdtext(handle) {
        Ok(text) => {
            apply_cdtext(&mut tracks, &text);
            if tracks.iter().any(|track| track.title.is_some()) {
                source_note = Some("CD-Text で曲名を取得".to_string());
                log.push("CD-Text: 曲名が入っていた。".to_string());
            } else {
                log.push("CD-Text: 曲名は入っていなかった。".to_string());
            }
        }
        Err(_) => log.push("CD-Text: 読めなかった。".to_string()),
    }
    unsafe { CloseHandle(handle) };
    if tracks.iter().all(|track| track.title.is_none()) {
        source_note = lookup_musicbrainz(&mut tracks, &mut log);
    }
    if tracks.iter().all(|track| track.title.is_none()) {
        if let Some(note) = lookup_gnudb(&mut tracks, &mut log) {
            source_note = Some(note);
        }
    }
    Ok(CdInfo {
        tracks,
        source_note,
        log,
    })
}

fn read_cdtext(handle: isize) -> Result<Vec<u8>, u32> {
    let input = [0x05u8, 0, 0, 0];
    let mut output = vec![0u8; 64 * 1024];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_CDROM_READ_TOC_EX,
            input.as_ptr(),
            input.len() as u32,
            output.as_mut_ptr(),
            output.len() as u32,
            &mut returned,
            core::ptr::null_mut(),
        )
    };
    if ok == 0 || returned < 22 {
        return Err(unsafe { GetLastError() });
    }
    output.truncate(returned as usize);
    Ok(output)
}

fn apply_cdtext(tracks: &mut [CdTrack], raw: &[u8]) {
    let titles = cdtext_strings(raw, 0x80);
    let artists = cdtext_strings(raw, 0x81);
    let album = titles.first().cloned().unwrap_or_default();
    let album_artist = artists.first().cloned().unwrap_or_default();
    for track in tracks.iter_mut() {
        let index = track.number as usize;
        track.album = nonempty(if album.is_empty() { None } else { Some(album.clone()) });
        track.title = titles.get(index).and_then(|text| nonempty(Some(text.clone())));
        let artist = artists
            .get(index)
            .cloned()
            .filter(|text| !text.is_empty())
            .or_else(|| nonempty(Some(album_artist.clone())));
        track.artist = artist;
    }
}

/// MusicBrainz の Disc ID を作るための元文字列。
/// 先頭トラック番号・最終トラック番号 (各2桁16進) + 100個のオフセット (各8桁16進)。
/// [0] はリードアウト、[1..] は各トラックの開始オフセット。
/// ここで使う `lba` / `leadout` は TOC の MSF をフレーム数に換算した絶対値
/// (1曲目は 0:02:00 = 150 フレームから始まる) で、MusicBrainz の求める
/// オフセットはそのままこの値。150 を足してはいけない (二重計算になる)。
fn disc_id_source(tracks: &[CdTrack]) -> Option<String> {
    let first = tracks.first()?;
    if first.leadout == 0 || tracks.is_empty() {
        return None;
    }
    let mut source = format!("{:02X}{:02X}", tracks.first()?.number, tracks.last()?.number);
    let mut offsets = vec![0u32; 100];
    offsets[0] = first.leadout;
    for track in tracks {
        let index = track.number as usize;
        if index < 100 {
            offsets[index] = track.lba;
        }
    }
    for offset in offsets {
        source.push_str(&format!("{offset:08X}"));
    }
    Some(source)
}

/// MusicBrainz Disc ID (SHA-1 を MusicBrainz 方式の Base64 にしたもの)。
/// MusicBrainz の Base64 は独自の末尾3文字を使う: '+' → '.'、'/' → '_'、'=' → '-'。
pub fn musicbrainz_disc_id(tracks: &[CdTrack]) -> Option<String> {
    use base64::Engine;
    use sha1::Digest;
    let source = disc_id_source(tracks)?;
    let digest = sha1::Sha1::digest(source.as_bytes());
    let encoded = base64::engine::general_purpose::STANDARD.encode(digest);
    Some(
        encoded
            .replace('+', ".")
            .replace('/', "_")
            .replace('=', "-"),
    )
}

fn musicbrainz_get(url: &str) -> Result<serde_json::Value, String> {
    let output = std::process::Command::new("curl.exe")
        .args([
            "-fsS",
            "-m",
            "20",
            "-A",
            "shizuku-ripper/0.1 ( https://github.com/liru55/shizuku-ripper )",
            url,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("curl を起動できなかった: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("理由不明");
        return Err(format!(
            "HTTP取得に失敗した (コード {}): {}",
            output.status.code().unwrap_or(-1),
            detail
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if !text.trim_start().starts_with('{') {
        return Err("JSONじゃない応答が返った。".to_string());
    }
    serde_json::from_str::<serde_json::Value>(text.trim())
        .map_err(|err| format!("応答JSONを読めなかった: {err}"))
}

/// freedb 形式の Disc ID を計算する (gnudb 用)。
fn freedb_disc_id(tracks: &[CdTrack]) -> Option<String> {
    let first = tracks.first()?;
    let mut checksum: u64 = 0;
    for track in tracks {
        let mut seconds = (track.lba / 75) as u64;
        while seconds > 0 {
            checksum += seconds % 10;
            seconds /= 10;
        }
    }
    let total = (first.leadout / 75).saturating_sub(first.lba / 75) as u64;
    let id = ((checksum % 255) << 24) | ((total & 0xffff) << 8) | tracks.len() as u64;
    Some(format!("{id:08x}"))
}

fn gnudb_get(query: &str) -> Result<String, String> {
    let url = format!(
        "https://gnudb.gnudb.org/~cddb/cddb.cgi?{query}&hello=shizuku+localhost+shizuku-ripper+0.1&proto=6"
    );
    let output = std::process::Command::new("curl.exe")
        .args(["-fsS", "-m", "20", &url])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("curl を起動できなかった: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "HTTP取得に失敗した (コード {})",
            output.status.code().unwrap_or(-1)
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// gnudb (freedb) で曲名を探す。MusicBrainz で見つからなかったときの予備。
fn lookup_gnudb(tracks: &mut [CdTrack], log: &mut Vec<String>) -> Option<String> {
    let disc_id = freedb_disc_id(tracks)?;
    log.push(format!("gnudb: freedb Disc ID は {disc_id}"));
    let first = tracks.first()?;
    let mut query = format!("cmd=cddb+query+{disc_id}+{}", tracks.len());
    for track in tracks.iter() {
        query.push('+');
        query.push_str(&(track.lba / 75).to_string());
    }
    query.push('+');
    query.push_str(&(first.leadout / 75).to_string());
    let found = match gnudb_get(&query) {
        Ok(text) => text,
        Err(err) => {
            log.push(format!("gnudb: 検索が失敗した。{err}"));
            return None;
        }
    };
    let mut lines = found.lines();
    let first_line = lines.next().unwrap_or("").trim().to_string();
    let (category, matched_id) = if let Some(rest) = first_line.strip_prefix("200 ") {
        let mut parts = rest.splitn(3, ' ');
        (parts.next()?.to_string(), parts.next()?.to_string())
    } else if first_line.starts_with("211") || first_line.starts_with("210") {
        let line = lines.find(|line| {
            let line = line.trim();
            !line.is_empty() && line != "."
        })?;
        let mut parts = line.trim().splitn(3, ' ');
        (parts.next()?.to_string(), parts.next()?.to_string())
    } else {
        log.push(format!("gnudb: 一致なし ({first_line})"));
        return None;
    };
    log.push(format!(
        "gnudb: ヒットした。カテゴリ {category} / ID {matched_id} を読む。"
    ));
    let read = gnudb_get(&format!("cmd=cddb+read+{category}+{matched_id}")).ok()?;
    let mut album_artist: Option<String> = None;
    let mut album_title: Option<String> = None;
    for line in read.lines() {
        if let Some(value) = line.strip_prefix("DTITLE=") {
            if let Some((artist, title)) = value.split_once(" / ") {
                album_artist = Some(artist.trim().to_string());
                album_title = Some(title.trim().to_string());
            } else {
                album_title = Some(value.trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("TTITLE") {
            if let Some((num, title)) = rest.split_once('=') {
                if let Ok(index) = num.trim().parse::<usize>() {
                    if let Some(track) = tracks.get_mut(index) {
                        track.title = Some(title.trim().to_string());
                    }
                }
            }
        }
    }
    for track in tracks.iter_mut() {
        if track.artist.is_none() {
            track.artist = album_artist.clone();
        }
        if track.album.is_none() {
            track.album = album_title.clone();
        }
    }
    if tracks.iter().any(|track| track.title.is_some()) {
        log.push("gnudb: 曲名を反映した。".to_string());
        Some(format!("gnudb で曲名を取得 (freedb ID: {disc_id})"))
    } else {
        log.push("gnudb: エントリはあったけど曲名が空だった。".to_string());
        None
    }
}

/// CDスタブ (簡易登録データ) の曲名を反映する。反映できたら true。
fn apply_cdstub(tracks: &mut [CdTrack], stub: &serde_json::Value) -> bool {
    let stub_tracks = match stub.get("tracks").and_then(|value| value.as_array()) {
        Some(list) if list.len() == tracks.len() => list.clone(),
        _ => return false,
    };
    let album = stub
        .get("title")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let artist = stub
        .get("artist")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let mut any = false;
    for (track, stub_track) in tracks.iter_mut().zip(stub_tracks.iter()) {
        if let Some(title) = stub_track.get("title").and_then(|value| value.as_str()) {
            if !title.trim().is_empty() {
                track.title = Some(title.trim().to_string());
                any = true;
            }
        }
        let track_artist = stub_track
            .get("artist")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .or_else(|| (!artist.is_empty()).then(|| artist.clone()));
        if track.artist.is_none() {
            track.artist = track_artist;
        }
        if track.album.is_none() && !album.is_empty() {
            track.album = Some(album.clone());
        }
    }
    any
}

fn apply_release(tracks: &mut [CdTrack], release: &serde_json::Value, disc_id: Option<&str>) {
    let album = release
        .get("title")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let artist = release
        .get("artist-credit")
        .and_then(|value| value.as_array())
        .map(|credits| {
            credits
                .iter()
                .filter_map(|credit| {
                    let name = credit.get("name")?.as_str()?;
                    let join = credit
                        .get("joinphrase")
                        .and_then(|value| value.as_str())
                        .unwrap_or("");
                    Some(format!("{name}{join}"))
                })
                .collect::<String>()
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    let media_list = release
        .get("media")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    // Disc ID が一致するメディアを最優先、次にトラック数が一致するもの
    let chosen = disc_id
        .and_then(|id| {
            media_list.iter().find(|media| {
                media
                    .get("discs")
                    .and_then(|value| value.as_array())
                    .map(|discs| {
                        discs
                            .iter()
                            .any(|disc| disc.get("id").and_then(|v| v.as_str()) == Some(id))
                    })
                    .unwrap_or(false)
            })
        })
        .or_else(|| {
            media_list.iter().find(|media| {
                media.get("track-count").and_then(|v| v.as_u64()).unwrap_or(0) as usize
                    == tracks.len()
            })
        })
        .or_else(|| media_list.first());
    let names = chosen
        .and_then(|media| media.get("tracks"))
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    for track in tracks.iter_mut() {
        if !album.is_empty() {
            track.album = Some(album.clone());
        }
        if !artist.is_empty() {
            track.artist = Some(artist.clone());
        }
        if let Some(title) = names.iter().find_map(|item| {
            let position = item.get("position").and_then(|value| value.as_u64())? as u8;
            if position != track.number {
                return None;
            }
            item.get("title")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        }) {
            track.title = Some(title);
        }
    }
}

fn release_summary(release: &serde_json::Value) -> String {
    let title = release
        .get("title")
        .and_then(|value| value.as_str())
        .unwrap_or("(タイトル不明)");
    let artist = release
        .get("artist-credit")
        .and_then(|value| value.as_array())
        .and_then(|credits| credits.first())
        .and_then(|credit| credit.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if artist.is_empty() {
        title.to_string()
    } else {
        format!("{artist} / {title}")
    }
}

/// MusicBrainz で曲名を探す。まず正式な Disc ID で引き、ダメなら TOC 検索に落とす。
/// 過程は log に残す。見つかったら出どころメモを返す。
fn lookup_musicbrainz(tracks: &mut [CdTrack], log: &mut Vec<String>) -> Option<String> {
    let disc_id = musicbrainz_disc_id(tracks);
    match &disc_id {
        Some(id) => log.push(format!("MusicBrainz: Disc ID は {id}")),
        None => log.push("MusicBrainz: Disc ID を作れなかった。".to_string()),
    }
    if let Some(id) = &disc_id {
        let url = format!(
            "https://musicbrainz.org/ws/2/discid/{id}?inc=artists+recordings&fmt=json"
        );
        log.push("MusicBrainz: Disc IDで検索中。".to_string());
        match musicbrainz_get(&url) {
            Ok(json) => {
                if let Some(stub) = json.get("cdstub").cloned() {
                    log.push("MusicBrainz: リリースは無いけど CDスタブが見つかった。".to_string());
                    if apply_cdstub(tracks, &stub) {
                        log.push("MusicBrainz: CDスタブの曲名を反映した。".to_string());
                        return Some("MusicBrainz のCDスタブで曲名を取得".to_string());
                    }
                }
                let releases = json
                    .get("releases")
                    .and_then(|value| value.as_array())
                    .cloned()
                    .unwrap_or_default();
                log.push(format!(
                    "MusicBrainz: Disc IDの候補は {} 件。",
                    releases.len()
                ));
                if let Some(release) = releases.first().cloned() {
                    log.push(format!(
                        "MusicBrainz: 候補の先頭は「{}」。",
                        release_summary(&release)
                    ));
                    apply_release(tracks, &release, Some(id));
                    if tracks.iter().any(|track| track.title.is_some()) {
                        log.push("MusicBrainz: 曲名を反映した。".to_string());
                        return Some(format!("MusicBrainz で曲名を取得 (Disc ID: {id})"));
                    }
                    log.push("MusicBrainz: 候補はあったけど曲名を反映できなかった。".to_string());
                }
            }
            Err(err) => log.push(format!("MusicBrainz: Disc ID検索が失敗した。{err}")),
        }
    }
    // フォールバック: TOC からの近似検索
    let first = tracks.first()?;
    let mut toc = format!("1+{}+{}", tracks.len(), first.leadout);
    for track in tracks.iter() {
        toc.push('+');
        toc.push_str(&track.lba.to_string());
    }
    let url =
        format!("https://musicbrainz.org/ws/2/discid/-?toc={toc}&inc=artists+recordings&fmt=json");
    log.push("MusicBrainz: TOCで近似検索中。".to_string());
    match musicbrainz_get(&url) {
        Ok(json) => {
            let releases = json
                .get("releases")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            log.push(format!(
                "MusicBrainz: TOC検索の候補は {} 件。",
                releases.len()
            ));
            let release = releases
                .iter()
                .find(|release| {
                    release
                        .get("media")
                        .and_then(|value| value.as_array())
                        .and_then(|media| media.first())
                        .and_then(|media| media.get("track-count"))
                        .and_then(|value| value.as_u64())
                        .unwrap_or(0) as usize
                        == tracks.len()
                })
                .or_else(|| releases.first())
                .cloned();
            if let Some(release) = release {
                log.push(format!(
                    "MusicBrainz: 使う候補は「{}」。",
                    release_summary(&release)
                ));
                apply_release(tracks, &release, disc_id.as_deref());
                if tracks.iter().any(|track| track.title.is_some()) {
                    log.push("MusicBrainz: 曲名を反映した。".to_string());
                    return Some("MusicBrainz で曲名を取得 (TOC検索)".to_string());
                }
                log.push("MusicBrainz: 候補はあったけど曲名を反映できなかった。".to_string());
            }
        }
        Err(err) => log.push(format!("MusicBrainz: TOC検索が失敗した。{err}")),
    }
    None
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn cdtext_strings(raw: &[u8], pack_type: u8) -> Vec<String> {
    if raw.len() < 4 {
        return Vec::new();
    }
    let declared = u16::from_be_bytes([raw[0], raw[1]]) as usize + 2;
    let end = declared.min(raw.len());
    let mut parts = Vec::new();
    let mut offset = 4;
    while offset + 18 <= end {
        let pack = &raw[offset..offset + 18];
        offset += 18;
        if pack[0] != pack_type {
            continue;
        }
        let seq = pack[2];
        let unicode = pack[3] & 0x80 != 0;
        parts.push((seq, unicode, pack[4..16].to_vec()));
    }
    parts.sort_by_key(|(seq, _, _)| *seq);
    let unicode = parts.iter().any(|(_, flag, _)| *flag);
    let mut bytes = Vec::new();
    for (_, _, text) in parts {
        bytes.extend(text);
    }
    split_cdtext(&bytes, unicode)
}

fn split_cdtext(bytes: &[u8], unicode: bool) -> Vec<String> {
    if unicode {
        let units: Vec<u16> = bytes
            .chunks(2)
            .filter(|pair| pair.len() == 2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units)
            .split('\0')
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .collect();
    }
    let mut texts = Vec::new();
    for piece in bytes.split(|byte| *byte == 0) {
        if piece.is_empty() || piece.iter().all(|byte| *byte == b' ') {
            continue;
        }
        texts.push(decode_cd_bytes(piece));
    }
    texts
}

fn decode_cd_bytes(bytes: &[u8]) -> String {
    if bytes.iter().any(|byte| *byte >= 0x80) {
        decode_sjis(bytes).unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
    } else {
        String::from_utf8_lossy(bytes).trim().to_string()
    }
}

fn decode_sjis(bytes: &[u8]) -> Option<String> {
    let mut wide = vec![0u16; bytes.len() + 1];
    let wrote = unsafe {
        MultiByteToWideChar(
            932,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            wide.as_mut_ptr(),
            wide.len() as i32,
        )
    };
    if wrote <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&wide[..wrote as usize]).trim().to_string())
}

fn parse_toc(output: &[u8]) -> Result<Vec<CdTrack>, String> {
    if output.len() < 4 {
        return Err("CD の目次が短すぎる。".into());
    }
    let first = output[2];
    let last = output[3];
    if first == 0 || last < first {
        return Ok(Vec::new());
    }
    let mut points = Vec::new();
    let count = ((output.len() - 4) / 8).min(100);
    for index in 0..count {
        let entry = &output[4 + index * 8..4 + (index + 1) * 8];
        let number = entry[2];
        if number == 0 {
            continue;
        }
        let control = entry[1] & 0x0f;
        let frames = msf_frames(&entry[4..8]);
        points.push((number, control, frames));
        if number == 0xAA {
            break;
        }
    }
    let leadout = points
        .iter()
        .find(|(number, _, _)| *number == 0xAA)
        .map(|(_, _, frames)| *frames)
        .unwrap_or(0);
    let Some(origin) = points.iter().find(|(number, control, _)| *number != 0xAA && control & 0x04 == 0).map(|(_, _, frames)| *frames) else {
        return Ok(Vec::new());
    };
    let mut tracks = Vec::new();
    for index in 0..points.len() {
        let (number, control, frames) = points[index];
        if number == 0xAA || control & 0x04 != 0 {
            continue;
        }
        let end = points[index + 1..]
            .iter()
            .find(|(next, _, _)| *next == number + 1 || *next == 0xAA)
            .map(|(_, _, frame)| *frame)
            .unwrap_or(frames);
        let duration = end.saturating_sub(frames);
        if duration == 0 {
            continue;
        }
        tracks.push(CdTrack {
            number,
            start_sec: (frames.saturating_sub(origin) as f64) / 75.0,
            duration_sec: duration as f64 / 75.0,
            title: None,
            artist: None,
            album: None,
            lba: frames,
            leadout,
        });
    }
    Ok(tracks)
}

fn msf_frames(address: &[u8]) -> u32 {
    let minute = u32::from(address[1]);
    let second = u32::from(address[2]);
    let frame = u32::from(address[3]);
    (minute * 60 + second) * 75 + frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_freedb_disc_id() {
        // オフセット 2秒/225秒、リードアウト 450秒、2曲。
        // チェックサム = (2) + (2+2+5) = 11、合計 = 448秒。
        // id = (11 << 24) | (448 << 8) | 2 = 0x0b01c002
        let mut tracks = Vec::new();
        for (index, lba) in [150u32, 16_875].iter().enumerate() {
            tracks.push(CdTrack {
                number: (index + 1) as u8,
                start_sec: 0.0,
                duration_sec: 225.0,
                title: None,
                artist: None,
                album: None,
                lba: *lba,
                leadout: 33_750,
            });
        }
        assert_eq!(freedb_disc_id(&tracks).as_deref(), Some("0b01c002"));
    }

    #[test]
    fn applies_cdstub_titles() {
        let mut tracks = Vec::new();
        for index in 0..2u8 {
            tracks.push(CdTrack {
                number: index + 1,
                start_sec: 0.0,
                duration_sec: 100.0,
                title: None,
                artist: None,
                album: None,
                lba: 150,
                leadout: 33_750,
            });
        }
        let stub = serde_json::json!({
            "artist": "合唱団",
            "title": "歌のアルバム",
            "tracks": [
                {"title": "一曲目"},
                {"title": "二曲目", "artist": "ソロ"}
            ]
        });
        assert!(apply_cdstub(&mut tracks, &stub));
        assert_eq!(tracks[0].title.as_deref(), Some("一曲目"));
        assert_eq!(tracks[0].artist.as_deref(), Some("合唱団"));
        assert_eq!(tracks[1].artist.as_deref(), Some("ソロ"));
        assert_eq!(tracks[1].album.as_deref(), Some("歌のアルバム"));
    }

    #[test]
    fn parses_two_audio_tracks() {
        let mut toc = vec![0u8; 4 + 8 * 3];
        toc[2] = 1;
        toc[3] = 2;
        let rows = [
            (1u8, 0u8, [0, 0, 2, 0]),
            (2, 0, [0, 3, 2, 0]),
            (0xAA, 0, [0, 5, 2, 0]),
        ];
        for (index, (number, control, address)) in rows.iter().enumerate() {
            let entry = &mut toc[4 + index * 8..4 + (index + 1) * 8];
            entry[1] = *control;
            entry[2] = *number;
            entry[4..8].copy_from_slice(address);
        }
        let tracks = parse_toc(&toc).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].number, 1);
        assert!((tracks[0].start_sec - 0.0).abs() < 0.01);
        assert!((tracks[0].duration_sec - 180.0).abs() < 0.01);
        assert!((tracks[1].start_sec - 180.0).abs() < 0.01);
        assert!((tracks[1].duration_sec - 120.0).abs() < 0.01);
    }

    #[test]
    fn builds_musicbrainz_disc_id() {
        let mut tracks = Vec::new();
        for (index, lba) in [150u32, 16_875, 33_750].iter().enumerate() {
            tracks.push(CdTrack {
                number: (index + 1) as u8,
                start_sec: 0.0,
                duration_sec: 225.0,
                title: None,
                artist: None,
                album: None,
                lba: *lba,
                leadout: 50_625,
            });
        }
        let source = disc_id_source(&tracks).expect("source");
        // 先頭01・最終03 + リードアウト(50625=0xC5E1) が先頭オフセット。
        // オフセットは絶対フレーム数のまま (150 を足さない)。
        assert!(source.starts_with("01030000C5E1"));
        assert_eq!(source.len(), 4 + 100 * 8);
        let id = musicbrainz_disc_id(&tracks).expect("disc id");
        assert_eq!(id.len(), 28);
        assert!(id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_')));
        // 決定的であること
        assert_eq!(id, musicbrainz_disc_id(&tracks).unwrap());
    }

    #[test]
    fn musicbrainz_disc_id_matches_registered_gunka_disc_1() {
        // 軍歌大全集 Disc 1 (21曲) の実 TOC。MusicBrainz に登録済みの
        // Disc ID X7wLrtisg_kN4sROHvsO.qGWbz4- と一致すること。
        // オフセットは MusicBrainz API (ws/2/discid) が返す値そのまま。
        let offsets = [
            150u32, 14_339, 31_896, 47_329, 63_822, 74_377, 90_832, 99_867, 111_797, 126_518,
            146_149, 176_694, 192_045, 206_046, 221_114, 232_444, 253_352, 265_880, 276_496,
            290_528, 306_597,
        ];
        let mut tracks = Vec::new();
        for (index, lba) in offsets.iter().enumerate() {
            tracks.push(CdTrack {
                number: (index + 1) as u8,
                start_sec: 0.0,
                duration_sec: 0.0,
                title: None,
                artist: None,
                album: None,
                lba: *lba,
                leadout: 319_108,
            });
        }
        assert_eq!(
            musicbrainz_disc_id(&tracks).as_deref(),
            Some("X7wLrtisg_kN4sROHvsO.qGWbz4-")
        );
    }

    #[test]
    fn reads_album_and_track_titles() {
        let mut raw = vec![0u8; 4 + 18];
        raw[0] = 0;
        raw[1] = 20;
        raw[4] = 0x80;
        raw[5] = 0;
        raw[6] = 0;
        raw[7] = 0;
        raw[8..17].copy_from_slice(b"Album\0T1\0");
        let texts = cdtext_strings(&raw, 0x80);
        assert_eq!(texts, vec!["Album".to_string(), "T1".to_string()]);
    }
}

// ---------- MusicBrainz への登録 ----------

/// cdtoc/attach 用の TOC 文字列 ("1 曲数 リードアウト 各トラックの開始フレーム")
pub fn cdtoc_param(tracks: &[CdTrack]) -> Option<String> {
    let first = tracks.first()?;
    if first.leadout == 0 {
        return None;
    }
    let mut parts = vec!["1".to_string(), tracks.len().to_string(), first.leadout.to_string()];
    for track in tracks {
        parts.push(track.lba.to_string());
    }
    Some(parts.join(" "))
}

/// Disc ID を既存リリースへ紐付ける / 新規リリースを始めるための公式フロー URL。
/// Picard の「Submit disc ID」と同じ入口。
pub fn attach_url(tracks: &[CdTrack]) -> Option<String> {
    let toc = cdtoc_param(tracks)?;
    Some(format!(
        "https://musicbrainz.org/cdtoc/attach?toc={}",
        toc.replace(' ', "%20")
    ))
}

/// Disc ID の情報ページ URL
pub fn cdtoc_page_url(tracks: &[CdTrack]) -> Option<String> {
    let id = musicbrainz_disc_id(tracks)?;
    Some(format!("https://musicbrainz.org/cdtoc/{id}"))
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 新規リリース登録の下書き HTML。
/// 開くと MusicBrainz のリリース追加画面へ、入力済みの内容を POST で渡す。
/// 最終確認と送信はブラウザ側で本人が行う。
pub fn seed_html(tracks: &[CdTrack], album: &str, artist: &str) -> String {
    let mut fields = String::new();
    let mut field = |name: &str, value: &str| {
        if !value.trim().is_empty() {
            fields.push_str(&format!(
                "<input type=\"hidden\" name=\"{}\" value=\"{}\">\n",
                html_escape(name),
                html_escape(value)
            ));
        }
    };
    field("name", album);
    field("artist_credit.names.0.name", artist);
    field("artist_credit.names.0.artist.name", artist);
    field("mediums.0.format", "CD");
    field("language", "jpn");
    field("script", "Jpan");
    field("status", "official");
    field("type", "Album");
    if let Some(id) = musicbrainz_disc_id(tracks) {
        field(
            "edit_note",
            &format!("Seeded by shizuku-ripper. Disc ID: {id}"),
        );
    }
    for (index, track) in tracks.iter().enumerate() {
        field(
            &format!("mediums.0.track.{index}.number"),
            &track.number.to_string(),
        );
        if let Some(title) = &track.title {
            field(&format!("mediums.0.track.{index}.name"), title);
        }
        let millis = (track.duration_sec * 1000.0).round() as u64;
        field(
            &format!("mediums.0.track.{index}.length"),
            &millis.to_string(),
        );
        if let Some(track_artist) = &track.artist {
            if artist.is_empty() || track_artist != artist {
                field(
                    &format!("mediums.0.track.{index}.artist_credit.names.0.name"),
                    track_artist,
                );
            }
        }
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"ja\"><head><meta charset=\"utf-8\">\
<title>MusicBrainz へ登録 - しずくリッパー</title></head>\n\
<body style=\"background:#05060f;color:#e8f6ff;font-family:sans-serif;padding:8% 12%\" onload=\"document.getElementById('seed').submit()\">\n\
<p style=\"text-align:center\">MusicBrainz のリリース追加画面へ進みます。そのまま待ってね。</p>\n\
<div style=\"max-width:560px;margin:24px auto;line-height:1.9;font-size:14px\">\n\
<p>MusicBrainz側でやることはこれだけ:</p>\n\
<ol>\n\
<li>ログインする（まだなら右上から）。</li>\n\
<li>確認画面が出たら、内容を見てそのまま進める。</li>\n\
<li>Recordings のタブは、新規作成のままでOK。</li>\n\
<li>最後の Edit Note タブで、ノートが入っているのを確認して Enter edit を押す。</li>\n\
<li>登録できたら、このCDの Disc ID は後からでも紐付けられる（アプリの「Disc IDを紐付ける」ボタン）。</li>\n\
</ol>\n\
</div>\n\
<form id=\"seed\" method=\"post\" action=\"https://musicbrainz.org/release/add\" accept-charset=\"UTF-8\">\n\
{fields}\
<p style=\"text-align:center\"><button type=\"submit\" style=\"background:#ff7ad9;border:none;border-radius:10px;padding:12px 28px;font-size:16px;cursor:pointer\">自動で進まないときはここを押す</button></p>\n\
</form>\n</body></html>\n"
    )
}

#[cfg(test)]
mod submit_tests {
    use super::*;

    fn sample_tracks() -> Vec<CdTrack> {
        [150u32, 16_875]
            .iter()
            .enumerate()
            .map(|(index, lba)| CdTrack {
                number: (index + 1) as u8,
                start_sec: 0.0,
                duration_sec: 225.0,
                title: Some(format!("曲{}", index + 1)),
                artist: Some("誰か & 仲間".into()),
                album: Some("アルバム \"改\"".into()),
                lba: *lba,
                leadout: 33_750,
            })
            .collect()
    }

    #[test]
    fn builds_cdtoc_param_and_attach_url() {
        let tracks = sample_tracks();
        assert_eq!(cdtoc_param(&tracks).unwrap(), "1 2 33750 150 16875");
        let url = attach_url(&tracks).unwrap();
        assert_eq!(
            url,
            "https://musicbrainz.org/cdtoc/attach?toc=1%202%2033750%20150%2016875"
        );
        assert!(cdtoc_page_url(&tracks)
            .unwrap()
            .starts_with("https://musicbrainz.org/cdtoc/"));
    }

    #[test]
    fn seed_html_escapes_and_includes_tracks() {
        let tracks = sample_tracks();
        let html = seed_html(&tracks, "アルバム \"改\"", "誰か & 仲間");
        assert!(html.contains("action=\"https://musicbrainz.org/release/add\""));
        assert!(html.contains("アルバム &quot;改&quot;"));
        assert!(html.contains("誰か &amp; 仲間"));
        assert!(html.contains("mediums.0.track.1.length"));
        assert!(html.contains("value=\"225000\""));
        assert!(html.contains("Disc ID:"));
    }
}
