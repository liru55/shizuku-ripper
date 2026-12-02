use std::path::PathBuf;
use std::process::Command;

use crate::cd::{self, CdTrack};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Dvd,
    Bluray,
    AudioCd,
    Data,
    Empty,
}

#[derive(Clone, Debug)]
pub struct OpticalDrive {
    pub root: PathBuf,
    pub volume_name: String,
    pub model: String,
    pub media: Media,
    pub tracks: Vec<CdTrack>,
    pub cd_note: Option<String>,
    pub cd_log: Vec<String>,
}

impl OpticalDrive {
    pub fn label(&self) -> String {
        let name = if self.volume_name.trim().is_empty() {
            "名前なし"
        } else {
            self.volume_name.trim()
        };
        let letter = {
            let text = self.root.to_string_lossy();
            let letter: String = text.chars().take(2).collect();
            if letter.len() < 2 {
                "文字なし".to_string()
            } else {
                letter
            }
        };
        let device = if self.model.trim().is_empty() {
            String::new()
        } else {
            format!("    {}", self.model.trim())
        };
        let mark = match self.media {
            Media::Dvd => "DVD-Video",
            Media::Bluray => "Blu-ray",
            Media::AudioCd => "音楽CD",
            Media::Data => "データCD",
            Media::Empty => "ディスクなし",
        };
        format!("{letter}{device}    {name}    （{mark}）")
    }
}

pub fn list_optical_drives() -> Result<Vec<OpticalDrive>, String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
$OutputEncoding = [Console]::OutputEncoding
$roms = @(Get-CimInstance Win32_CDROMDrive)
$list = foreach ($rom in $roms) {
  $letter = ([string]$rom.Drive).Trim()
  if ($letter.Length -ge 2) { $letter = $letter.Substring(0, 2) }
  $root = if ($letter.Length -ge 2) { $letter + '\' } else { '' }
  $ifo = if ($root) { Join-Path $root 'VIDEO_TS\VIDEO_TS.IFO' } else { '' }
  $bdmv = if ($root) { Join-Path $root 'BDMV\index.bdmv' } else { '' }
  $volume = [string]$rom.VolumeName
  [pscustomobject]@{
    id = $letter
    name = $volume
    model = [string]$rom.Name
    dvd = [bool]($ifo -and (Test-Path -LiteralPath $ifo))
    bd = [bool]($bdmv -and (Test-Path -LiteralPath $bdmv))
    loaded = [bool]$rom.MediaLoaded
  }
}
if ($list.Count -eq 0) { '[]' } else { $list | ConvertTo-Json -Compress }
"#;
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", script])
        .output()
        .map_err(|err| format!("光学ドライブを調べられなかった: {err}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(if err.trim().is_empty() {
            "光学ドライブの一覧を取れなかった。".into()
        } else {
            err.trim().to_string()
        });
    }
    let raw = decode_console(&output.stdout);
    let raw = raw.trim();
    let raw = if raw.is_empty() { "[]" } else { raw };
    parse_drives(raw)
}

fn parse_drives(raw: &str) -> Result<Vec<OpticalDrive>, String> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|err| format!("ドライブ情報を読めなかった: {err}"))?;
    let items = match value {
        serde_json::Value::Array(items) => items,
        other => vec![other],
    };
    let mut drives = Vec::new();
    for item in items {
        let letter = item.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let model = item.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let dvd = item.get("dvd").and_then(|v| v.as_bool()).unwrap_or(false);
        let bd = item.get("bd").and_then(|v| v.as_bool()).unwrap_or(false);
        let loaded = item.get("loaded").and_then(|v| v.as_bool()).unwrap_or(false);
        if letter.len() < 2 {
            drives.push(OpticalDrive {
                root: PathBuf::new(),
                volume_name: if name.is_empty() {
                    "ドライブレターが付いていない".into()
                } else {
                    name.to_string()
                },
                model: model.to_string(),
                media: Media::Empty,
                tracks: Vec::new(),
                cd_note: None,
                cd_log: Vec::new(),
            });
            continue;
        }
        let root = PathBuf::from(format!("{letter}\\"));
        let (media, tracks, cd_note, cd_log) = if dvd {
            (Media::Dvd, Vec::new(), None, Vec::new())
        } else if bd {
            (Media::Bluray, Vec::new(), None, Vec::new())
        } else if !loaded {
            (Media::Empty, Vec::new(), None, Vec::new())
        } else {
            match cd::read_audio_tracks(&root) {
                Ok(info) if !info.tracks.is_empty() => {
                    (Media::AudioCd, info.tracks, info.source_note, info.log)
                }
                _ if cd::has_files(&root) => (Media::Data, Vec::new(), None, Vec::new()),
                _ => (Media::Empty, Vec::new(), None, Vec::new()),
            }
        };
        drives.push(OpticalDrive {
            root,
            volume_name: name.to_string(),
            model: model.to_string(),
            media,
            tracks,
            cd_note,
            cd_log,
        });
    }
    Ok(drives)
}

fn decode_console(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() > 8 && bytes[1] == 0 && bytes[3] == 0 && bytes[5] == 0 {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let text = String::from_utf8_lossy(bytes);
    text.trim_start_matches('\u{feff}').to_string()
}
