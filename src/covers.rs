//! 封面缓存：磁盘 PNG 缩略图 + 内存 LRU。
//!
//! - 磁盘：内嵌封面按"原始字节的 FNV 哈希"去重，存成 `covers/<hash>.png`（512px，Lanczos3）。
//!   同一张专辑的 12 首歌只解一次、只存一份。
//! - 内存：LRU 以 (哈希, 目标尺寸) 为键、按字节上限淘汰（默认 48MB）。
//!   网格用 192px（≈147KB/张，180 张约 26MB），正在播放页用 512px 单张。
//!   离开可视窗口的封面可以被回收，所以滚动后内存能回落。
//! - 装载在 2 个后台线程里做（磁盘读 + PNG 解码 + 缩放），UI 线程只收结果。

use crossbeam_channel::{unbounded, Receiver, Sender};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 落盘的缩略图边长（够播放页大图用）。
pub const DISK_PX: u32 = 512;
/// 列表行缩略图边长（38px 显示，留 150% 缩放余量）。
pub const LIST_PX: u32 = 72;
/// 播放页大图边长。
pub const HERO_PX: u32 = 512;

pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

pub fn thumb_path(dir: &Path, hash: u64) -> PathBuf {
    dir.join(format!("{hash:016x}.png"))
}

/// 只读图像头判断是不是「大图」（解码后会占几十 MB 的那种）。
/// 阈值取 1.5MP：常见 1000×1000 封面不受限流，4000×4000 这类才排队。
pub fn is_large_image(raw: &[u8]) -> bool {
    match image::ImageReader::new(std::io::Cursor::new(raw)).with_guessed_format() {
        Ok(r) => match r.into_dimensions() {
            Ok((w, h)) => (w as u64) * (h as u64) > 1_500_000,
            Err(_) => false,
        },
        Err(_) => false,
    }
}

fn rgba_bytes(buf: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    (buf.width() * buf.height() * 4) as usize
}

/// 把封面字节解码、缩放并写成磁盘缩略图（先写临时文件再改名，避免半截文件）。
/// 返回是否成功；失败只是没有封面，不影响入库。
pub fn store_thumb(dir: &Path, hash: u64, raw: &[u8]) -> bool {
    let Ok(img) = image::load_from_memory(raw) else {
        return false;
    };
    let thumb = img.resize(DISK_PX, DISK_PX, image::imageops::FilterType::Lanczos3);
    // 先释放全尺寸位图再编码 PNG：4000×4000 的解码缓冲是 64MB，早释放能让扫描峰值少一份
    drop(img);
    let _ = std::fs::create_dir_all(dir);
    let path = thumb_path(dir, hash);
    let tmp = dir.join(format!("{hash:016x}.{}.tmp", std::process::id()));
    if thumb.save_with_format(&tmp, image::ImageFormat::Png).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    std::fs::rename(&tmp, &path).is_ok()
}

struct Entry {
    buf: SharedPixelBuffer<Rgba8Pixel>,
    tick: u64,
}

struct Lru {
    map: HashMap<(u64, u32), Entry>,
    bytes: usize,
    max_bytes: usize,
    tick: u64,
}

impl Lru {
    fn get(&mut self, key: (u64, u32)) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        self.tick += 1;
        let t = self.tick;
        let e = self.map.get_mut(&key)?;
        e.tick = t;
        Some(e.buf.clone())
    }

    fn insert(&mut self, key: (u64, u32), buf: SharedPixelBuffer<Rgba8Pixel>) {
        if let Some(old) = self.map.remove(&key) {
            self.bytes = self.bytes.saturating_sub(rgba_bytes(&old.buf));
        }
        self.tick += 1;
        self.bytes += rgba_bytes(&buf);
        self.map.insert(key, Entry { buf, tick: self.tick });
        while self.bytes > self.max_bytes && self.map.len() > 1 {
            let Some((&oldest, _)) = self.map.iter().min_by_key(|(_, e)| e.tick) else {
                break;
            };
            if let Some(e) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(rgba_bytes(&e.buf));
            }
        }
    }
}

pub struct CoverCache {
    dir: PathBuf,
    lru: Mutex<Lru>,
    pending: Mutex<HashSet<(u64, u32)>>,
    req_tx: Sender<(u64, u32)>,
    res_rx: Receiver<((u64, u32), SharedPixelBuffer<Rgba8Pixel>)>,
}

impl CoverCache {
    pub fn new(dir: PathBuf, max_bytes: usize) -> Self {
        let (req_tx, req_rx) = unbounded::<(u64, u32)>();
        let (res_tx, res_rx) = unbounded::<((u64, u32), SharedPixelBuffer<Rgba8Pixel>)>();
        let _ = std::fs::create_dir_all(&dir);
        for _ in 0..2 {
            let rx = req_rx.clone();
            let tx = res_tx.clone();
            let dir = dir.clone();
            std::thread::spawn(move || {
                while let Ok((hash, size)) = rx.recv() {
                    let path = thumb_path(&dir, hash);
                    let Ok(bytes) = std::fs::read(&path) else { continue };
                    let Ok(img) = image::load_from_memory(&bytes) else {
                        continue;
                    };
                    let thumb = if img.width() > size || img.height() > size {
                        img.resize(size, size, image::imageops::FilterType::Triangle)
                    } else {
                        img
                    };
                    let rgba = thumb.to_rgba8();
                    let (w, h) = (rgba.width(), rgba.height());
                    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba.as_raw(), w, h);
                    if tx.send(((hash, size), buf)).is_err() {
                        return;
                    }
                }
            });
        }
        Self {
            dir,
            lru: Mutex::new(Lru {
                map: HashMap::new(),
                bytes: 0,
                max_bytes,
                tick: 0,
            }),
            pending: Mutex::new(HashSet::new()),
            req_tx,
            res_rx,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn has_thumb(&self, hash: u64) -> bool {
        thumb_path(&self.dir, hash).is_file()
    }

    /// 命中直接返回；未命中返回 None（调用方随后用 request 异步装载）。
    pub fn get(&self, hash: u64, size: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        self.lru.lock().unwrap().get((hash, size))
    }

    pub fn request(&self, hash: u64, size: u32) {
        let key = (hash, size);
        if self.lru.lock().unwrap().map.contains_key(&key) {
            return;
        }
        if !self.has_thumb(hash) {
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        if pending.insert(key) {
            let _ = self.req_tx.send(key);
        }
    }

    /// 收回后台装载结果，放进 LRU 并返回给调用方去更新 UI。
    pub fn poll(&self) -> Vec<((u64, u32), SharedPixelBuffer<Rgba8Pixel>)> {
        let mut out = Vec::new();
        loop {
            match self.res_rx.try_recv() {
                Ok((key, buf)) => {
                    self.pending.lock().unwrap().remove(&key);
                    self.lru.lock().unwrap().insert(key, buf.clone());
                    out.push((key, buf));
                }
                Err(_) => break,
            }
        }
        out
    }

    /// (张数, 字节数)，用于性能叠加显示。
    pub fn stats(&self) -> (usize, usize) {
        let l = self.lru.lock().unwrap();
        (l.map.len(), l.bytes)
    }
}
