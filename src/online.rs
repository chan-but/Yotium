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

// ---------------- 中文实验源：网易云音乐 + QQ 音乐 ----------------
//
// 两家都是非官方接口：不需要登录，但受版权/风控影响可能随时失效。
// 只在设置里打开「中文实验源」时才会调用。

const CN_TIMEOUT: u32 = 12000;

#[derive(Clone, Debug)]
pub struct CnHit {
    /// 来源展示名：网易云 / QQ 音乐
    pub source: &'static str,
    /// 检索键：网易云是歌曲 id，QQ 音乐是 songmid
    pub key: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// 秒
    pub duration: f64,
    /// 专辑封面 URL（网易云要走详情接口，先留空）
    pub cover: String,
}

pub struct CnSearch {
    pub hits: Vec<CnHit>,
    pub notes: Vec<String>,
}

/// 同时问网易云与 QQ 音乐；任意一家失败只记一条 note，不影响另一家。
pub fn search_cn(title: &str, artist: &str, limit: usize) -> CnSearch {
    let q = format!("{} {}", title.trim(), artist.trim()).trim().to_string();
    let mut hits = Vec::new();
    let mut notes = Vec::new();
    match cn_netease_search(&q, limit) {
        Ok(mut h) => hits.append(&mut h),
        Err(e) => notes.push(format!("网易云：{e}")),
    }
    match cn_qq_search(&q, limit) {
        Ok(mut h) => hits.append(&mut h),
        Err(e) => notes.push(format!("QQ 音乐：{e}")),
    }
    CnSearch { hits, notes }
}

fn join_artist(v: Option<&Value>, key: &str) -> String {
    v.map(|arr| {
        arr.arr()
            .iter()
            .filter_map(|x| x.get(key).map(|n| n.str_or_empty()))
            .filter(|n| !n.trim().is_empty())
            .collect::<Vec<_>>()
            .join(" / ")
    })
    .unwrap_or_default()
}

fn cn_netease_search(q: &str, limit: usize) -> Result<Vec<CnHit>, String> {
    let url = format!(
        "https://music.163.com/api/search/get?s={}&type=1&limit={}",
        net::url_encode(q),
        limit.max(1)
    );
    let body = net::get(&url, CN_TIMEOUT).map_err(|e| format!("搜索失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("响应解析失败：{e}"))?;
    let songs = root
        .get("result")
        .and_then(|r| r.get("songs"))
        .map(|v| v.arr())
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for s in songs {
        let id = s.get("id").and_then(|v| v.num()).unwrap_or(0.0) as i64;
        if id <= 0 {
            continue;
        }
        out.push(CnHit {
            source: "网易云",
            key: id.to_string(),
            title: text(s.get("name")),
            artist: join_artist(s.get("artists"), "name"),
            album: text(s.get("album").and_then(|a| a.get("name"))),
            duration: s.get("duration").and_then(|v| v.num()).unwrap_or(0.0) / 1000.0,
            cover: String::new(),
        });
    }
    Ok(out)
}

fn cn_qq_search(q: &str, limit: usize) -> Result<Vec<CnHit>, String> {
    let url = format!(
        "https://c.y.qq.com/soso/fcgi-bin/client_search_cp?new_json=1&p=1&n={}&w={}&format=json",
        limit.max(1),
        net::url_encode(q)
    );
    let body = net::get(&url, CN_TIMEOUT).map_err(|e| format!("搜索失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("响应解析失败：{e}"))?;
    let songs = root
        .get("data")
        .and_then(|d| d.get("song"))
        .and_then(|s| s.get("list"))
        .map(|v| v.arr())
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for s in songs {
        let mid = text(s.get("mid"));
        if mid.is_empty() {
            continue;
        }
        let album_mid = text(s.get("album").and_then(|a| a.get("mid")));
        let cover = if album_mid.is_empty() {
            String::new()
        } else {
            format!("https://y.gtimg.cn/music/photo_new/T002R500x500M000{album_mid}.jpg")
        };
        out.push(CnHit {
            source: "QQ 音乐",
            key: mid,
            title: text(s.get("name")),
            artist: join_artist(s.get("singer"), "name"),
            album: text(s.get("album").and_then(|a| a.get("name"))),
            duration: s.get("interval").and_then(|v| v.num()).unwrap_or(0.0),
            cover,
        });
    }
    Ok(out)
}

/// 中文源的专辑封面：QQ 音乐直接有 URL；网易云要再问一次详情接口。
pub fn fetch_cn_cover(hit: &CnHit) -> Result<Vec<u8>, String> {
    if !hit.cover.is_empty() {
        return fetch_image(&hit.cover);
    }
    if hit.source == "网易云" {
        let url = format!(
            "https://music.163.com/api/song/detail?ids=%5B{}%5D",
            hit.key
        );
        let body = net::get(&url, CN_TIMEOUT).map_err(|e| format!("详情失败：{e}"))?;
        let root = net::parse(&body).map_err(|e| format!("详情解析失败：{e}"))?;
        let pic = root
            .get("songs")
            .and_then(|v| v.arr().first())
            .and_then(|s| s.get("album"))
            .and_then(|a| a.get("picUrl"))
            .map(|v| v.str_or_empty().to_string())
            .unwrap_or_default();
        if pic.is_empty() {
            return Err("网易云没有封面".into());
        }
        return fetch_image(&format!("{pic}?param=500y500"));
    }
    Err("没有封面地址".into())
}

pub struct CnLyric {
    pub text: String,
    pub synced: bool,
}

pub fn fetch_cn_lyrics(hit: &CnHit) -> Result<CnLyric, String> {
    if hit.source == "网易云" {
        let url = format!(
            "https://music.163.com/api/song/lyric?id={}&lv=-1&tv=-1",
            hit.key
        );
        let body = net::get(&url, CN_TIMEOUT).map_err(|e| format!("歌词失败：{e}"))?;
        let root = net::parse(&body).map_err(|e| format!("歌词解析失败：{e}"))?;
        let lrc = root
            .get("lrc")
            .and_then(|l| l.get("lyric"))
            .map(|v| v.str_or_empty().to_string())
            .unwrap_or_default();
        if lrc.trim().is_empty() {
            return Err("网易云没有歌词".into());
        }
        let synced = lrc.contains("[00:");
        return Ok(CnLyric { text: lrc, synced });
    }
    // QQ 音乐歌词接口必须带 Referer，否则返回 -1310
    let url = format!(
        "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg?songmid={}&format=json&nobase64=1",
        hit.key
    );
    let body = net::get_with_headers(&url, CN_TIMEOUT, &[("Referer", "https://y.qq.com/")])
        .map_err(|e| format!("歌词失败：{e}"))?;
    let root = net::parse(&body).map_err(|e| format!("歌词解析失败：{e}"))?;
    let lrc = unescape_html(text(root.get("lyric")));
    if lrc.trim().is_empty() {
        return Err("QQ 音乐没有歌词".into());
    }
    let synced = lrc.contains("[00:");
    Ok(CnLyric { text: lrc, synced })
}

fn unescape_html(s: String) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#58;", ":")
}
