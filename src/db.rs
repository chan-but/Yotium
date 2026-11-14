//! 曲库的数据层：所有 SQL 集中在这里。
//!
//! 设计要点：
//! - tracks 是唯一真源，专辑/艺人由视图聚合（不做冗余表，避免两处不同步）。
//! - favorites / playlist_items / play_history 全部用外键 ON DELETE CASCADE 指向 tracks，
//!   所以曲目从磁盘消失后，收藏、歌单条目、播放历史会被同一事务级联清掉。
//! - 单连接 + Mutex：UI 只做短查询（带索引、LIMIT），批量写入在扫描线程里分批提交。

use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Default)]
pub struct TrackRow {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_no: i32,
    pub disc_no: i32,
    pub year: i32,
    pub genre: String,
    pub duration: f64,
    pub cover: Option<u64>,
    pub lyrics: Option<String>,
    /// 文件修改时间（本地时区，YYYY-MM-DD HH:MM），标签页「修改时间」列直接展示
    pub mtime_text: String,
}

/// 统计页 Top 榜条目
#[derive(Clone, Debug, Default)]
pub struct TopTrack {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub cover: Option<u64>,
    pub plays: i64,
    pub ms: i64,
}

/// 统计页时间格子的单位（一天或一个月）
#[derive(Clone, Debug, Default)]
pub struct HeatCell {
    pub label: String,
    pub ms: i64,
    pub plays: i64,
    /// 星期几：0 周日 … 6 周六
    pub wd: i64,
}

#[derive(Clone, Debug)]
pub struct NewTrack {
    pub root: String,
    pub path: String,
    pub mtime: i64,
    pub size: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track_no: i32,
    pub disc_no: i32,
    pub year: i32,
    pub genre: String,
    pub duration: f64,
    pub cover: Option<u64>,
    pub lyrics: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AlbumRow {
    pub album: String,
    pub artist: String,
    pub count: usize,
    pub cover: Option<u64>,
    pub year: i32,
}

#[derive(Clone, Debug)]
pub struct ArtistRow {
    pub artist: String,
    pub albums: usize,
    pub tracks: usize,
    pub cover: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct PlaylistRow {
    pub id: i64,
    pub name: String,
    pub count: usize,
}

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS tracks (
    id           INTEGER PRIMARY KEY,
    root         TEXT NOT NULL,
    path         TEXT NOT NULL UNIQUE,
    mtime        INTEGER NOT NULL,
    size         INTEGER NOT NULL,
    title        TEXT NOT NULL,
    artist       TEXT NOT NULL DEFAULT '',
    album        TEXT NOT NULL DEFAULT '',
    album_artist TEXT NOT NULL DEFAULT '',
    track_no     INTEGER NOT NULL DEFAULT 0,
    disc_no      INTEGER NOT NULL DEFAULT 0,
    year         INTEGER NOT NULL DEFAULT 0,
    genre        TEXT NOT NULL DEFAULT '',
    duration     REAL NOT NULL DEFAULT 0,
    cover        INTEGER,
    lyrics       TEXT,
    added_at     INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tracks_root   ON tracks(root);
CREATE INDEX IF NOT EXISTS idx_tracks_album  ON tracks(album, album_artist, disc_no, track_no);
CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist);

-- 艺人拆分：一行曲目可能属于多个艺人（合作曲），展示仍用 tracks.artist 原串，
-- 这里只服务艺人维度的聚合与跳转。PRIMARY KEY 保证同一首曲在同一艺人下只出现一次。
CREATE TABLE IF NOT EXISTS track_artists (
    track_id INTEGER NOT NULL,
    artist   TEXT NOT NULL,
    ord      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (track_id, artist)
);
CREATE INDEX IF NOT EXISTS idx_track_artists_artist ON track_artists(artist);

CREATE TABLE IF NOT EXISTS playlists (
    id         INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS playlist_items (
    playlist_id INTEGER NOT NULL REFERENCES playlists(id) ON DELETE CASCADE,
    track_id    INTEGER NOT NULL REFERENCES tracks(id)    ON DELETE CASCADE,
    position    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (playlist_id, track_id)
);
CREATE INDEX IF NOT EXISTS idx_items_track ON playlist_items(track_id);

CREATE TABLE IF NOT EXISTS favorites (
    track_id INTEGER PRIMARY KEY REFERENCES tracks(id) ON DELETE CASCADE,
    added_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS play_history (
    id        INTEGER PRIMARY KEY,
    track_id  INTEGER NOT NULL REFERENCES tracks(id) ON DELETE CASCADE,
    played_at INTEGER NOT NULL,
    ms_played INTEGER NOT NULL DEFAULT 0,
    completed INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_history_track ON play_history(track_id);
CREATE INDEX IF NOT EXISTS idx_history_time ON play_history(played_at);

CREATE TABLE IF NOT EXISTS roots (
    path     TEXT PRIMARY KEY,
    added_at INTEGER NOT NULL
);

-- 记忆式排除：用户从曲库移除过的路径，扫描时直接跳过（磁盘文件不动）
CREATE TABLE IF NOT EXISTS excluded_paths (
    path        TEXT PRIMARY KEY,
    excluded_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE VIEW IF NOT EXISTS v_albums AS
    SELECT album, album_artist,
           COUNT(*) AS n,
           MIN(CASE WHEN cover IS NOT NULL THEN cover END) AS cover,
           MIN(CASE WHEN year > 0 THEN year END) AS year
    FROM tracks
    WHERE album <> ''
    GROUP BY album, album_artist;

-- 视图定义随拆分逻辑变化，先删后建，保证老库也能拿到新口径
DROP VIEW IF EXISTS v_artists;
CREATE VIEW v_artists AS
    SELECT ta.artist,
           COUNT(DISTINCT t.album) AS albums,
           COUNT(*) AS n,
           MIN(CASE WHEN t.cover IS NOT NULL THEN t.cover END) AS cover
    FROM track_artists ta
    JOIN tracks t ON t.id = ta.track_id
    GROUP BY ta.artist;
"#;

/// 艺人分隔符：半角/全角的斜杠、分号、与号
fn is_artist_sep(c: char) -> bool {
    matches!(c, '/' | '／' | ';' | '；' | '&' | '＆')
}

/// 把艺人串拆成「展示片段 + 原分隔符」，拼回去与原串完全一致。
/// 片段已去首尾空白；separators 比 parts 少一个。
pub fn split_artist_display(artist: &str) -> (Vec<String>, Vec<String>) {
    let mut raw: Vec<&str> = Vec::new();
    let mut seps_chars: Vec<char> = Vec::new();
    let mut start = 0usize;
    for (i, c) in artist.char_indices() {
        if is_artist_sep(c) {
            raw.push(&artist[start..i]);
            seps_chars.push(c);
            start = i + c.len_utf8();
        }
    }
    raw.push(&artist[start..]);
    let parts: Vec<String> = raw.iter().map(|s| s.trim().to_string()).collect();
    let mut seps = Vec::with_capacity(seps_chars.len());
    for i in 0..seps_chars.len() {
        // 分隔符两侧的原始空白并进分隔符，保证拼回去不丢空格
        let before = &raw[i][raw[i].trim_end().len()..];
        let after = &raw[i + 1][..raw[i + 1].len() - raw[i + 1].trim_start().len()];
        seps.push(format!("{before}{}{after}", seps_chars[i]));
    }
    (parts, seps)
}

/// 艺人维度的拆分结果：去空白、去重（保序）。全是分隔符时回退成原串，避免曲目从艺人页消失。
pub fn split_artists(artist: &str) -> Vec<String> {
    let (parts, _) = split_artist_display(artist);
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        if p.is_empty() || out.iter().any(|x| x == &p) {
            continue;
        }
        out.push(p);
    }
    if out.is_empty() {
        let t = artist.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    out
}

fn row_to_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrackRow> {
    Ok(TrackRow {
        id: r.get(0)?,
        path: r.get(1)?,
        title: r.get(2)?,
        artist: r.get(3)?,
        album: r.get(4)?,
        album_artist: r.get(5)?,
        track_no: r.get(6)?,
        disc_no: r.get(7)?,
        year: r.get(8)?,
        genre: r.get(9)?,
        duration: r.get(10)?,
        cover: r.get::<_, Option<i64>>(11)?.map(|v| v as u64),
        lyrics: r.get(12)?,
        mtime_text: r.get(13)?,
    })
}

const TRACK_COLS: &str = "id, path, title, artist, album, album_artist, track_no, disc_no, \
     year, genre, duration, cover, lyrics, \
     COALESCE(strftime('%Y-%m-%d %H:%M', mtime, 'unixepoch', 'localtime'), '')";

/// 与 TRACK_COLS 同序，但带上 t. 前缀：JOIN track_artists 时 artist 列会重名
const TRACK_COLS_T: &str = "t.id, t.path, t.title, t.artist, t.album, t.album_artist, \
     t.track_no, t.disc_no, t.year, t.genre, t.duration, t.cover, t.lyrics, \
     COALESCE(strftime('%Y-%m-%d %H:%M', t.mtime, 'unixepoch', 'localtime'), '')";

/// 按当前规则重建整张艺人拆分表（老库升级 / 修复用）
pub fn rebuild_track_artists(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("DELETE FROM track_artists;")?;
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, artist FROM tracks")?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        it.filter_map(|r| r.ok()).collect()
    };
    let mut ins = conn.prepare(
        "INSERT OR IGNORE INTO track_artists (track_id, artist, ord) VALUES (?1, ?2, ?3)",
    )?;
    for (id, artist) in rows {
        for (ord, name) in split_artists(&artist).into_iter().enumerate() {
            ins.execute(params![id, name, ord as i64])?;
        }
    }
    Ok(())
}

/// 单曲的艺人拆分行重写（upsert / 编辑标签后调用）
fn refresh_track_artists(conn: &Connection, track_id: i64, artist: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM track_artists WHERE track_id = ?1",
        params![track_id],
    )?;
    let mut ins = conn.prepare(
        "INSERT OR IGNORE INTO track_artists (track_id, artist, ord) VALUES (?1, ?2, ?3)",
    )?;
    for (ord, name) in split_artists(artist).into_iter().enumerate() {
        ins.execute(params![track_id, name, ord as i64])?;
    }
    Ok(())
}

/// 曲库/搜索/收藏/详情等歌曲列表的排序子句（表别名固定为 t）
/// 0 专辑与音轨 1 标题 2 艺人 3 专辑 4 时长 5 加入曲库时间 6 播放次数 7 文件修改时间
/// 文本比较先按小写（忽略大小写）再按原值兜底；desc 只翻转主键方向，次级键保持升序以保证稳定。
pub fn track_order_by(sort: i32, desc: bool) -> String {
    let d = if desc { "DESC" } else { "ASC" };
    let df = if desc { "DESC" } else { "ASC" };
    match sort {
        1 => format!("lower(t.title) {d}, t.title {df}, t.id {df}"),
        2 => format!(
            "lower(t.artist) {d}, lower(t.album) ASC, t.disc_no ASC, t.track_no ASC, \
             lower(t.title) ASC, t.id ASC"
        ),
        3 => format!(
            "lower(t.album) {d}, t.disc_no ASC, t.track_no ASC, lower(t.title) ASC, t.id ASC"
        ),
        4 => format!("t.duration {d}, lower(t.title) ASC, t.id ASC"),
        5 => format!("t.added_at {d}, t.id {df}"),
        6 => format!(
            "(SELECT COUNT(*) FROM play_history h WHERE h.track_id = t.id) {d}, \
             lower(t.title) ASC, t.id ASC"
        ),
        7 => format!("t.mtime {d}, t.id {df}"),
        _ => format!(
            "lower(t.album) {d}, lower(t.album_artist) ASC, t.disc_no ASC, \
             t.track_no ASC, lower(t.title) ASC, t.id ASC"
        ),
    }
}

/// 某排序键的默认方向（时间/次数类默认倒序，最新最大在前）
pub fn sort_default_desc(sort: i32) -> bool {
    matches!(sort, 5 | 6 | 7)
}

/// 把搜索词拆成 AND 条件；全空返回 None（不查库）。
fn search_where(q: &str) -> Option<(String, Vec<rusqlite::types::Value>)> {
    let mut parts: Vec<&str> = Vec::new();
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    for t in q.split_whitespace() {
        parts.push("(title LIKE ? OR artist LIKE ? OR album LIKE ?)");
        let p = rusqlite::types::Value::Text(format!("%{t}%"));
        args.push(p.clone());
        args.push(p.clone());
        args.push(p);
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts.join(" AND "), args))
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // 先自己建空文件：某些环境/安全软件只拦截"库创建文件"，预创建后可正常打开
        if !path.exists() {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(path);
        }
        match Self::from_conn(Connection::open(path)?) {
            Ok(db) => Ok(db),
            Err(_) => {
                // 上次被强杀留下无法恢复的 -wal/-shm 时，删掉日志文件再试一次；
                // 曲库随时能从磁盘重扫，宁可重建也不要启动不了。
                for suffix in ["-shm", "-wal"] {
                    let mut s = path.as_os_str().to_os_string();
                    s.push(suffix);
                    let _ = std::fs::remove_file(PathBuf::from(s));
                }
                Self::from_conn(Connection::open(path)?)
            }
        }
    }

    #[cfg(test)]
    pub fn in_memory() -> rusqlite::Result<Self> {
        Self::from_conn(Connection::open_in_memory()?)
    }

    fn from_conn(conn: Connection) -> rusqlite::Result<Self> {
        // WAL 只是加速，某些文件系统不允许时退回默认日志模式即可
        let _ = conn.query_row::<String, _, _>("PRAGMA journal_mode=WAL", [], |r| r.get(0));
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        let _ = conn.pragma_update(None, "foreign_keys", "ON");
        let _ = conn.pragma_update(None, "temp_store", "MEMORY");
        conn.execute_batch(SCHEMA)?;
        // 老库补列（描述可选，缺列时忽略错误）
        let _ = conn.execute("ALTER TABLE playlists ADD COLUMN description TEXT NOT NULL DEFAULT ''", []);
        // 收听时长统计：是否完整播放（老库默认 0）
        let _ = conn.execute(
            "ALTER TABLE play_history ADD COLUMN completed INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // 老库回填：拆分表为空但已有曲目时，按当前规则整表重建一次
        let filled: i64 = conn
            .query_row("SELECT COUNT(*) FROM track_artists", [], |r| r.get(0))
            .unwrap_or(0);
        let tracks: i64 = conn
            .query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get(0))
            .unwrap_or(0);
        if filled == 0 && tracks > 0 {
            let _ = rebuild_track_artists(&conn);
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    // ---------- 曲目查询 ----------

    /// 稳定排序：专辑 → 碟号 → 音轨号 → 标题。分页用 offset/limit。
    pub fn tracks_page(&self, offset: usize, limit: usize) -> Vec<TrackRow> {
        self.tracks_page_sorted(0, false, offset, limit)
    }

    /// 带排序的曲库分页：0 专辑/音轨 1 标题 2 艺人 3 专辑 4 时长 5 加入时间 6 播放次数 7 修改时间
    pub fn tracks_page_sorted(&self, sort: i32, desc: bool, offset: usize, limit: usize) -> Vec<TrackRow> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t
             ORDER BY {}
             LIMIT ?1 OFFSET ?2",
            track_order_by(sort, desc)
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64, offset as i64], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// 全库 id（顺序与 tracks_page 一致），用于构建播放队列
    pub fn all_ids(&self) -> Vec<i64> {
        self.all_ids_sorted(0, false)
    }

    /// 带排序的全库 id（与 tracks_page_sorted 同序）
    pub fn all_ids_sorted(&self, sort: i32, desc: bool) -> Vec<i64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT t.id FROM tracks t ORDER BY {}",
            track_order_by(sort, desc)
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| r.get::<_, i64>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn track_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM tracks", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    pub fn track(&self, id: i64) -> Option<TrackRow> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT {TRACK_COLS} FROM tracks WHERE id = ?1"),
            params![id],
            row_to_track,
        )
        .optional()
        .ok()
        .flatten()
    }

    /// 记下一个「已从曲库移除」的路径：之后扫描遇到同一路径不再入库（磁盘文件不删）
    pub fn exclude_path(&self, path: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO excluded_paths(path, excluded_at) VALUES(?1, ?2)
             ON CONFLICT(path) DO UPDATE SET excluded_at = excluded.excluded_at",
            params![path, now_secs()],
        );
    }

    /// 全部排除路径（扫描开始时一次性读出，热路径不做逐文件查询）
    pub fn excluded_paths(&self) -> std::collections::HashSet<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached("SELECT path FROM excluded_paths") {
            Ok(s) => s,
            Err(_) => return std::collections::HashSet::new(),
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// 排除名单（路径按排除时间倒序），设置页展示用
    pub fn excluded_list(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn
            .prepare_cached("SELECT path FROM excluded_paths ORDER BY excluded_at DESC, path")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// 撤销排除：从名单里删掉该路径，之后扫描会重新入库（磁盘文件不动）
    pub fn unexclude_path(&self, path: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM excluded_paths WHERE path = ?1", params![path]);
    }

    /// 从曲库移除一条记录（只删数据库行，不动磁盘文件），并清掉关联的歌单/收藏/历史。
    pub fn delete_track(&self, id: i64) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM track_artists WHERE track_id = ?1", params![id])?;
        conn.execute("DELETE FROM playlist_items WHERE track_id = ?1", params![id])?;
        conn.execute("DELETE FROM favorites WHERE track_id = ?1", params![id])?;
        conn.execute("DELETE FROM play_history WHERE track_id = ?1", params![id])?;
        conn.execute("DELETE FROM tracks WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// 标签写回后回填：字段、文件 mtime/size 与封面/歌词（None 表示不变）。
    pub fn update_track_file(
        &self,
        id: i64,
        title: &str,
        artist: &str,
        album: &str,
        year: i32,
        track_no: i32,
        mtime: i64,
        size: i64,
        cover: Option<u64>,
        lyrics: Option<&str>,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tracks SET
                title = ?2, artist = ?3, album = ?4, year = ?5, track_no = ?6,
                mtime = ?7, size = ?8,
                cover = COALESCE(?9, cover), lyrics = COALESCE(?10, lyrics),
                updated_at = ?11
             WHERE id = ?1",
            params![
                id,
                title,
                artist,
                album,
                year,
                track_no,
                mtime,
                size,
                cover.map(|v| v as i64),
                lyrics,
                now_secs()
            ],
        )?;
        // 艺人可能被改成合作串，拆分表跟着更新
        let _ = refresh_track_artists(&conn, id, artist);
        Ok(())
    }

    /// 写回后封面被清空时单独置空（update_track_file 对 cover 是保留旧值语义）。
    pub fn set_cover(&self, id: i64, cover: Option<u64>) -> rusqlite::Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tracks SET cover = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, cover.map(|v| v as i64), now_secs()],
        )?;
        Ok(())
    }

    pub fn search(&self, q: &str, limit: usize) -> Vec<TrackRow> {
        self.search_page(q, 0, limit)
    }

    /// 模糊搜索：空格分词，每个词都必须在 标题/艺人/专辑 之一里出现（AND）。
    /// 结果按专辑顺序排，分页取（列表行窗口只用其中一小段）。
    pub fn search_page(&self, q: &str, offset: usize, limit: usize) -> Vec<TrackRow> {
        self.search_page_sorted(q, 0, false, offset, limit)
    }

    /// 带排序的搜索分页：0 专辑与音轨 1 标题 2 艺人 3 专辑 4 时长 5 加入时间 6 播放次数 7 修改时间
    pub fn search_page_sorted(
        &self,
        q: &str,
        sort: i32,
        desc: bool,
        offset: usize,
        limit: usize,
    ) -> Vec<TrackRow> {
        let Some((where_sql, mut args)) = search_where(q) else {
            return Vec::new();
        };
        args.push(rusqlite::types::Value::Integer(limit as i64));
        args.push(rusqlite::types::Value::Integer(offset as i64));
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t WHERE {where_sql}
             ORDER BY {}
             LIMIT ? OFFSET ?",
            track_order_by(sort, desc)
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(rusqlite::params_from_iter(args), row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn search_count(&self, q: &str) -> usize {
        let Some((where_sql, args)) = search_where(q) else {
            return 0;
        };
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("SELECT COUNT(*) FROM tracks WHERE {where_sql}"),
            rusqlite::params_from_iter(args),
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
    }

    pub fn album_tracks(&self, album: &str, album_artist: &str) -> Vec<TrackRow> {
        self.album_tracks_sorted(album, album_artist, 0, false)
    }

    pub fn album_tracks_sorted(
        &self,
        album: &str,
        album_artist: &str,
        sort: i32,
        desc: bool,
    ) -> Vec<TrackRow> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t WHERE t.album = ?1 AND t.album_artist = ?2
             ORDER BY {}",
            track_order_by(sort, desc)
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![album, album_artist], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn artist_tracks(&self, artist: &str) -> Vec<TrackRow> {
        self.artist_tracks_sorted(artist, 0, false)
    }

    pub fn artist_tracks_sorted(&self, artist: &str, sort: i32, desc: bool) -> Vec<TrackRow> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS_T} FROM tracks t
             JOIN track_artists ta ON ta.track_id = t.id
             WHERE ta.artist = ?1
             ORDER BY {}",
            track_order_by(sort, desc)
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![artist], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn albums(&self, offset: usize, limit: usize) -> Vec<AlbumRow> {
        self.albums_sorted(0, false, offset, limit)
    }

    /// 专辑排序：0 名称 1 曲目数（多的在前）
    pub fn albums_sorted(&self, sort: i32, desc: bool, offset: usize, limit: usize) -> Vec<AlbumRow> {
        let d = if desc { "DESC" } else { "ASC" };
        let order = if sort == 1 {
            format!("n {d}, lower(album) ASC")
        } else {
            format!("lower(album) {d}, album ASC")
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT album, album_artist, n, cover, year FROM v_albums
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64, offset as i64], |r| {
            Ok(AlbumRow {
                album: r.get(0)?,
                artist: r.get(1)?,
                count: r.get::<_, i64>(2)? as usize,
                cover: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                year: r.get::<_, Option<i64>>(4)?.unwrap_or(0) as i32,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    pub fn artists(&self) -> Vec<ArtistRow> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT artist, albums, n, cover FROM v_artists ORDER BY artist COLLATE NOCASE",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| {
            Ok(ArtistRow {
                artist: r.get(0)?,
                albums: r.get::<_, i64>(1)? as usize,
                tracks: r.get::<_, i64>(2)? as usize,
                cover: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    pub fn artists_page(&self, offset: usize, limit: usize) -> Vec<ArtistRow> {
        self.artists_page_sorted(0, false, offset, limit)
    }

    /// 艺人排序：0 名称 1 曲目数（多的在前）
    pub fn artists_page_sorted(&self, sort: i32, desc: bool, offset: usize, limit: usize) -> Vec<ArtistRow> {
        let d = if desc { "DESC" } else { "ASC" };
        let order = if sort == 1 {
            format!("n {d}, lower(artist) ASC")
        } else {
            format!("lower(artist) {d}, artist ASC")
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT artist, albums, n, cover FROM v_artists
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64, offset as i64], |r| {
            Ok(ArtistRow {
                artist: r.get(0)?,
                albums: r.get::<_, i64>(1)? as usize,
                tracks: r.get::<_, i64>(2)? as usize,
                cover: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    pub fn album_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM v_albums", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    pub fn artist_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM v_artists", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    // ---------- 收藏 ----------

    pub fn is_favorite(&self, track_id: i64) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT 1 FROM favorites WHERE track_id = ?1",
            params![track_id],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
    }

    pub fn toggle_favorite(&self, track_id: i64) -> bool {
        let conn = self.conn.lock().unwrap();
        let exists = conn
            .query_row(
                "SELECT 1 FROM favorites WHERE track_id = ?1",
                params![track_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some();
        if exists {
            let _ = conn.execute("DELETE FROM favorites WHERE track_id = ?1", params![track_id]);
            false
        } else {
            let _ = conn.execute(
                "INSERT OR REPLACE INTO favorites(track_id, added_at) VALUES(?1, ?2)",
                params![track_id, now_secs()],
            );
            true
        }
    }

    pub fn favorites(&self, offset: usize, limit: usize) -> Vec<TrackRow> {
        self.favorites_sorted(0, true, offset, limit)
    }

    /// 收藏排序：0 收藏时间 1 标题 2 艺人 3 专辑 4 时长 6 播放次数
    pub fn favorites_sorted(&self, sort: i32, desc: bool, offset: usize, limit: usize) -> Vec<TrackRow> {
        let d = if desc { "DESC" } else { "ASC" };
        let order = if sort <= 0 {
            format!("f.added_at {d}, t.id {d}")
        } else {
            track_order_by(sort, desc)
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t
             JOIN favorites f ON f.track_id = t.id
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64, offset as i64], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn favorite_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM favorites", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as usize
    }

    /// 收藏曲目的 id，顺序与 favorites() 一致（用作播放队列）
    pub fn favorite_ids(&self) -> Vec<i64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT f.track_id FROM favorites f JOIN tracks t ON t.id = f.track_id
             ORDER BY f.added_at DESC, t.id DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| r.get::<_, i64>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn favorite_set(&self) -> std::collections::HashSet<i64> {
        self.favorite_ids().into_iter().collect()
    }

    /// 曲目所在的第一张歌单（「定位」在歌单列表里滚动到它时用）
    pub fn playlist_of_track(&self, track_id: i64) -> Option<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT playlist_id FROM playlist_items WHERE track_id = ?1 ORDER BY playlist_id LIMIT 1",
            [track_id],
            |r| r.get::<_, i64>(0),
        )
        .ok()
    }

    // ---------- 歌单 ----------

    pub fn playlists(&self) -> Vec<PlaylistRow> {
        self.playlists_sorted(0, false)
    }

    /// 歌单排序：0 创建顺序 1 曲目数（多的在前）
    pub fn playlists_sorted(&self, sort: i32, desc: bool) -> Vec<PlaylistRow> {
        let d = if desc { "DESC" } else { "ASC" };
        let order = if sort == 1 {
            format!("3 {d}, p.created_at ASC, p.id ASC")
        } else {
            format!("p.created_at {d}, p.id {d}")
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT p.id, p.name, (SELECT COUNT(*) FROM playlist_items i WHERE i.playlist_id = p.id)
             FROM playlists p ORDER BY {order}"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| {
            Ok(PlaylistRow {
                id: r.get(0)?,
                name: r.get(1)?,
                count: r.get::<_, i64>(2)? as usize,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    pub fn create_playlist(&self, name: &str) -> i64 {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO playlists(name, created_at) VALUES(?1, ?2)",
            params![name, now_secs()],
        );
        conn.last_insert_rowid()
    }

    pub fn rename_playlist(&self, id: i64, name: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("UPDATE playlists SET name = ?2 WHERE id = ?1", params![id, name]);
    }

    pub fn delete_playlist(&self, id: i64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM playlists WHERE id = ?1", params![id]);
    }

    /// 追加到歌单末尾；已存在则忽略（主键去重）。
    pub fn add_to_playlist(&self, playlist_id: i64, track_id: i64) {
        let conn = self.conn.lock().unwrap();
        let next: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_items WHERE playlist_id = ?1",
                params![playlist_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let _ = conn.execute(
            "INSERT OR IGNORE INTO playlist_items(playlist_id, track_id, position) VALUES(?1, ?2, ?3)",
            params![playlist_id, track_id, next],
        );
    }

    pub fn remove_from_playlist(&self, playlist_id: i64, track_id: i64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND track_id = ?2",
            params![playlist_id, track_id],
        );
    }

    pub fn playlist_tracks(&self, playlist_id: i64) -> Vec<TrackRow> {
        self.playlist_tracks_sorted(playlist_id, 0, false)
    }

    /// 歌单内曲目：0 歌单顺序 1 标题 4 时长
    pub fn playlist_tracks_sorted(&self, playlist_id: i64, sort: i32, desc: bool) -> Vec<TrackRow> {
        let order = if sort <= 0 {
            if desc {
                "i.position DESC, t.id DESC".to_string()
            } else {
                "i.position ASC, t.id ASC".to_string()
            }
        } else {
            track_order_by(sort, desc)
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t
             JOIN playlist_items i ON i.track_id = t.id
             WHERE i.playlist_id = ?1 ORDER BY {order}"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![playlist_id], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn clear_playlist(&self, playlist_id: i64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1",
            params![playlist_id],
        );
    }

    /// 歌单内上移/下移一条：把 position 重排成 0..n，交换相邻两项
    pub fn move_item(&self, playlist_id: i64, track_id: i64, up: bool) -> bool {
        let conn = self.conn.lock().unwrap();
        let mut ids: Vec<i64> = {
            let mut stmt = match conn.prepare(
                "SELECT track_id FROM playlist_items WHERE playlist_id = ?1 ORDER BY position, track_id",
            ) {
                Ok(s) => s,
                Err(_) => return false,
            };
            stmt.query_map(params![playlist_id], |r| r.get::<_, i64>(0))
                .map(|it| it.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        };
        let Some(i) = ids.iter().position(|&x| x == track_id) else {
            return false;
        };
        let j = if up {
            if i == 0 {
                return false;
            }
            i - 1
        } else {
            if i + 1 >= ids.len() {
                return false;
            }
            i + 1
        };
        ids.swap(i, j);
        let _ = conn.execute("BEGIN", []);
        for (pos, id) in ids.iter().enumerate() {
            let _ = conn.execute(
                "UPDATE playlist_items SET position = ?3 WHERE playlist_id = ?1 AND track_id = ?2",
                params![playlist_id, id, pos as i64],
            );
        }
        let _ = conn.execute("COMMIT", []);
        true
    }

    pub fn playlist_desc(&self, playlist_id: i64) -> String {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT description FROM playlists WHERE id = ?1",
            params![playlist_id],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or_default()
    }

    pub fn set_playlist_desc(&self, playlist_id: i64, desc: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE playlists SET description = ?2 WHERE id = ?1",
            params![playlist_id, desc],
        );
    }

    /// 歌单封面（可选）：取第一首有封面的曲目
    pub fn playlist_cover(&self, playlist_id: i64) -> Option<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT t.cover FROM playlist_items i JOIN tracks t ON t.id = i.track_id
             WHERE i.playlist_id = ?1 AND t.cover IS NOT NULL
             ORDER BY i.position, t.id LIMIT 1",
            params![playlist_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn clear_history(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM play_history", []);
    }

    /// 最近播放曲目 id（去重，按最后播放时间倒序），用作列表与播放队列
    pub fn recent_ids(&self, limit: usize) -> Vec<i64> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT h.track_id FROM
               (SELECT track_id, MAX(played_at) AS ts FROM play_history GROUP BY track_id) h
             JOIN tracks t ON t.id = h.track_id
             ORDER BY h.ts DESC, h.track_id DESC LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64], |r| r.get::<_, i64>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    // ---------- 播放历史 ----------

    /// 最近播放的去重曲目数（左侧导航「最近」胶囊用）
    pub fn recents_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(DISTINCT track_id) FROM play_history",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v.max(0) as usize)
        .unwrap_or(0)
    }

    /// 统计口径：累计收听 >= 曲目时长 `ratio`（如 0.9）的曲目数，以及这些曲目的累计收听毫秒
    pub fn completed_at(&self, ratio: f64) -> (i64, i64) {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(g), 0) FROM (
                SELECT SUM(CASE WHEN h.ms_played >= 1000 THEN h.ms_played ELSE 0 END) AS g
                FROM play_history h JOIN tracks t ON t.id = h.track_id
                WHERE t.duration > 0
                GROUP BY h.track_id, t.duration
                HAVING SUM(CASE WHEN h.ms_played >= 1000 THEN h.ms_played ELSE 0 END) >= ?1 * t.duration * 1000
             )",
            params![ratio],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((0, 0))
    }

    /// 开始一次播放，返回本次历史行 id；时长由 `update_play` 在播放中回填
    pub fn record_play(&self, track_id: i64, ms_played: i64) -> i64 {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO play_history(track_id, played_at, ms_played) VALUES(?1, ?2, ?3)",
            params![track_id, now_secs(), ms_played],
        );
        conn.last_insert_rowid()
    }

    /// 回填本次播放的累计时长与是否播完
    pub fn update_play(&self, id: i64, ms_played: i64, completed: bool) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE play_history SET ms_played = ?1, completed = ?2 WHERE id = ?3",
            params![ms_played, completed as i64, id],
        );
    }

    /// 误点/瞬时切歌：这一行没有有效收听，直接删掉，不污染统计
    pub fn drop_play(&self, id: i64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM play_history WHERE id = ?1", params![id]);
    }

    /// 全库累计：(播放次数, 累计毫秒, 完整播放次数, 有时长记录的播放数)
    ///
    /// 补时长采集之前的行把「起始位置」误存进了 ms_played（几十~几百毫秒），
    /// 那不是收听时长：聚合时按 >= 1s 过滤，避免历史噪音污染总时长与平均值。
    pub fn history_totals(&self) -> (i64, i64, i64, i64) {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN ms_played >= 1000 THEN ms_played ELSE 0 END), 0),
                    COALESCE(SUM(completed), 0),
                    COALESCE(SUM(CASE WHEN ms_played >= 1000 THEN 1 ELSE 0 END), 0)
             FROM play_history",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap_or((0, 0, 0, 0))
    }

    /// 收听最多的歌（按次数倒序，次数相同看累计时长）
    pub fn top_tracks(&self, limit: usize) -> Vec<TopTrack> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT t.id, t.title, t.artist, t.cover,
                    COUNT(*) AS plays,
                    COALESCE(SUM(CASE WHEN h.ms_played >= 1000 THEN h.ms_played ELSE 0 END), 0) AS ms
             FROM play_history h JOIN tracks t ON t.id = h.track_id
             GROUP BY h.track_id
             ORDER BY plays DESC, ms DESC, t.title COLLATE NOCASE
             LIMIT ?1",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64], |r| {
            Ok(TopTrack {
                id: r.get(0)?,
                title: r.get(1)?,
                artist: r.get(2)?,
                cover: r.get::<_, Option<i64>>(3)?.map(|v| v as u64),
                plays: r.get(4)?,
                ms: r.get(5)?,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// 指定区间内的逐日格子：从 `start`（YYYY-MM-DD）起连续 `days` 天，按日期升序。
    /// 周 / 月 / 年三个视图共用，格子数就是区间真实天数。
    pub fn heat_range(&self, start: &str, days: i64) -> Vec<HeatCell> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < ?2 - 1),
             days AS (SELECT date(?1, '+' || n || ' days') AS day FROM seq),
             agg AS (
                 SELECT date(played_at,'unixepoch','localtime') AS day,
                        SUM(CASE WHEN ms_played >= 1000 THEN ms_played ELSE 0 END) AS ms,
                        COUNT(*) AS plays
                 FROM play_history
                 WHERE date(played_at,'unixepoch','localtime')
                       BETWEEN ?1 AND date(?1, '+' || (?2 - 1) || ' days')
                 GROUP BY day
             )
             SELECT d.day, COALESCE(a.ms, 0), COALESCE(a.plays, 0),
                    CAST(strftime('%w', d.day) AS INTEGER)
             FROM days d LEFT JOIN agg a ON a.day = d.day
             ORDER BY d.day",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![start, days], |r| {
            Ok(HeatCell {
                label: r.get(0)?,
                ms: r.get(1)?,
                plays: r.get(2)?,
                wd: r.get(3)?,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// 某粒度的区间首日：gran 0 周 / 1 月 / 2 年，`back` 为往回第几期（0 = 本期）。
    /// 周视图按 `week_start`（0 周日 / 1 周一）对齐到该周第一天。
    pub fn period_start(&self, gran: i32, back: i64, week_start: i64) -> String {
        let conn = self.conn.lock().unwrap();
        let r: Result<String, _> = match gran {
            1 => conn.query_row(
                "SELECT date('now','localtime','start of month', printf('%d months', -?1))",
                params![back],
                |r| r.get(0),
            ),
            2 => conn.query_row(
                "SELECT date('now','localtime','start of year', printf('%d years', -?1))",
                params![back],
                |r| r.get(0),
            ),
            _ => conn.query_row(
                "SELECT date('now','localtime', printf('%d days',
                        -(?1 * 7 + ((CAST(strftime('%w','now','localtime') AS INTEGER) - ?2 + 7) % 7))))",
                params![back, week_start],
                |r| r.get(0),
            ),
        };
        r.unwrap_or_default()
    }

    /// 区间天数：周固定 7，月按当月真实天数，年按 365 / 366
    pub fn period_days(&self, gran: i32, start: &str) -> i64 {
        if gran == 0 {
            return 7;
        }
        let conn = self.conn.lock().unwrap();
        let sql = if gran == 1 {
            "SELECT CAST(strftime('%d', date(?1, '+1 month', '-1 day')) AS INTEGER)"
        } else {
            "SELECT CAST(strftime('%j', date(?1, '+1 year', '-1 day')) AS INTEGER)"
        };
        conn.query_row(sql, params![start], |r| r.get(0))
            .unwrap_or(if gran == 1 { 30 } else { 365 })
    }

    pub fn recent_plays(&self, limit: usize) -> Vec<TrackRow> {
        self.recents(0, limit)
    }

    /// 最近播放分页（去重，默认最后播放时间倒序）
    pub fn recents(&self, offset: usize, limit: usize) -> Vec<TrackRow> {
        self.recents_sorted(0, true, offset, limit)
    }

    /// 最近播放排序：0 最近播放 1 标题 2 艺人 4 时长 6 播放次数
    pub fn recents_sorted(&self, sort: i32, desc: bool, offset: usize, limit: usize) -> Vec<TrackRow> {
        let d = if desc { "DESC" } else { "ASC" };
        let order = if sort <= 0 {
            format!("h.ts {d}, h.track_id {d}")
        } else {
            track_order_by(sort, desc)
        };
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(&format!(
            "SELECT {TRACK_COLS} FROM tracks t
             JOIN (SELECT track_id, MAX(played_at) AS ts FROM play_history GROUP BY track_id) h
               ON h.track_id = t.id
             ORDER BY {order} LIMIT ?1 OFFSET ?2"
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![limit as i64, offset as i64], row_to_track)
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    // ---------- 扫描根目录 ----------

    pub fn roots(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached("SELECT path FROM roots ORDER BY added_at, path") {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    pub fn add_root(&self, path: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT OR IGNORE INTO roots(path, added_at) VALUES(?1, ?2)",
            params![path, now_secs()],
        );
    }

    pub fn remove_root(&self, path: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM roots WHERE path = ?1", params![path]);
        let _ = conn.execute("DELETE FROM tracks WHERE root = ?1", params![path]);
    }

    // ---------- 设置 ----------

    pub fn setting(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| {
            r.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
    }

    pub fn set_setting(&self, key: &str, value: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        );
    }

    // ---------- 扫描写入 ----------

    /// 某根目录下已入库文件的 (路径 -> (mtime, size))，用于增量判断。
    pub fn known_files(&self, root: &str) -> Vec<(String, i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn
            .prepare_cached("SELECT path, mtime, size FROM tracks WHERE root = ?1")
        {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![root], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// 批量写入（单事务）。返回受影响行数。
    pub fn upsert_batch(&self, rows: &[NewTrack]) -> rusqlite::Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut n = 0;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO tracks
                   (root, path, mtime, size, title, artist, album, album_artist,
                    track_no, disc_no, year, genre, duration, cover, lyrics, added_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?16)
                 ON CONFLICT(path) DO UPDATE SET
                    root = excluded.root, mtime = excluded.mtime, size = excluded.size,
                    title = excluded.title, artist = excluded.artist, album = excluded.album,
                    album_artist = excluded.album_artist, track_no = excluded.track_no,
                    disc_no = excluded.disc_no, year = excluded.year, genre = excluded.genre,
                    duration = excluded.duration, cover = excluded.cover,
                    lyrics = excluded.lyrics, updated_at = excluded.updated_at",
            )?;
            let now = now_secs();
            for r in rows {
                n += stmt.execute(params![
                    r.root,
                    r.path,
                    r.mtime,
                    r.size,
                    r.title,
                    r.artist,
                    r.album,
                    r.album_artist,
                    r.track_no,
                    r.disc_no,
                    r.year,
                    r.genre,
                    r.duration,
                    r.cover.map(|v| v as i64),
                    r.lyrics,
                    now
                ])?;
                // 曲目落库后立刻刷新它所属的艺人拆分（重扫/改标签都能补上）
                if let Ok(id) = tx.query_row(
                    "SELECT id FROM tracks WHERE path = ?1",
                    params![r.path],
                    |x| x.get::<_, i64>(0),
                ) {
                    let _ = refresh_track_artists(&tx, id, &r.artist);
                }
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// 删除某根目录下不在 `present` 里的曲目（外键级联清收藏/歌单/历史）。
    pub fn prune_missing(&self, root: &str, present: &[String]) -> usize {
        let mut conn = self.conn.lock().unwrap();
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(_) => return 0,
        };
        if tx
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS seen(path TEXT PRIMARY KEY);
                 DELETE FROM seen;",
            )
            .is_err()
        {
            return 0;
        }
        {
            let mut ins = match tx.prepare("INSERT OR IGNORE INTO seen(path) VALUES(?1)") {
                Ok(s) => s,
                Err(_) => return 0,
            };
            for p in present {
                let _ = ins.execute(params![p]);
            }
        }
        let removed = tx
            .execute(
                "DELETE FROM tracks WHERE root = ?1 AND path NOT IN (SELECT path FROM seen)",
                params![root],
            )
            .unwrap_or(0);
        // 清掉已删曲目残留的艺人拆分行
        let _ = tx.execute(
            "DELETE FROM track_artists WHERE track_id NOT IN (SELECT id FROM tracks)",
            [],
        );
        let _ = tx.commit();
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(path: &str) -> NewTrack {
        NewTrack {
            root: "R".into(),
            path: path.into(),
            mtime: 100,
            size: 200,
            title: "T".into(),
            artist: "A".into(),
            album: "Al".into(),
            album_artist: "A".into(),
            track_no: 1,
            disc_no: 1,
            year: 2024,
            genre: "G".into(),
            duration: 3.0,
            cover: Some(42),
            lyrics: None,
        }
    }

    fn count(db: &Db, sql: &str) -> i64 {
        let conn = db.conn.lock().unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn prune_cascades_to_favorites_playlists_history() {
        let db = Db::in_memory().unwrap();
        db.upsert_batch(&[sample("a.mp3"), sample("b.mp3")]).unwrap();
        let id = db.tracks_page(0, 10)[0].id;
        db.toggle_favorite(id);
        let pl = db.create_playlist("P");
        db.add_to_playlist(pl, id);
        db.record_play(id, 1000);

        assert!(db.is_favorite(id));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM playlist_items"), 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM play_history"), 1);

        // 只剩 a.mp3 还在磁盘上 → b 应被删，且 a 的关联数据保留
        let removed = db.prune_missing("R", &["a.mp3".to_string()]);
        assert_eq!(removed, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tracks"), 1);
        assert!(db.is_favorite(id));

        // 一个都不剩 → 收藏/歌单条目/历史随曲目一起级联清空
        let removed = db.prune_missing("R", &[]);
        assert_eq!(removed, 1);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM tracks"), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM favorites"), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM playlist_items"), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM play_history"), 0);
    }

    #[test]
    fn split_artists_handles_halfwidth_and_fullwidth_separators() {
        assert_eq!(split_artists("A/B"), vec!["A", "B"]);
        assert_eq!(split_artists(" A / B "), vec!["A", "B"]);
        assert_eq!(split_artists("A；B"), vec!["A", "B"]);
        assert_eq!(split_artists("A／B＆C"), vec!["A", "B", "C"]);
        assert_eq!(split_artists("A ; B & C"), vec!["A", "B", "C"]);
        // 重复艺人只保留一次；全分隔符回退成原串
        assert_eq!(split_artists("A/A"), vec!["A"]);
        assert_eq!(split_artists(" / "), vec!["/"]);
        assert!(split_artists("").is_empty());
        assert_eq!(split_artists("独唱"), vec!["独唱"]);
    }

    #[test]
    fn split_display_rebuilds_original_string() {
        for s in [
            "A/B",
            " A / B ",
            "陈奕迅;eason and the duo band",
            "A\u{3000}／\u{3000}B",
            "独唱",
        ] {
            let (parts, seps) = split_artist_display(s);
            let mut rebuilt = String::new();
            for (i, p) in parts.iter().enumerate() {
                rebuilt.push_str(p);
                if i < seps.len() {
                    rebuilt.push_str(&seps[i]);
                }
            }
            assert_eq!(rebuilt, s.trim(), "展示串（去首尾空白）必须与原串一致");
        }
    }

    #[test]
    fn collab_tracks_are_listed_under_each_artist_once() {
        let db = Db::in_memory().unwrap();
        let mut collab = sample("c.mp3");
        collab.artist = " 陈奕迅 / 韩红 ".into();
        db.upsert_batch(&[sample("a.mp3"), collab]).unwrap();
        assert_eq!(db.artist_count(), 3); // 原 A + 陈奕迅 + 韩红
        assert_eq!(db.artist_tracks("陈奕迅").len(), 1);
        assert_eq!(db.artist_tracks("韩红").len(), 1);
        assert_eq!(db.artist_tracks("陈奕迅 / 韩红").len(), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM track_artists"), 3);
    }

    #[test]
    fn upsert_keeps_artist_split_in_sync() {
        let db = Db::in_memory().unwrap();
        db.upsert_batch(&[sample("a.mp3")]).unwrap();
        assert_eq!(db.artist_tracks("A").len(), 1);
        let mut changed = sample("a.mp3");
        changed.artist = "A/B".into();
        changed.mtime = 999;
        db.upsert_batch(&[changed]).unwrap();
        assert_eq!(db.artist_tracks("A").len(), 1);
        assert_eq!(db.artist_tracks("B").len(), 1);
        // 改回独唱后 B 不应再有曲目
        let mut back = sample("a.mp3");
        back.artist = "A".into();
        back.mtime = 1000;
        db.upsert_batch(&[back]).unwrap();
        assert_eq!(db.artist_tracks("B").len(), 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM track_artists"), 1);
    }

    #[test]
    fn upsert_is_idempotent_and_tracks_changes() {
        let db = Db::in_memory().unwrap();
        db.upsert_batch(&[sample("a.mp3")]).unwrap();
        assert_eq!(db.track_count(), 1);
        db.upsert_batch(&[sample("a.mp3")]).unwrap();
        assert_eq!(db.track_count(), 1);

        let known = db.known_files("R");
        assert_eq!(known, vec![("a.mp3".to_string(), 100, 200)]);

        let mut changed = sample("a.mp3");
        changed.mtime = 999;
        changed.title = "T2".into();
        db.upsert_batch(&[changed]).unwrap();
        assert_eq!(db.track_count(), 1);
        assert_eq!(db.tracks_page(0, 10)[0].title, "T2");
    }

    #[test]
    fn albums_and_search_group_correctly() {
        let db = Db::in_memory().unwrap();
        let mut b = sample("b.mp3");
        b.album = "B".into();
        b.album_artist = "X".into();
        b.artist = "X".into();
        b.title = "Zebra".into();
        db.upsert_batch(&[sample("a.mp3"), b]).unwrap();

        let albums = db.albums(0, 10);
        assert_eq!(albums.len(), 2);
        assert_eq!(db.search("zebra", 10).len(), 1);
        assert_eq!(db.artists().len(), 2);
    }
}
