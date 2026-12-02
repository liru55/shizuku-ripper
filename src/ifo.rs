use std::fs;
use std::path::{Path, PathBuf};

const SECTOR: usize = 2048;
const VMGI_TT_SRPT: usize = 196;
const VTSI_PTT_SRPT: usize = 200;
const VTSI_PGCIT: usize = 204;
const TITLE_INFO_SIZE: usize = 12;

#[derive(Clone, Debug)]
pub struct DvdTitle {
    pub number: u16,
    pub chapters: u16,
    pub angles: u8,
    pub duration_sec: Option<u32>,
}

impl DvdTitle {
    pub fn label(&self) -> String {
        let length = self
            .duration_sec
            .map(format_duration)
            .unwrap_or_else(|| "時間不明".to_string());
        let angle = if self.angles > 1 {
            format!("  /  アングル {}", self.angles)
        } else {
            String::new()
        };
        format!(
            "タイトル {}    {}    {} チャプター{}",
            self.number, length, self.chapters, angle
        )
    }

    /// 時間を除いた表示 (時間は右寄せで別に出す)
    pub fn label_main(&self) -> String {
        let angle = if self.angles > 1 {
            format!("  /  アングル {}", self.angles)
        } else {
            String::new()
        };
        format!("タイトル {}    {} チャプター{}", self.number, self.chapters, angle)
    }
}

pub fn format_duration(seconds: u32) -> String {
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn video_ts_dir(root: &Path) -> PathBuf {
    root.join("VIDEO_TS")
}

fn u16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn bcd(b: u8) -> u32 {
    u32::from((b >> 4) & 0x0f) * 10 + u32::from(b & 0x0f)
}

fn dvd_time(raw: &[u8]) -> u32 {
    bcd(raw[0]) * 3600 + bcd(raw[1]) * 60 + bcd(raw[2])
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|err| format!("{} を読めなかった: {err}", path.display()))
}

fn pgc_duration(vts: &[u8], pgcit_sector: u32, pgcn: u16) -> Option<u32> {
    if pgcit_sector == 0 || pgcn == 0 {
        return None;
    }
    let base = pgcit_sector as usize * SECTOR;
    if base + 8 > vts.len() {
        return None;
    }
    let count = u16(vts, base);
    if pgcn > count {
        return None;
    }
    let entry = base + 8 + (pgcn as usize - 1) * 8;
    if entry + 8 > vts.len() {
        return None;
    }
    let pgc = base + u32(vts, entry + 4) as usize;
    if pgc + 8 > vts.len() {
        return None;
    }
    Some(dvd_time(&vts[pgc + 4..pgc + 8]))
}

fn first_pgc(vts: &[u8], ptt_sector: u32, vts_ttn: u8) -> Option<u16> {
    if ptt_sector == 0 || vts_ttn == 0 {
        return None;
    }
    let base = ptt_sector as usize * SECTOR;
    if base + 8 > vts.len() {
        return None;
    }
    let count = u16(vts, base);
    if u16::from(vts_ttn) > count {
        return None;
    }
    let rel = u32(vts, base + 8 + (vts_ttn as usize - 1) * 4) as usize;
    let ttu = base + rel;
    if ttu + 6 > vts.len() {
        return None;
    }
    let nr = u16(vts, ttu);
    if nr == 0 {
        return None;
    }
    Some(u16(vts, ttu + 2))
}

pub fn read_titles(video_ts: &Path) -> Result<Vec<DvdTitle>, String> {
    let mut ifo_path = video_ts.join("VIDEO_TS.IFO");
    if !ifo_path.is_file() {
        let bup = video_ts.join("VIDEO_TS.BUP");
        if bup.is_file() {
            ifo_path = bup;
        }
    }
    let vmgi = read_file(&ifo_path)?;
    if vmgi.len() < 200 || !vmgi.starts_with(b"DVDVIDEO-VMG") {
        return Err("VIDEO_TS.IFO が DVD-Video の管理情報じゃなかった。".into());
    }
    let tt_off = u32(&vmgi, VMGI_TT_SRPT) as usize * SECTOR;
    if tt_off + 8 > vmgi.len() {
        return Err("タイトル一覧の位置が IFO の外を指している。".into());
    }
    let count = u16(&vmgi, tt_off) as usize;
    let mut titles = Vec::new();
    let mut vts_cache: Vec<(u8, Vec<u8>)> = Vec::new();

    for index in 0..count {
        let pos = tt_off + 8 + index * TITLE_INFO_SIZE;
        if pos + TITLE_INFO_SIZE > vmgi.len() {
            break;
        }
        let info = &vmgi[pos..pos + TITLE_INFO_SIZE];
        let angles = info[1];
        let chapters = u16(info, 2);
        let vts = info[6];
        let vts_ttn = info[7];
        if vts == 0 {
            continue;
        }
        if !vts_cache.iter().any(|(n, _)| *n == vts) {
            let mut path = video_ts.join(format!("VTS_{vts:02}_0.IFO"));
            if !path.is_file() {
                path = video_ts.join(format!("VTS_{vts:02}_0.BUP"));
            }
            let blob = if path.is_file() { read_file(&path)? } else { Vec::new() };
            vts_cache.push((vts, blob));
        }
        let blob = &vts_cache.iter().find(|(n, _)| *n == vts).unwrap().1;
        let mut duration = None;
        if blob.len() > VTSI_PGCIT + 4 && blob.starts_with(b"DVDVIDEO-VTS") {
            let ptt = u32(blob, VTSI_PTT_SRPT);
            let pgcit = u32(blob, VTSI_PGCIT);
            if let Some(pgcn) = first_pgc(blob, ptt, vts_ttn) {
                duration = pgc_duration(blob, pgcit, pgcn);
            }
        }
        titles.push(DvdTitle {
            number: (index + 1) as u16,
            chapters,
            angles,
            duration_sec: duration,
        });
    }
    if titles.is_empty() {
        return Err("本編タイトルが見つからなかった。".into());
    }
    Ok(titles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn be16(n: u16) -> [u8; 2] {
        n.to_be_bytes()
    }
    fn be32(n: u32) -> [u8; 4] {
        n.to_be_bytes()
    }
    fn bcd_byte(n: u8) -> u8 {
        ((n / 10) << 4) | (n % 10)
    }
    fn sector(payload: &[u8]) -> Vec<u8> {
        let mut out = payload.to_vec();
        out.resize(SECTOR, 0);
        out
    }

    #[test]
    fn parses_synthetic_title() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("dvdrip-ifo-{nanos}"));
        let video = root.join("VIDEO_TS");
        fs::create_dir_all(&video).unwrap();

        let mut pgc = vec![0u8; 16];
        pgc[4] = bcd_byte(1);
        pgc[5] = bcd_byte(2);
        pgc[6] = bcd_byte(3);
        let mut pgcit = Vec::new();
        pgcit.extend_from_slice(&be16(1));
        pgcit.extend_from_slice(&be16(0));
        pgcit.extend_from_slice(&be32(15));
        pgcit.extend_from_slice(&[0, 0, 0, 0]);
        pgcit.extend_from_slice(&be32(16));
        pgcit.extend_from_slice(&pgc);

        let mut ptt = Vec::new();
        ptt.extend_from_slice(&be16(1));
        ptt.extend_from_slice(&be16(0));
        ptt.extend_from_slice(&be32(20));
        ptt.extend_from_slice(&be32(12));
        ptt.extend_from_slice(&be16(3));
        ptt.extend_from_slice(&be16(1));
        ptt.extend_from_slice(&be16(1));

        let mut vts = vec![0u8; SECTOR];
        vts[..12].copy_from_slice(b"DVDVIDEO-VTS");
        vts[200..204].copy_from_slice(&be32(1));
        vts[204..208].copy_from_slice(&be32(2));
        let mut vts_file = sector(&vts);
        vts_file.extend(sector(&ptt));
        vts_file.extend(sector(&pgcit));
        fs::write(video.join("VTS_01_0.IFO"), vts_file).unwrap();

        let mut info = vec![0u8; 12];
        info[1] = 1;
        info[2..4].copy_from_slice(&be16(3));
        info[6] = 1;
        info[7] = 1;
        let mut tt = Vec::new();
        tt.extend_from_slice(&be16(1));
        tt.extend_from_slice(&be16(0));
        tt.extend_from_slice(&be32(19));
        tt.extend_from_slice(&info);
        let mut vmgi = vec![0u8; SECTOR];
        vmgi[..12].copy_from_slice(b"DVDVIDEO-VMG");
        vmgi[196..200].copy_from_slice(&be32(1));
        let mut vmgi_file = sector(&vmgi);
        vmgi_file.extend(sector(&tt));
        fs::write(video.join("VIDEO_TS.IFO"), vmgi_file).unwrap();

        let titles = read_titles(&video).unwrap();
        assert_eq!(titles.len(), 1);
        assert_eq!(titles[0].number, 1);
        assert_eq!(titles[0].chapters, 3);
        assert_eq!(titles[0].duration_sec, Some(3723));
        let _ = fs::remove_dir_all(root);
    }
}
