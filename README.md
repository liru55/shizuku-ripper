# しずくリッパー (shizuku-ripper)

DVD・Blu-ray・音楽CDを、手元のディスクからMKV / FLACに取り込むための小さなGUIツールです。
黒基調に水色とピンクの、深夜に開いても疲れない見た目にしています。

Rust + eframe (egui) 製で、取り込み自体は ffmpeg に任せています。

## できること

- DVD-Video: IFOを自前解析してタイトル / チャプター一覧を表示し、タイトル単位・チャプター単位で書き出し
- Blu-ray: BDMVのMPLSを自前解析してプレイリスト / チャプター一覧を表示し、プレイリスト単位・チャプター単位で書き出し
- 音楽CD: トラック一覧からFLACで書き出し (CD-Text / MusicBrainz Disc ID で曲名取得)
- MusicBrainzに曲名が無いCDは、アプリから登録フロー (Disc IDの紐付け / 新規リリース) をブラウザで開けます
- データCD: 中のファイルをフォルダへコピー
- ドライブだけでなく、保存済みの VIDEO_TS / BDMV フォルダからも開けます (「フォルダから開く」)
- 書き出しは「そのままコピー (無劣化・速い)」と「H.264に圧縮」から選べます
- 複数選択 (Ctrl / Shift) と、全チャプター一括書き出しに対応

## 必要なもの

- Windows
- [ffmpeg](https://ffmpeg.org/) (PATHが通っていること)
  - Blu-rayを読むには libbluray 入りのビルドが必要です (gyan.dev の full build など)
  - 音楽CDを読むには libcdio 入りのビルドが必要です
- Rust (ビルドする場合)

### 保護されたディスクについて

- DVD: `libdvdcss-2.dll` を exe と同じフォルダ、または `vendor` フォルダに自分で置くと、ffmpeg経由で読めるようになります。このリポジトリには dll を含めていません。
- Blu-ray: AACSで保護されたディスクは、libaacs と鍵の設定がある環境でのみ読めます。鍵自体はこのリポジトリに含まれていません。

自分が合法的に扱えるディスクにだけ使ってください。

## ビルドと起動

```bat
cargo build --release
target\release\dvdrip.exe
```

`起動.bat` を実行すると、ビルドしてから起動します。

## 構成

- `src/main.rs` — GUIと全体の流れ
- `src/ifo.rs` — DVDのIFO解析
- `src/bd.rs` — Blu-rayのMPLS解析
- `src/drives.rs` — 光学ドライブの検出
- `src/cd.rs` — 音楽CDのTOC読み取り
- `src/rip.rs` — ffmpegの呼び出し
- `dvdrip/` — 旧Python版 (参考用に残してあります)

## ライセンス

MIT License (LICENSE を参照)。
ffmpeg、libdvdcss、libbluray、libaacs はそれぞれのライセンスに従います。
