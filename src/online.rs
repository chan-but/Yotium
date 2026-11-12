//! 在线元数据：LRCLIB 歌词、MusicBrainz + Cover Art Archive 封面。
//!
//! 只在调用方判定对应源开关已开启时才会被调用；本模块不做设置判断。

use crate::net::{self, Value};

const UA_TIMEOUT: u32 = 8000;

#[derive(Clone, Debug)]
pub struct LrcHit {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    /// 同步歌词（LRC 文本）；None 表示只有纯文本
    pub synced: Option<String>,
    pub plain: String,
}

#[derive(Clone, Debug)]
pub struct CoverHit {
    pub release: String,
    /// 原图 URL（写回时下载）
    pub image: String,
}

fn text(v: Option<&Value>) -> String {
    v.map(|x| x.str_or_empty().trim().to_string()).unwrap_or_default()
}

/// 按曲目信息检索 LRCLIB，最多 20 条。
pub fn search_lyrics(title: &str, artist: &str, album: &str) -> Result<Vec<LrcHit>, String> {
    let mut url = format!(
        "https://lrclib.net/api/search?track_name={}",
        net::url_encode(title.trim())
    );
    if !artist.trim().is_empty() {
        url.push_str(&format!("&artist_name={}", net::url_encode(artist.trim())));
    }
    if !album.trim().is_empty() {
        url.push_str(&format!("&album_name={}", net::url_encode(album.trim())));
    }
    let body = net::get(&url, UA_TIMEOUT).map_err(|e| format!("LRCLIB 请求失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("LRCLIB 响应解析失败：{e}"))?;
    let arr = root.arr();
    let mut out = Vec::new();
    for item in arr.iter().take(20) {
        let synced = item
            .get("syncedLyrics")
            .and_then(|v| v.str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty());
        let plain = text(item.get("plainLyrics"));
        let t = text(item.get("trackName"));
        if t.is_empty() && synced.is_none() && plain.is_empty() {
            continue;
        }
        out.push(LrcHit {
            id: item.get("id").and_then(|v| v.num()).unwrap_or(0.0) as i64,
            title: if t.is_empty() { title.to_string() } else { t },
            artist: text(item.get("artistName")),
            album: text(item.get("albumName")),
            duration: item.get("duration").and_then(|v| v.num()).unwrap_or(0.0),
            synced,
            plain,
        });
    }
    Ok(out)
}

/// 先在 MusicBrainz 找 release，再逐个去 Cover Art Archive 取封面。
/// 返回（候选, 缩略图字节）。
pub fn search_covers(
    title: &str,
    artist: &str,
    limit: usize,
) -> Result<Vec<(CoverHit, Vec<u8>)>, String> {
    let query = if artist.trim().is_empty() {
        format!("release:\"{}\"", title.trim())
    } else {
        format!(
            "release:\"{}\" AND artist:\"{}\"",
            title.trim(),
            artist.trim()
        )
    };
    let url = format!(
        "https://musicbrainz.org/ws/2/release?query={}&fmt=json&limit=6",
        net::url_encode(&query)
    );
    let body = net::get(&url, UA_TIMEOUT).map_err(|e| format!("MusicBrainz 请求失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("MusicBrainz 响应解析失败：{e}"))?;
    let releases = root.get("releases").map(|v| v.arr()).unwrap_or(&[]);
    if releases.is_empty() {
        return Ok(Vec::new());
    }

    let mut out: Vec<(CoverHit, Vec<u8>)> = Vec::new();
    let mut errors = 0;
    for rel in releases {
        if out.len() >= limit {
            break;
        }
        let id = rel.get("id").map(|v| v.str_or_empty().to_string()).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let name = text(rel.get("title"));
        let date = text(rel.get("date"));
        let label = if date.is_empty() {
            name
        } else {
            format!("{name} ({date})")
        };
        let caa = match net::get(&format!("https://coverartarchive.org/release/{id}"), UA_TIMEOUT) {
            Ok(b) => b,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let doc = match net::parse(&caa) {
            Ok(d) => d,
            Err(_) => {
                errors += 1;
                continue;
            }
        };
        let images = doc.get("images").map(|v| v.arr()).unwrap_or(&[]);
        for img in images {
            if out.len() >= limit {
                break;
            }
            let image = text(img.get("image"));
            if image.is_empty() {
                continue;
            }
            let thumb = img
                .get("thumbnails")
                .and_then(|t| t.get("small"))
                .and_then(|v| v.str())
                .unwrap_or(&image)
                .to_string();
            match net::get(&thumb, UA_TIMEOUT) {
                Ok(bytes) if !bytes.is_empty() => out.push((
                    CoverHit {
                        release: label.clone(),
                        image,
                    },
                    bytes,
                )),
                _ => errors += 1,
            }
        }
    }
    if out.is_empty() && errors > 0 {
        return Err("封面服务没有可用的图片".into());
    }
    Ok(out)
}

/// 写回前取原图。
pub fn fetch_image(url: &str) -> Result<Vec<u8>, String> {
    net::get(url, UA_TIMEOUT).map_err(|e| format!("下载封面失败：{e}"))
}
