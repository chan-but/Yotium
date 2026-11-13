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

CREATE VIEW IF NOT EXISTS v_artists AS
    SELECT artist,
           COUNT(DISTINCT album) AS albums,
           COUNT(*) AS n,
           MIN(CASE WHEN cover IS NOT NULL THEN cover END) AS cover
    FROM tracks
    WHERE artist <> ''
    GROUP BY artist;
"#;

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
    })
}

const TRACK_COLS: &str =
    "id, path, title, artist, album, album_artist, track_no, disc_no, year, genre, duration, cover, lyrics";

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
            "SELECT {TRACK_COLS} FROM tracks t WHERE t.artist = ?1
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

    /// 统计口径：累计收听 >= 曲目时长 90% 的曲目数，以及这些曲目的累计收听毫秒
    pub fn completed_90(&self) -> (i64, i64) {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(g), 0) FROM (
                SELECT SUM(CASE WHEN h.ms_played >= 1000 THEN h.ms_played ELSE 0 END) AS g
                FROM play_history h JOIN tracks t ON t.id = h.track_id
                WHERE t.duration > 0
                GROUP BY h.track_id, t.duration
                HAVING SUM(CASE WHEN h.ms_played >= 1000 THEN h.ms_played ELSE 0 END) >= 0.9 * t.duration * 1000
             )",
            [],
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

    /// 时间格子：从最早的周日一直到今天，按日期升序；每条含时长的格子对应一天
    ///
    /// `weeks` 为完整周数（不含本周），`today_wd` 为今天是周几（0=周日）。
    pub fn heat_days(&self, weeks: i64, today_wd: i64) -> Vec<HeatCell> {
        let days = weeks * 7 + today_wd;
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1),
             days AS (SELECT date('now','localtime','-' || n || ' days') AS day FROM seq),
             agg AS (
                 SELECT date(played_at,'unixepoch','localtime') AS day,
                        SUM(CASE WHEN ms_played >= 1000 THEN ms_played ELSE 0 END) AS ms,
                        COUNT(*) AS plays
                 FROM play_history
                 WHERE played_at >= strftime('%s','now') - (?1 + 2) * 86400
                 GROUP BY day
             )
             SELECT d.day, COALESCE(a.ms, 0), COALESCE(a.plays, 0)
             FROM days d LEFT JOIN agg a ON a.day = d.day
             ORDER BY d.day",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![days], |r| {
            Ok(HeatCell {
                label: r.get(0)?,
                ms: r.get(1)?,
                plays: r.get(2)?,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// 月粒度时间格子：最近 `months` 个月（含本月），按月份升序
    pub fn heat_months(&self, months: i64) -> Vec<HeatCell> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "WITH RECURSIVE seq(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1 - 1),
             ms AS (SELECT strftime('%Y-%m','now','localtime','-' || n || ' months') AS m FROM seq),
             agg AS (
                 SELECT strftime('%Y-%m', played_at, 'unixepoch', 'localtime') AS m,
                        SUM(CASE WHEN ms_played >= 1000 THEN ms_played ELSE 0 END) AS ms,
                        COUNT(*) AS plays
                 FROM play_history
                 GROUP BY m
             )
             SELECT ms.m, COALESCE(a.ms, 0), COALESCE(a.plays, 0)
             FROM ms LEFT JOIN agg a ON a.m = ms.m
             ORDER BY ms.m",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![months], |r| {
            Ok(HeatCell {
                label: r.get(0)?,
                ms: r.get(1)?,
                plays: r.get(2)?,
            })
        })
        .map(|it| it.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// 年粒度时间格子：本年度 1/1 到 12/31，前置补空格对齐到周日，
    /// 返回长度 = 前导空格数 + 年内天数，按周（列）× 7 行排布，末尾不足一周的已在调用方裁剪。
    pub fn heat_year(&self) -> Vec<HeatCell> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "WITH RECURSIVE seq(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM seq WHERE i < 377),
             b AS (
                 SELECT date('now','localtime','start of year') AS y0,
                        CAST(strftime('%w', date('now','localtime','start of year')) AS INTEGER) AS pad
             ),
             cells AS (
                 SELECT seq.i AS i,
                        date(b.y0, '+' || (seq.i - b.pad) || ' days') AS day,
                        b.y0 AS y0,
                        date(b.y0, '+1 year', '-1 day') AS yend
                 FROM seq, b
             ),
             agg AS (
                 SELECT date(played_at,'unixepoch','localtime') AS day,
                        SUM(CASE WHEN ms_played >= 1000 THEN ms_played ELSE 0 END) AS ms,
                        COUNT(*) AS plays
                 FROM play_history
                 GROUP BY day
             )
             SELECT CASE WHEN c.day >= c.y0 AND c.day <= c.yend THEN c.day ELSE '' END,
                    CASE WHEN c.day >= c.y0 AND c.day <= c.yend THEN COALESCE(a.ms, 0) ELSE 0 END,
                    CASE WHEN c.day >= c.y0 AND c.day <= c.yend THEN COALESCE(a.plays, 0) ELSE 0 END
             FROM cells c LEFT JOIN agg a ON a.day = c.day
             ORDER BY c.i",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<HeatCell> = stmt
            .query_map([], |r| {
                Ok(HeatCell {
                    label: r.get(0)?,
                    ms: r.get(1)?,
                    plays: r.get(2)?,
                })
            })
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        // 去掉年末之后的尾部空白格，长度正好是「前导空格 + 年内天数」
        while matches!(out.last(), Some(c) if c.label.is_empty()) {
            out.pop();
        }
        out
    }

    /// 今天是周几（0=周日），用于时间格子对齐
    pub fn today_weekday(&self) -> i64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT CAST(strftime('%w','now','localtime') AS INTEGER)",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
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
