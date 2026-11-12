//! 标签读取与歌词解析（只在后台线程调用，不碰 UI）。

use lofty::prelude::*;
use lofty::tag::ItemKey;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// 一首歌从文件里能读到的全部信息。
#[derive(Clone, Debug, Default)]
pub struct FileMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub track_no: i32,
    pub disc_no: i32,
    pub year: i32,
    pub duration: f64,
    pub lyrics: Option<String>,
    /// 原始内嵌封面字节（调用方负责算哈希、缩略、落盘后丢弃）。
    pub cover: Option<Vec<u8>>,
}

pub fn is_audio(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("mp3") | Some("flac") | Some("wav")
    )
}

pub fn collect_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && is_audio(e.path()))
        .map(|e| e.into_path())
        .collect();
    files.sort();
    files
}

pub fn read_meta(path: &Path) -> Result<FileMeta, String> {
    let tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let duration = tagged.properties().duration().as_secs_f64();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let fallback_title = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "未知曲目".into());

    let Some(tag) = tag else {
        return Ok(FileMeta {
            title: fallback_title,
            duration,
            ..Default::default()
        });
    };

    let clean = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    let title = clean(tag.title().map(|s| s.to_string())).unwrap_or(fallback_title);
    let artist = clean(tag.artist().map(|s| s.to_string())).unwrap_or_else(|| "未知艺术家".into());
    let album = clean(tag.album().map(|s| s.to_string())).unwrap_or_default();
    let album_artist = clean(tag.get_string(ItemKey::AlbumArtist).map(|s| s.to_string()))
        .unwrap_or_else(|| artist.clone());
    let genre = clean(tag.genre().map(|s| s.to_string())).unwrap_or_default();
    // ID3 的内嵌歌词是 USLT（UnsyncLyrics），Vorbis 注释才是 Lyrics
    let lyrics = clean(
        tag.get_string(ItemKey::Lyrics)
            .or_else(|| tag.get_string(ItemKey::UnsyncLyrics))
            .map(|s| s.to_string()),
    );

    let year = tag
        .get_string(ItemKey::Year)
        .or_else(|| tag.get_string(ItemKey::RecordingDate))
        .and_then(|s| {
            let t = s.trim();
            t.get(0..4).and_then(|y| y.parse::<i32>().ok())
        })
        .unwrap_or(0);

    Ok(FileMeta {
        title,
        artist,
        album,
        album_artist,
        genre,
        track_no: tag.track().unwrap_or(0) as i32,
        disc_no: tag.disk().unwrap_or(0) as i32,
        year,
        duration,
        lyrics,
        cover: tag.pictures().first().map(|p| p.data().to_vec()),
    })
}

/// 解析 LRC/纯文本歌词，返回 (时间轴, 文本)。
/// 有可用时间轴时按时间升序；整篇没有时间轴时时间全部为 -1.0（纯文本模式）。
///
/// 支持：
/// - 标准 LRC：`[mm:ss.xx]歌词`，同一行多个时间戳会展开成多条；
/// - 增强型/逐字 LRC：一行内多个时间戳，按顺序把字拼回一整句，行时间取第一个时间戳；
/// - `[ar:]` `[ti:]` `[al:]` `[offset:]` 等元数据标签，offset 参与时间校正；
/// - 无时间轴或解析失败：剥离标签后按纯文本返回。
pub fn parse_lyrics(raw: &str) -> Vec<(f64, String)> {
    let mut timed: Vec<(f64, String)> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    let mut offset_ms: f64 = 0.0;

    for raw_line in raw.lines() {
        let line = raw_line.trim_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }
        let (stamps, segs) = scan_line(line, &mut offset_ms);
        if stamps.is_empty() {
            plain.push(line.to_string());
            continue;
        }
        // 时间戳全部在文本之前（[t1][t2]text）→ 标准多时间戳，同一句在多个时间点重复
        let prefix_only = segs[..segs.len() - 1].iter().all(|s| s.trim().is_empty());
        if prefix_only {
            let text = segs.last().map(|s| s.trim()).unwrap_or("").to_string();
            if !text.is_empty() {
                for t in stamps {
                    timed.push((t, text.clone()));
                }
            }
        } else {
            // 逐字时间戳：把所有片段拼回一整句，时间取第一个标签
            let text = segs.concat().trim().to_string();
            if !text.is_empty() {
                timed.push((stamps[0], text));
            }
        }
    }

    if timed.is_empty() {
        // 纯文本模式：剥掉残留的标签，避免把 [xx] 原文直接展示出来
        return plain
            .iter()
            .map(|l| strip_tags(l))
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .map(|l| (-1.0, l))
            .collect();
    }

    let off = offset_ms / 1000.0;
    for (t, _) in timed.iter_mut() {
        *t = (*t - off).max(0.0);
    }
    timed.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    timed
}

/// 扫描一行：返回（时间戳列表，每个时间戳之后到下一个标签之前的文本段）。
/// 元数据标签会被跳过，`offset` 会累加到 `offset_ms`。
fn scan_line(line: &str, offset_ms: &mut f64) -> (Vec<f64>, Vec<String>) {
    let chars: Vec<char> = line.chars().collect();
    let mut stamps: Vec<f64> = Vec::new();
    let mut segs: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut pending: Option<f64> = None;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close) = chars[i + 1..].iter().position(|&c| c == ']') {
                let inside: String = chars[i + 1..i + 1 + close].iter().collect();
                if let Some(t) = parse_stamp(&inside) {
                    if let Some(p) = pending.take() {
                        stamps.push(p);
                        segs.push(std::mem::take(&mut cur));
                    }
                    pending = Some(t);
                    i += close + 2;
                    continue;
                }
                if let Some((key, val)) = meta_tag(&inside) {
                    if key.eq_ignore_ascii_case("offset") {
                        if let Ok(ms) = val.trim().parse::<f64>() {
                            *offset_ms = ms;
                        }
                    }
                    i += close + 2;
                    continue;
                }
            }
        }
        cur.push(chars[i]);
        i += 1;
    }
    if let Some(p) = pending {
        stamps.push(p);
        segs.push(cur);
    }
    if stamps.len() != segs.len() {
        // 理论上不会发生；保险起见按空文本补齐
        while segs.len() < stamps.len() {
            segs.push(String::new());
        }
    }
    (stamps, segs)
}

/// 形如 `ar:歌手` 的元数据标签（键必须是非数字、非空）
fn meta_tag(inside: &str) -> Option<(&str, &str)> {
    let (k, v) = inside.split_once(':')?;
    let k = k.trim();
    if k.is_empty() || k.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    Some((k, v))
}

/// 去掉所有 `[...]` 片段（用于纯文本回退时清理残留标签）
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// 时间戳：`mm:ss.xx` / `mm:ss:xx` / `mm:ss`
fn parse_stamp(s: &str) -> Option<f64> {
    let s = s.trim();
    let mut parts = s.split(':');
    let mm: f64 = parts.next()?.trim().parse().ok()?;
    let rest = parts.next()?.trim();
    let (sec_s, frac_s) = match rest.find(|c| c == '.' || c == ':') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    let ss: f64 = sec_s.trim().parse().ok()?;
    let frac = match frac_s {
        Some(f) => {
            let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                0.0
            } else {
                let v: f64 = digits.parse().ok()?;
                v / 10f64.powi(digits.len() as i32)
            }
        }
        None => 0.0,
    };
    Some(mm * 60.0 + ss + frac)
}

/// 读取同名 `.lrc` 旁文件（优先 UTF-8，失败时按 GBK 解码）
pub fn read_sidecar_lyrics(audio: &std::path::Path) -> Option<String> {
    let path = audio.with_extension("lrc");
    let bytes = std::fs::read(&path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(decode_lyrics_bytes(&bytes))
}

fn decode_lyrics_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let data = &bytes[2..];
        let units: Vec<u16> = data
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.trim_start_matches('\u{feff}').to_string();
    }
    gbk_to_string(bytes).unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

/// 用系统代码页 936（GBK）解码，避免为老 .lrc 引入额外依赖
#[cfg(windows)]
fn gbk_to_string(bytes: &[u8]) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            cp: u32,
            flags: u32,
            s: *const u8,
            cb: i32,
            out: *mut u16,
            cch: i32,
        ) -> i32;
    }
    const CP_GBK: u32 = 936;
    let need = unsafe {
        MultiByteToWideChar(
            CP_GBK,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            std::ptr::null_mut(),
            0,
        )
    };
    if need <= 0 {
        return None;
    }
    let mut buf = vec![0u16; need as usize];
    let n = unsafe {
        MultiByteToWideChar(
            CP_GBK,
            0,
            bytes.as_ptr(),
            bytes.len() as i32,
            buf.as_mut_ptr(),
            need,
        )
    };
    if n <= 0 {
        return None;
    }
    String::from_utf16(&buf[..n as usize]).ok()
}

#[cfg(not(windows))]
fn gbk_to_string(_bytes: &[u8]) -> Option<String> {
    None
}
