//! 增量扫描：对比 (mtime, size) 只解析变化的文件，多线程读标签，单线程批量入库。
//!
//! 扫描全程在后台线程，UI 线程只通过 `LibEvent` 收进度；
//! 曲目从磁盘消失时，`Db::prune_missing` 会在同一事务里级联清掉收藏/歌单/历史。

use crate::covers;
use crate::db::{Db, NewTrack};
use crate::metadata;
use crossbeam_channel::{unbounded, Sender};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Instant, UNIX_EPOCH};

/// 封面缩略图解码的并发许可：真实曲库里单张内嵌封面可达 4000×4000（解码后 64MB），
/// 6 个解析线程同时解码会让扫描期内存冲到 500MB+。这里限 2 路并发，峰值降到 ~1/3。
struct ThumbSem {
    slots: Mutex<u8>,
    cv: Condvar,
}

struct ThumbPermit<'a>(&'a ThumbSem);

impl ThumbSem {
    fn acquire(&self) -> ThumbPermit<'_> {
        let mut g = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        while *g == 0 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g -= 1;
        ThumbPermit(self)
    }
}

impl Drop for ThumbPermit<'_> {
    fn drop(&mut self) {
        let mut g = self.0.slots.lock().unwrap_or_else(|e| e.into_inner());
        *g += 1;
        self.0.cv.notify_one();
    }
}

static THUMB_SEM: ThumbSem = ThumbSem { slots: Mutex::new(2), cv: Condvar::new() };

pub enum LibEvent {
    /// 首批曲目已入库，可以让 UI 立刻刷新列表
    Ready,
    Progress { done: usize, total: usize },
    RootMissing(String),
    Finished {
        added: usize,
        updated: usize,
        removed: usize,
        total: usize,
        ms: u128,
    },
}

struct Pending {
    path: PathBuf,
    root: String,
    mtime: i64,
    size: i64,
    existed: bool,
}

fn mtime_size(path: &std::path::Path) -> Option<(i64, i64)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some((mtime, md.len() as i64))
}

pub fn scan(db: Arc<Db>, covers_dir: PathBuf, roots: Vec<PathBuf>, tx: Sender<LibEvent>) {
    let started = Instant::now();

    // ---- 1. 收集变化文件（只 stat，不解析） ----
    let mut pending: Vec<Pending> = Vec::new();
    let mut present_per_root: Vec<(String, Vec<String>)> = Vec::new();
    // 用户从曲库移除过的路径：磁盘上还在，但永远不再入库
    let excluded = db.excluded_paths();

    for root in &roots {
        let root_s = root.to_string_lossy().to_string();
        if !root.is_dir() {
            // 移动硬盘没插时不删库，避免把收藏和歌单一起清空
            let _ = tx.send(LibEvent::RootMissing(root_s));
            continue;
        }
        let known: HashMap<String, (i64, i64)> = db
            .known_files(&root_s)
            .into_iter()
            .map(|(p, m, s)| (p, (m, s)))
            .collect();
        let files = metadata::collect_files(root);
        let mut present = Vec::with_capacity(files.len());
        for path in files {
            let Some((mtime, size)) = mtime_size(&path) else {
                continue;
            };
            let ps = path.to_string_lossy().to_string();
            if excluded.contains(&ps) {
                // 已被用户从曲库移除：不再入库，也不参与增量判断
                continue;
            }
            present.push(ps.clone());
            match known.get(&ps) {
                Some(&(m, s)) if m == mtime && s == size => {}
                Some(_) => pending.push(Pending {
                    path,
                    root: root_s.clone(),
                    mtime,
                    size,
                    existed: true,
                }),
                None => pending.push(Pending {
                    path,
                    root: root_s.clone(),
                    mtime,
                    size,
                    existed: false,
                }),
            }
        }
        present_per_root.push((root_s, present));
    }

    let total = pending.len();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut ready_sent = false;

    // ---- 2. 多线程解析 + 单线程入库 ----
    if total > 0 {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 6);
        let (job_tx, job_rx) = unbounded::<Pending>();
        let (out_tx, out_rx) = unbounded::<(NewTrack, bool)>();

        let mut handles = Vec::new();
        for _ in 0..workers {
            let rx = job_rx.clone();
            let otx = out_tx.clone();
            let cdir = covers_dir.clone();
            handles.push(std::thread::spawn(move || {
                while let Ok(job) = rx.recv() {
                    let meta = metadata::read_meta(&job.path).unwrap_or_default();
                    let cover = meta.cover.as_deref().map(|raw| {
                        let hash = covers::fnv64(raw);
                        let path = covers::thumb_path(&cdir, hash);
                        if !path.is_file() {
                            // 只对「大图」限流：4000×4000 解码后 64MB，几个线程同时解就能吃掉几百 MB；
                            // 常见 500×500~1000×1000 的封面仍走全并发，扫描速度不受影响。
                            let big = covers::is_large_image(raw);
                            let _permit = if big { Some(THUMB_SEM.acquire()) } else { None };
                            covers::store_thumb(&cdir, hash, raw);
                        }
                        hash
                    });
                    let path_s = job.path.to_string_lossy().to_string();
                    let title = if meta.title.trim().is_empty() {
                        job.path
                            .file_stem()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "未知曲目".into())
                    } else {
                        meta.title
                    };
                    let row = NewTrack {
                        root: job.root,
                        path: path_s,
                        mtime: job.mtime,
                        size: job.size,
                        title,
                        artist: if meta.artist.trim().is_empty() {
                            "未知艺术家".into()
                        } else {
                            meta.artist
                        },
                        album: meta.album,
                        album_artist: meta.album_artist,
                        track_no: meta.track_no,
                        disc_no: meta.disc_no,
                        year: meta.year,
                        genre: meta.genre,
                        duration: meta.duration,
                        cover,
                        lyrics: meta.lyrics,
                    };
                    if otx.send((row, job.existed)).is_err() {
                        return;
                    }
                }
            }));
        }

        for job in pending {
            if job_tx.send(job).is_err() {
                break;
            }
        }
        drop(job_tx);
        drop(out_tx);

        let mut batch: Vec<NewTrack> = Vec::with_capacity(64);
        let mut done = 0usize;
        while let Ok((row, existed)) = out_rx.recv() {
            if existed {
                updated += 1;
            } else {
                added += 1;
            }
            batch.push(row);
            done += 1;
            if batch.len() >= 64 {
                let _ = db.upsert_batch(&batch);
                batch.clear();
                if !ready_sent {
                    ready_sent = true;
                    let _ = tx.send(LibEvent::Ready);
                }
            }
            if done % 16 == 0 || done == total {
                let _ = tx.send(LibEvent::Progress { done, total });
            }
        }
        let _ = db.upsert_batch(&batch);
        if !ready_sent {
            let _ = tx.send(LibEvent::Ready);
        }
        for h in handles {
            let _ = h.join();
        }
    }
    // 没有变化文件时（热启动增量 0 条）也要发一次，否则界面等不到"列表就绪"
    if !ready_sent {
        let _ = tx.send(LibEvent::Ready);
    }

    // ---- 3. 清理磁盘上已消失的曲目 ----
    let mut removed = 0usize;
    for (root_s, present) in &present_per_root {
        removed += db.prune_missing(root_s, present);
    }

    let _ = tx.send(LibEvent::Finished {
        added,
        updated,
        removed,
        total,
        ms: started.elapsed().as_millis(),
    });
}
