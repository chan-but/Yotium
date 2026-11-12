//! 在线元数据：LRCLIB 歌词、MusicBrainz + Cover Art Archive 封面。
//!
//! 只在调用方判定对应源开关已开启时才会被调用；本模块不做设置判断。

use crate::net::{self, Value};

const UA_TIMEOUT: u32 = 8000;
/// LRCLIB 实测在这类境外线路上单次搜索要 80 秒以上，8 秒必超时，单独放宽
const LRCLIB_TIMEOUT: u32 = 45000;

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
/// 不把专辑名带进检索：LRCLIB 对 album_name 是硬过滤，标签里的专辑常常是错的
/// （实测「因为你 / 方大同」带上 album_name 直接超时或 0 条，去掉后能拿到结果）。
/// 曲名 + 艺人没结果时再退一步只按曲名找。
pub fn search_lyrics(title: &str, artist: &str, _album: &str) -> Result<Vec<LrcHit>, String> {
    let mut url = format!(
        "https://lrclib.net/api/search?track_name={}",
        net::url_encode(title.trim())
    );
    if !artist.trim().is_empty() {
        url.push_str(&format!("&artist_name={}", net::url_encode(artist.trim())));
    }
    let body = net::get(&url, LRCLIB_TIMEOUT).map_err(|e| format!("LRCLIB 请求失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("LRCLIB 响应解析失败：{e}"))?;
    let mut out = collect_lrc(root.arr(), title);
    if out.is_empty() && !artist.trim().is_empty() {
        let url2 = format!(
            "https://lrclib.net/api/search?track_name={}",
            net::url_encode(title.trim())
        );
        if let Ok(body2) = net::get(&url2, LRCLIB_TIMEOUT) {
            if let Ok(root2) = net::parse(&body2) {
                out = collect_lrc(root2.arr(), title);
            }
        }
    }
    Ok(out)
}

fn collect_lrc(arr: &[Value], title: &str) -> Vec<LrcHit> {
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
    out
}

/// iTunes Search 封面兜底：实测 0.1–0.5s 可用，比 MusicBrainz + CAA 稳得多。
/// 只取专辑图（entity=album），把 100x100 的地址换成 600x600 再下载。
/// 检索词按「艺人 曲名 → 艺人 → 曲名」逐级放宽：iTunes 的专辑索引里中文曲名常查不到，
/// 只给「艺人 曲名」会直接返回 0 条。
pub fn search_covers_itunes(title: &str, artist: &str, limit: usize) -> Vec<(CoverHit, Vec<u8>)> {
    let limit = limit.max(3);
    let a = artist.trim();
    let t = title.trim();
    let mut terms: Vec<String> = Vec::new();
    if !a.is_empty() && !t.is_empty() {
        terms.push(format!("{a} {t}"));
    }
    if !a.is_empty() {
        terms.push(a.to_string());
    }
    if !t.is_empty() {
        terms.push(t.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    let mut picks: Vec<(String, String)> = Vec::new();
    for term in terms {
        if picks.len() >= limit {
            break;
        }
        let url = format!(
            "https://itunes.apple.com/search?term={}&entity=album&limit={}",
            net::url_encode(&term),
            limit
        );
        let body = match net::get(&url, UA_TIMEOUT) {
            Ok(b) => b,
            Err(_) => continue,
        };
        let root = match net::parse(&body) {
            Ok(v) => v,
            Err(_) => continue,
        };
        for item in root.get("results").map(|v| v.arr()).unwrap_or(&[]).iter() {
            if picks.len() >= limit {
                break;
            }
            let art = text(item.get("artworkUrl100"));
            if art.is_empty() {
                continue;
            }
            let big = art.replace("100x100bb", "600x600bb");
            if !seen.insert(big.clone()) {
                continue;
            }
            let name = text(item.get("collectionName"));
            picks.push((
                if name.is_empty() { "iTunes".to_string() } else { name },
                big,
            ));
        }
    }
    let mut out: Vec<(CoverHit, Vec<u8>)> = Vec::new();
    for (label, big) in picks {
        match net::get(&big, UA_TIMEOUT) {
            Ok(bytes) if !bytes.is_empty() => out.push((
                CoverHit {
                    release: label,
                    image: big,
                },
                bytes,
            )),
            _ => continue,
        }
    }
    out
}

/// 封面候选：iTunes 优先（快且稳），没有结果时再走 MusicBrainz + Cover Art Archive。
pub fn search_covers(
    title: &str,
    artist: &str,
    limit: usize,
    use_itunes: bool,
    use_caa: bool,
) -> Result<Vec<(CoverHit, Vec<u8>)>, String> {
    if use_itunes {
        let hits = search_covers_itunes(title, artist, limit);
        if !hits.is_empty() {
            return Ok(hits);
        }
    }
    if !use_caa {
        return Ok(Vec::new());
    }
    search_covers_caa(title, artist, limit)
}

/// 旧链路：MusicBrainz 找 release，再逐个去 Cover Art Archive 取封面。
fn search_covers_caa(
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
        return Err("Cover Art Archive 取图失败（archive.org 在当前网络可能不可达）".into());
    }
    Ok(out)
}

/// 写回前取原图。
pub fn fetch_image(url: &str) -> Result<Vec<u8>, String> {
    net::get(url, UA_TIMEOUT).map_err(|e| format!("下载封面失败：{e}"))
}
