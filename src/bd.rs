use std::fs;
use std::path::{Path, PathBuf};

/// Blu-ray (BDMV) のプレイリスト情報。
/// MPLS ファイルを自前で解析して作る。45kHz クロック基準。

pub const CLOCK: f64 = 45_000.0;

#[derive(Clone, Debug)]
pub struct BdClip {
    /// STREAM フォルダ内のファイル名の数字部分 (例: "00001")
    pub name: String,
    pub in_time: u32,
    pub out_time: u32,
}

impl BdClip {
    pub fn duration_sec(&self) -> f64 {
        f64::from(self.out_time.saturating_sub(self.in_time)) / CLOCK
    }
}

#[derive(Clone, Debug)]
pub struct BdPlaylist {
    /// MPLS のファイル番号 (例: 00001.mpls -> 1)
    pub number: u16,
    pub clips: Vec<BdClip>,
    pub duration_sec: Option<u32>,
    /// チャプター開始位置 (プレイリスト先頭からの秒数)。先頭は 0.0。
    pub chapter_offsets_sec: Vec<f64>,
}

impl BdPlaylist {
    pub fn chapters(&self) -> u16 {
        self.chapter_offsets_sec.len().max(1) as u16
    }

    pub fn label(&self) -> String {
        let length = self
            .duration_sec
            .map(crate::ifo::format_duration)
            .unwrap_or_else(|| "時間不明".to_string());
        format!(
            "プレイリスト {:05}    {}    {} チャプター    {} クリップ",
            self.number,
            length,
            self.chapters(),
            self.clips.len()
        )
    }

    /// 時間を除いた表示 (時間は右寄せで別に出す)
    pub fn label_main(&self) -> String {
        format!(
            "プレイリスト {:05}    {} チャプター    {} クリップ",
            self.number,
            self.chapters(),
            self.clips.len()
        )
    }

    /// チャプター番号 (1 始まり) の開始秒と長さ。
    pub fn chapter_range(&self, chapter: u16) -> Option<(f64, f64)> {
        if chapter == 0 {
            return None;
        }
        let index = (chapter - 1) as usize;
        let start = *self.chapter_offsets_sec.get(index)?;
        let total = f64::from(self.duration_sec?);
        let end = self
            .chapter_offsets_sec
            .get(index + 1)
            .copied()
            .unwrap_or(total);
        Some((start, (end - start).max(0.0)))
    }
}

pub fn bdmv_dir(root: &Path) -> PathBuf {
    root.join("BDMV")
}

pub fn has_aacs(root: &Path) -> bool {
    root.join("AACS").is_dir() || bdmv_dir(root).join("AACS").is_dir()
}

fn be16(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*buf.get(off)?, *buf.get(off + 1)?]))
}

fn be32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes([
        *buf.get(off)?,
        *buf.get(off + 1)?,
        *buf.get(off + 2)?,
        *buf.get(off + 3)?,
    ]))
}

struct PlayItem {
    clip: BdClip,
    /// この PlayItem がプレイリスト時間軸で始まる秒
    timeline_start: f64,
}

fn parse_mpls(data: &[u8], number: u16) -> Option<BdPlaylist> {
    if data.len() < 52 || &data[0..4] != b"MPLS" {
        return None;
    }
    let playlist_start = be32(data, 8)? as usize;
    let mark_start = be32(data, 12)? as usize;

    // --- PlayList ---
    let pl = &data.get(playlist_start..)?;
    let item_count = be16(pl, 6)? as usize;
    let mut items: Vec<PlayItem> = Vec::new();
    let mut pos = 10usize; // length(4) + reserved(1) + reserved(1) ではなく: length4 + reserved2 + items2 + subpaths2 = 10
    let mut timeline = 0.0f64;
    for _ in 0..item_count {
        let len = be16(pl, pos)? as usize;
        let body = pl.get(pos + 2..pos + 2 + len)?;
        if body.len() < 34 {
            return None;
        }
        let name = String::from_utf8_lossy(&body[0..5]).trim().to_string();
        // body: name(5) + codec(4) + flags(2) + STC id(1) + IN(4) + OUT(4)
        let in_time = be32(body, 12)?;
        let out_time = be32(body, 16)?;
        let clip = BdClip {
            name,
            in_time,
            out_time,
        };
        let duration = clip.duration_sec();
        items.push(PlayItem {
            clip,
            timeline_start: timeline,
        });
        timeline += duration;
        pos += 2 + len;
    }
    if items.is_empty() {
        return None;
    }
    let total_sec = timeline;

    // --- PlayListMark (チャプター) ---
    let mut offsets: Vec<f64> = Vec::new();
    if mark_start > 0 {
        if let Some(marks) = data.get(mark_start..) {
            if let Some(count) = be16(marks, 4) {
                let mut mpos = 6usize;
                for _ in 0..count {
                    let Some(mark) = marks.get(mpos..mpos + 14) else {
                        break;
                    };
                    // entry: reserved(1) + mark_type(1) + play_item_ref(2) + stamp(4) + pid(2) + duration(4)
                    let mark_type = mark[1];
                    let item_ref = be16(mark, 2).unwrap_or(0) as usize;
                    let stamp = be32(mark, 4).unwrap_or(0);
                    if mark_type == 1 {
                        if let Some(item) = items.get(item_ref) {
                            let within =
                                f64::from(stamp.saturating_sub(item.clip.in_time)) / CLOCK;
                            let offset = item.timeline_start + within;
                            if offset >= 0.0 && offset <= total_sec {
                                offsets.push(offset);
                            }
                        }
                    }
                    mpos += 14;
                }
            }
        }
    }
    offsets.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    offsets.dedup_by(|a, b| (*a - *b).abs() < 0.5);
    if offsets.is_empty() || offsets[0] > 1.0 {
        offsets.insert(0, 0.0);
    } else {
        offsets[0] = 0.0;
    }

    Some(BdPlaylist {
        number,
        clips: items.into_iter().map(|item| item.clip).collect(),
        duration_sec: Some(total_sec.round() as u32),
        chapter_offsets_sec: offsets,
    })
}

/// BDMV フォルダからプレイリスト一覧を読む。
/// 短すぎるもの (メニューや警告など) を除き、長い順に返す。
pub fn read_playlists(bdmv: &Path) -> Result<Vec<BdPlaylist>, String> {
    let playlist_dir = bdmv.join("PLAYLIST");
    if !bdmv.join("index.bdmv").is_file() {
        return Err("index.bdmv が見つからない。Blu-ray の BDMV じゃないみたい。".into());
    }
    let entries = fs::read_dir(&playlist_dir)
        .map_err(|err| format!("PLAYLIST フォルダを読めなかった: {err}"))?;
    let mut playlists = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("mpls") {
            continue;
        }
        let Some(number) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u16>().ok())
        else {
            continue;
        };
        let Ok(data) = fs::read(&path) else {
            continue;
        };
        if let Some(pl) = parse_mpls(&data, number) {
            if pl.duration_sec.unwrap_or(0) >= 20 {
                playlists.push(pl);
            }
        }
    }
    playlists.sort_by_key(|pl| std::cmp::Reverse(pl.duration_sec.unwrap_or(0)));
    playlists.truncate(60);
    if playlists.is_empty() {
        return Err("本編プレイリストが見つからなかった。".into());
    }
    Ok(playlists)
}

/// 指定範囲 [start, end) (プレイリスト時間軸の秒) に重なるクリップ区間。
/// (クリップ名, クリップ内開始秒, クリップ内終了秒)
pub fn segments_for_range(
    playlist: &BdPlaylist,
    start: f64,
    end: f64,
) -> Vec<(String, f64, f64)> {
    let mut out = Vec::new();
    let mut timeline = 0.0f64;
    for clip in &playlist.clips {
        let duration = clip.duration_sec();
        let clip_start = timeline;
        let clip_end = timeline + duration;
        let overlap_start = start.max(clip_start);
        let overlap_end = end.min(clip_end);
        if overlap_end > overlap_start {
            let in_sec = f64::from(clip.in_time) / CLOCK + (overlap_start - clip_start);
            let out_sec = f64::from(clip.in_time) / CLOCK + (overlap_end - clip_start);
            out.push((clip.name.clone(), in_sec, out_sec));
        }
        timeline = clip_end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push16(v: &mut Vec<u8>, n: u16) {
        v.extend_from_slice(&n.to_be_bytes());
    }
    fn push32(v: &mut Vec<u8>, n: u32) {
        v.extend_from_slice(&n.to_be_bytes());
    }

    fn synthetic_mpls() -> Vec<u8> {
        // PlayItem body: name5 + codec4 + flags2 + stc1 + in4 + out4 + uo8 + flags1 + still1 + stilltime2 + stn...
        let mut item_body = Vec::new();
        item_body.extend_from_slice(b"00001");
        item_body.extend_from_slice(b"M2TS");
        item_body.extend_from_slice(&[0, 0]); // reserved/multiangle/connection
        item_body.push(0); // ref_to_STC_id
        push32(&mut item_body, 45_000); // in = 1s
        push32(&mut item_body, 45_000 * 61); // out = 61s -> 60s long
        item_body.extend_from_slice(&[0; 8]); // UO mask
        item_body.push(0); // random access / reserved
        item_body.push(0xff); // still mode
        push16(&mut item_body, 0); // still time
        push16(&mut item_body, 0); // STN table length

        let mut playlist = Vec::new();
        push32(&mut playlist, 0); // length (unused by parser)
        playlist.push(0); // reserved
        playlist.push(0); // reserved
        push16(&mut playlist, 1); // play items
        push16(&mut playlist, 0); // sub paths
        push16(&mut playlist, item_body.len() as u16);
        playlist.extend_from_slice(&item_body);

        let mut marks = Vec::new();
        push32(&mut marks, 0); // length
        push16(&mut marks, 2); // two marks
        for stamp in [45_000u32, 45_000 * 31] {
            marks.push(0); // reserved
            marks.push(1); // chapter mark
            push16(&mut marks, 0); // play item ref
            push32(&mut marks, stamp);
            push16(&mut marks, 0xffff); // ES pid
            push32(&mut marks, 0); // duration
        }

        let header_len = 52usize;
        let playlist_start = header_len;
        let mark_start = playlist_start + playlist.len();
        let mut data = vec![0u8; header_len];
        data[0..4].copy_from_slice(b"MPLS");
        data[4..8].copy_from_slice(b"0200");
        data[8..12].copy_from_slice(&(playlist_start as u32).to_be_bytes());
        data[12..16].copy_from_slice(&(mark_start as u32).to_be_bytes());
        data.extend_from_slice(&playlist);
        data.extend_from_slice(&marks);
        data
    }

    #[test]
    fn parses_synthetic_playlist() {
        let data = synthetic_mpls();
        let pl = parse_mpls(&data, 7).expect("parse");
        assert_eq!(pl.number, 7);
        assert_eq!(pl.clips.len(), 1);
        assert_eq!(pl.clips[0].name, "00001");
        assert_eq!(pl.duration_sec, Some(60));
        assert_eq!(pl.chapters(), 2);
        let (start, len) = pl.chapter_range(2).expect("chapter 2");
        assert!((start - 30.0).abs() < 0.01);
        assert!((len - 30.0).abs() < 0.01);
        let segs = segments_for_range(&pl, 30.0, 60.0);
        assert_eq!(segs.len(), 1);
        assert!((segs[0].1 - 31.0).abs() < 0.01);
        assert!((segs[0].2 - 61.0).abs() < 0.01);
    }
}
