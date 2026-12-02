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

pub fn read_audio_tracks(root: &Path) -> Result<Vec<CdTrack>, String> {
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

unsafe fn read_toc(device: &[u16]) -> Result<Vec<CdTrack>, String> {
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
    if let Ok(text) = read_cdtext(handle) {
        apply_cdtext(&mut tracks, &text);
    }
    unsafe { CloseHandle(handle) };
    if tracks.iter().all(|track| track.title.is_none()) {
        lookup_musicbrainz(&mut tracks);
    }
    Ok(tracks)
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

fn lookup_musicbrainz(tracks: &mut [CdTrack]) {
    let Some(first) = tracks.first() else {
        return;
    };
    if first.leadout == 0 {
        return;
    }
    let mut toc = format!("1+{}+{}", tracks.len(), first.leadout);
    for track in tracks.iter() {
        toc.push('+');
        toc.push_str(&track.lba.to_string());
    }
    let url = format!("https://musicbrainz.org/ws/2/discid/-?toc={toc}&inc=artists+recordings&fmt=json");
    let output = std::process::Command::new("curl.exe")
        .args([
            "-fsS",
            "-m",
            "20",
            "-A",
            "dvdrip/0.1 (personal music backup)",
            &url,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(output) = output else {
        return;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    if !text.trim_start().starts_with('{') {
        return;
    }
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text.trim()) else {
        return;
    };
    let Some(release) = json
        .get("releases")
        .and_then(|value| value.as_array())
        .and_then(|releases| {
            releases.iter().find(|release| media_track_count(release) == tracks.len())
                .or_else(|| releases.first())
        })
    else {
        return;
    };
    let album = release.get("title").and_then(|value| value.as_str()).unwrap_or("").trim().to_string();
    let artist = release
        .get("artist-credit")
        .and_then(|value| value.as_array())
        .and_then(|credits| credits.first())
        .and_then(|credit| credit.get("name"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let names = release
        .get("media")
        .and_then(|value| value.as_array())
        .and_then(|media| media.first())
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
            item.get("title").and_then(|value| value.as_str()).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string)
        }) {
            track.title = Some(title);
        }
    }
}

fn media_track_count(release: &serde_json::Value) -> usize {
    release
        .get("media")
        .and_then(|value| value.as_array())
        .and_then(|media| media.first())
        .and_then(|media| media.get("track-count"))
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize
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
